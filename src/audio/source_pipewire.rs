//! Audio capture through a virtual PipeWire sink.
//!
//! A PipeWire stream with `media.class = Audio/Sink` shows up as an output
//! device; whatever plays into it is packetized into [`AudioPacket`]
//! datagrams in the realtime process callback and handed to async code
//! through a bounded channel (dropping packets when it is full).

use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use lan_mouse_proto::{AudioPacket, MAX_AUDIO_PAYLOAD};
use pipewire as pw;
use pw::{main_loop::MainLoopRc, properties::PropertiesBox, spa, stream::StreamState};
use spa::pod::Pod;
use tokio::sync::mpsc;

use super::AudioSource;
use crate::config::AudioConfig;

const SAMPLE_RATE: u32 = 48000;
const CHANNELS: u8 = 2;
const FRAME_BYTES: usize = 2 * CHANNELS as usize;
/// 5 ms per packet
const PACKET_FRAMES: usize = 240;
const PACKET_BYTES: usize = PACKET_FRAMES * FRAME_BYTES;
const _: () = assert!(PACKET_BYTES <= MAX_AUDIO_PAYLOAD);
/// datagrams queued between the realtime thread and the network (~320 ms)
const QUEUE_PACKETS: usize = 64;
const NODE_NAME: &str = "lan-mouse-audio";
const NODE_LATENCY: &str = "240/48000";
/// delay before reconnecting to PipeWire (not running yet, restarted, ...)
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

struct Terminate;

/// quits the PipeWire thread when the [`AudioSource`] is dropped
struct Stop {
    tx: pw::channel::Sender<Terminate>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.tx.send(Terminate);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn start(config: &AudioConfig) -> Option<AudioSource> {
    let (tx, rx) = mpsc::channel(QUEUE_PACKETS);
    let active = Arc::new(AtomicBool::new(false));
    let (stop_tx, stop_rx) = pw::channel::channel();
    let sink_name = config.sink_name.clone();
    let packetizer = Packetizer {
        tx,
        active: active.clone(),
        seq: Default::default(),
    };
    let thread = thread::Builder::new()
        .name("lan-mouse-audio-in".into())
        .spawn(move || run(&sink_name, packetizer, stop_rx));
    let thread = match thread {
        Ok(t) => t,
        Err(e) => {
            log::error!("failed to start audio capture thread: {e}");
            return None;
        }
    };
    Some(AudioSource {
        rx,
        active,
        _backend: Box::new(Stop {
            tx: stop_tx,
            thread: Some(thread),
        }),
    })
}

/// realtime state of the process callback; clones share the sequence
/// number, so it stays continuous across PipeWire reconnects
#[derive(Clone)]
struct Packetizer {
    tx: mpsc::Sender<Vec<u8>>,
    active: Arc<AtomicBool>,
    seq: Arc<AtomicU32>,
}

/// spa_chunk offsets are circular and the valid size is at most maxsize.
fn chunk_spans(data: &[u8], offset: usize, size: usize) -> (&[u8], &[u8]) {
    if data.is_empty() {
        return (&[], &[]);
    }
    let start = offset % data.len();
    let size = size.min(data.len());
    let first = size.min(data.len() - start);
    (&data[start..start + first], &data[..size - first])
}

impl Packetizer {
    fn process_chunk(&self, data: &[u8], offset: usize, size: usize) {
        let (first, second) = chunk_spans(data, offset, size);
        if second.is_empty() {
            return self.process(first);
        }
        // A packet (even a single sample) can straddle the wrap. Only
        // that packet needs a scratch copy, kept on the stack.
        let whole = first.len() / PACKET_BYTES * PACKET_BYTES;
        let (packets, tail) = first.split_at(whole);
        self.process(packets);
        let mut joined = [0; PACKET_BYTES];
        let take = second.len().min(PACKET_BYTES - tail.len());
        joined[..tail.len()].copy_from_slice(tail);
        let end = tail.len() + take;
        joined[tail.len()..end].copy_from_slice(&second[..take]);
        self.process(&joined[..end]);
        self.process(&second[take..]);
    }

