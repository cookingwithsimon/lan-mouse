//! Audio capture through a virtual PipeWire sink.
//!
//! A PipeWire stream with `media.class = Audio/Sink` shows up as an output
//! device; whatever plays into it is packetized into [`AudioPacket`]
//! datagrams in the realtime process callback and handed to async code
//! through a bounded channel (dropping packets when it is full).

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use lan_mouse_proto::{AudioPacket, MAX_AUDIO_PAYLOAD};
use pipewire as pw;
use pw::{properties::PropertiesBox, spa, stream::StreamState};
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
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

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
    let (ready_tx, ready_rx) = std_mpsc::channel();
    let sink_name = config.sink_name.clone();
    let thread_active = active.clone();
    let thread = thread::Builder::new()
        .name("lan-mouse-audio-in".into())
        .spawn(move || {
            if let Err(e) = run(&sink_name, tx, thread_active, stop_rx, &ready_tx) {
                let _ = ready_tx.send(Err(e));
            }
        });
    let thread = match thread {
        Ok(t) => t,
        Err(e) => {
            log::error!("failed to start audio capture thread: {e}");
            return None;
        }
    };
    let stop = Stop {
        tx: stop_tx,
        thread: Some(thread),
    };
    match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(())) => Some(AudioSource {
            rx,
            active,
            _backend: Box::new(stop),
        }),
        Ok(Err(e)) => {
            log::warn!("audio send disabled: PipeWire: {e}");
            None
        }
        Err(_) => {
            log::warn!("audio send disabled: PipeWire did not respond");
            None
        }
    }
}

/// realtime state of the process callback
struct Packetizer {
    tx: mpsc::Sender<Vec<u8>>,
    active: Arc<AtomicBool>,
    seq: u32,
}

impl Packetizer {
    /// split `pcm` (interleaved S16LE stereo) into packets and queue them
    fn process(&mut self, pcm: &[u8]) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let whole_frames = pcm.len() - pcm.len() % FRAME_BYTES;
        for samples in pcm[..whole_frames].chunks(PACKET_BYTES) {
            let packet = AudioPacket {
                seq: self.seq,
                sample_rate: SAMPLE_RATE,
                channels: CHANNELS,
                samples,
            };
            // A full queue drops the packet; the receiver sees the
            // sequence gap. Never block the realtime thread.
            if let Ok(datagram) = packet.encode() {
                let _ = self.tx.try_send(datagram);
            }
            self.seq = self.seq.wrapping_add(1);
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

fn run(
    sink_name: &str,
    tx: mpsc::Sender<Vec<u8>>,
    active: Arc<AtomicBool>,
    stop: pw::channel::Receiver<Terminate>,
    ready: &std_mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
    let _stop = stop.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |_| mainloop.quit()
    });
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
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
                    log::warn!("lost connection to PipeWire, audio send stopped");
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

    let mut packetizer = Packetizer { tx, active, seq: 0 };
    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(|_, _, old, new| match new {
            StreamState::Error(e) => log::warn!("audio sink stream error: {e}"),
            StreamState::Streaming => log::debug!("audio sink streaming"),
            _ => log::debug!("audio sink state: {old:?} -> {new:?}"),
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
                let end = offset.saturating_add(size).min(bytes.len());
                let start = offset.min(end);
                packetizer.process(&bytes[start..end]);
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
    let _ = ready.send(Ok(()));
    mainloop.run();
    log::debug!("audio capture thread exiting");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_proto::{Datagram, decode_datagram};

    #[test]
    fn packetizes_into_5ms_packets() {
        let (tx, mut rx) = mpsc::channel(16);
        let active = Arc::new(AtomicBool::new(false));
        let mut p = Packetizer {
            tx,
            active: active.clone(),
            seq: u32::MAX,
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
        let mut p = Packetizer {
            tx,
            active: Arc::new(AtomicBool::new(true)),
            seq: 0,
        };
        p.process(&[0u8; PACKET_BYTES * 3]);
        assert_eq!(p.seq, 3);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }
}
