//! Experimental one-way audio streaming.
//!
//! The listen side (the device receiving input) captures audio from a
//! virtual sink and sends [`lan_mouse_proto::AudioPacket`]s to peers that
//! advertised [`lan_mouse_proto::CAP_AUDIO_RECEIVE`]; the connect side plays
//! them through a jitter buffer. Backends: PipeWire for sending (Linux),
//! cpal/WASAPI for receiving (Windows).

// The receive path is platform independent (and unit tested everywhere),
// but only constructed when a playback backend exists.
#[cfg_attr(not(cpal_audio), allow(dead_code))]
mod jitter;
#[cfg(cpal_audio)]
mod playback;
#[cfg_attr(not(cpal_audio), allow(dead_code))]
mod render;
#[cfg(pipewire_audio)]
mod source_pipewire;

use std::{
    any::Any,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use lan_mouse_proto::AudioPacket;
use tokio::sync::mpsc;

use crate::config::AudioConfig;
use jitter::{JitterBuffer, JitterReport};

/// Clonable handle feeding received audio into the playback backend.
/// The backend stops when the last handle is dropped.
#[derive(Clone)]
pub(crate) struct AudioPlayback {
    buffer: Arc<Mutex<JitterBuffer>>,
    _backend: Arc<dyn Any + Send + Sync>,
}

impl AudioPlayback {
    #[cfg_attr(not(cpal_audio), allow(dead_code))]
    fn new(buffer: Arc<Mutex<JitterBuffer>>, backend: Arc<dyn Any + Send + Sync>) -> Self {
        Self {
            buffer,
            _backend: backend,
        }
    }

    /// queue a received packet for playback; never blocks for longer
    /// than the realtime callback's copy out of the buffer
    pub(crate) fn push(&self, packet: &AudioPacket, new_stream: bool) {
        let report = {
            let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            if new_stream {
                buffer.reset();
            }
            buffer.push(packet);
            buffer.take_report(Instant::now())
        };
        if let Some(report) = report {
            log_report(report);
        }
    }
}

fn log_report(report: JitterReport) {
    let JitterReport {
        stats: s,
        changed,
        buffered_ms,
        frames_per_sec,
    } = report;
    let level = if changed {
        log::Level::Info
    } else {
        log::Level::Debug
    };
    log::log!(
        level,
        "audio receive: {frames_per_sec} frames/s, buffered {buffered_ms} ms, packets {}, lost {}, late {}, underruns {}, overflow drops {} ({} frames)",
        s.packets,
        s.lost,
        s.late,
        s.underruns,
        s.overflow_drops,
        s.dropped_frames,
    );
}

/// Start audio playback if `audio.receive` is enabled and supported.
pub(crate) fn start_playback(config: &AudioConfig) -> Option<AudioPlayback> {
    if !config.receive {
        return None;
    }
    #[cfg(cpal_audio)]
    {
        playback::start(config)
    }
    #[cfg(not(cpal_audio))]
    {
        log::warn!(
            "audio.receive is enabled, but this build has no audio playback backend (Windows only)"
        );
        None
    }
}

/// Encoded audio datagrams produced by a capture backend.
/// The backend stops when this is dropped.
#[cfg_attr(not(pipewire_audio), allow(dead_code))]
pub(crate) struct AudioSource {
    rx: mpsc::Receiver<Vec<u8>>,
    active: Arc<AtomicBool>,
    _backend: Box<dyn Any>,
}

impl AudioSource {
    /// next encoded [`AudioPacket`] datagram
    pub(crate) async fn recv(&mut self) -> Option<Vec<u8>> {
        self.rx.recv().await
    }

    /// Whether anyone is subscribed. While inactive the backend skips
    /// encoding and nothing is queued.
    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }
}

/// Start the audio capture backend if `audio.send` is enabled and supported.
pub(crate) fn start_source(config: &AudioConfig) -> Option<AudioSource> {
    if !config.send {
        return None;
    }
    #[cfg(pipewire_audio)]
    {
        source_pipewire::start(config)
    }
    #[cfg(not(pipewire_audio))]
    {
        log::warn!(
            "audio.send is enabled, but this build has no audio capture backend (Linux/PipeWire only)"
        );
        None
    }
}