    /// split `pcm` (interleaved S16LE stereo) into packets and queue them
    fn process(&self, pcm: &[u8]) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let whole_frames = pcm.len() - pcm.len() % FRAME_BYTES;
        for samples in pcm[..whole_frames].chunks(PACKET_BYTES) {
            let packet = AudioPacket {
                seq: self.seq.fetch_add(1, Ordering::Relaxed),
                sample_rate: SAMPLE_RATE,
                channels: CHANNELS,
                samples,
            };
            // A full queue drops the packet; the receiver sees the
            // sequence gap. Never block the realtime thread.
            if let Ok(datagram) = packet.encode() {
                let _ = self.tx.try_send(datagram);
            }
        }
    }
}

fn format_param() -> Result<Vec<u8>, String> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::S16LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(CHANNELS as u32);
    let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("failed to serialize format: {e:?}"))
}

/// thread main: (re)connect to PipeWire until terminated
fn run(sink_name: &str, packetizer: Packetizer, stop: pw::channel::Receiver<Terminate>) {
    pw::init();
    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            log::error!("audio send disabled: failed to create PipeWire main loop: {e}");
            return;
        }
    };
    let terminated = Rc::new(Cell::new(false));
    let _stop = stop.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let terminated = terminated.clone();
        move |_| {
            terminated.set(true);
            mainloop.quit();
        }
    });

    let mut last_error = None;
    loop {
        // returns once the connection is lost or we are terminated
        match session(&mainloop, sink_name, packetizer.clone()) {
            Ok(()) => last_error = None,
            Err(e) => {
                // warn once per distinct problem, then keep retrying quietly
                if last_error.as_ref() != Some(&e) {
                    log::warn!("audio send: PipeWire unavailable: {e} (retrying every 2 s)");
                    last_error = Some(e);
                } else {
                    log::debug!("audio send: PipeWire unavailable: {e}");
                }
            }
        }
        if terminated.get() {
            break;
        }
        let timer = mainloop.loop_().add_timer({
            let mainloop = mainloop.clone();
            move |_| mainloop.quit()
        });
        let _ = timer.update_timer(Some(RETRY_INTERVAL), None);
        mainloop.run();
        if terminated.get() {
            break;
        }
    }
    log::debug!("audio capture thread exiting");
}

/// connect, create the sink and run the main loop until it is quit
fn session(mainloop: &MainLoopRc, sink_name: &str, packetizer: Packetizer) -> Result<(), String> {
    let context = pw::context::ContextRc::new(mainloop, None).map_err(|e| e.to_string())?;
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("failed to connect: {e}"))?;
    let _core_listener = core
        .add_listener_local()
        .error({
            let mainloop = mainloop.clone();
            move |id, _seq, res, message| {
                log::warn!("PipeWire error (object {id}, {res}): {message}");
                if id == pw::core::PW_ID_CORE {
                    log::warn!("lost connection to PipeWire, reconnecting");
                    mainloop.quit();
                }
            }
        })
        .register();

    let mut props = PropertiesBox::new();
    props.insert(*pw::keys::MEDIA_TYPE, "Audio");
    props.insert(*pw::keys::MEDIA_CLASS, "Audio/Sink");
    props.insert(*pw::keys::NODE_NAME, NODE_NAME);
    props.insert(*pw::keys::NODE_DESCRIPTION, sink_name);
    props.insert(*pw::keys::NODE_LATENCY, NODE_LATENCY);
    let stream = pw::stream::StreamBox::new(&core, NODE_NAME, props)
        .map_err(|e| format!("failed to create stream: {e}"))?;

    let _listener = stream
        .add_local_listener::<()>()
        .state_changed({
            let mainloop = mainloop.clone();
            move |_, _, old, new| match new {
                StreamState::Error(e) => {
                    log::warn!("audio sink stream error: {e}, recreating");
                    mainloop.quit();
                }
                StreamState::Streaming => log::debug!("audio sink streaming"),
                _ => log::debug!("audio sink state: {old:?} -> {new:?}"),
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let chunk = data.chunk();
            let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
            if let Some(bytes) = data.data() {
                packetizer.process_chunk(bytes, offset, size);
            }
        })
        .register()
        .map_err(|e| format!("failed to register stream listener: {e}"))?;

    let format = format_param()?;
    let mut params = [Pod::from_bytes(&format).ok_or("invalid format pod")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|e| format!("failed to connect stream: {e}"))?;

    log::info!(
        "audio send enabled: PipeWire sink \"{sink_name}\" ({NODE_NAME}, {SAMPLE_RATE} Hz, {CHANNELS} ch)"
    );
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_proto::{Datagram, decode_datagram};

    #[test]
    fn chunk_offsets_wrap_and_sizes_are_bounded() {
        let data = b"abcdefgh";
        assert_eq!(chunk_spans(data, 9, 3), (&data[1..4], &data[..0]));
        assert_eq!(chunk_spans(data, 14, 5), (&data[6..], &data[..3]));
        assert_eq!(chunk_spans(data, 7, usize::MAX), (&data[7..], &data[..7]));
        assert_eq!(chunk_spans(data, 8, 0), (&data[..0], &data[..0]));
        assert_eq!(chunk_spans(&[], 9, 3), (&data[..0], &data[..0]));
    }

    #[test]
    fn packetization_preserves_a_sample_split_at_the_wrap() {
        let (tx, mut rx) = mpsc::channel(4);
        let p = Packetizer {
            tx,
            active: Arc::new(AtomicBool::new(true)),
            seq: Default::default(),
        };
        let mut ring: Vec<u8> = (0..3 * PACKET_BYTES).map(|i| i as u8).collect();
        let pcm = ring.clone();
        let offset = PACKET_BYTES + 1;
        ring.rotate_right(offset);
        p.process_chunk(&ring, ring.len() + offset, ring.len());
        for expected in pcm.chunks(PACKET_BYTES) {
            let datagram = rx.try_recv().unwrap();
            let Datagram::Audio(packet) = decode_datagram(&datagram).unwrap() else {
                panic!("expected audio");
            };
            assert_eq!(packet.samples, expected);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn packetizes_into_5ms_packets() {
        let (tx, mut rx) = mpsc::channel(16);
        let active = Arc::new(AtomicBool::new(false));
        let p = Packetizer {
            tx,
            active: active.clone(),
            seq: Arc::new(AtomicU32::new(u32::MAX)),
        };
        let pcm: Vec<u8> = (0..1024 * FRAME_BYTES + 3).map(|i| i as u8).collect();

        // inactive: nothing queued
        p.process(&pcm);
        assert!(rx.try_recv().is_err());

        active.store(true, Ordering::Relaxed);
        p.process(&pcm);
        let mut frames = Vec::new();
        let mut seqs = Vec::new();
        let mut payload = Vec::new();
        while let Ok(datagram) = rx.try_recv() {
            match decode_datagram(&datagram).expect("decode") {
                Datagram::Audio(packet) => {
                    assert_eq!(packet.sample_rate, SAMPLE_RATE);
                    assert_eq!(packet.channels, CHANNELS);
                    frames.push(packet.frames());
                    seqs.push(packet.seq);
                    payload.extend_from_slice(packet.samples);
                }
                Datagram::Event(e) => panic!("unexpected event {e}"),
            }
        }
        // 1024 frames = 4 * 240 + 64, the partial frame is dropped
        assert_eq!(frames, vec![240, 240, 240, 240, 64]);
        assert_eq!(seqs, vec![u32::MAX, 0, 1, 2, 3]);
        assert_eq!(payload, &pcm[..1024 * FRAME_BYTES]);
    }

    #[test]
    fn full_queue_drops_but_advances_seq() {
        let (tx, mut rx) = mpsc::channel(1);
        let p = Packetizer {
            tx,
            active: Arc::new(AtomicBool::new(true)),
            seq: Default::default(),
        };
        p.process(&[0u8; PACKET_BYTES * 3]);
        // clones (one per PipeWire session) continue the sequence
        p.clone().process(&[0u8; PACKET_BYTES]);
        assert_eq!(p.seq.load(Ordering::Relaxed), 4);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }
}
