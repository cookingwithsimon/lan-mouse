//! Audio playback through cpal (WASAPI shared mode on Windows).
//!
//! cpal streams may be `!Send`, so a dedicated thread owns the stream and
//! rebuilds it when it fails (device removed, default device changed).

use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use cpal::{
    ErrorKind, SampleFormat, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use super::{AudioPlayback, jitter::JitterBuffer, render::Renderer};
use crate::config::AudioConfig;

const RETRY_INTERVAL: Duration = Duration::from_secs(2);

enum Msg {
    /// the stream must be rebuilt (immediately if `now`)
    Rebuild {
        now: bool,
    },
    Shutdown,
}

/// stops the playback thread when the last [`AudioPlayback`] is dropped
struct Shutdown(Mutex<mpsc::Sender<Msg>>);

impl Drop for Shutdown {
    fn drop(&mut self) {
        if let Ok(tx) = self.0.lock() {
            let _ = tx.send(Msg::Shutdown);
        }
    }
}

enum BuildError {
    /// try again later
    Retry(String),
    /// give up, playback is impossible with this device
    Fatal(String),
}

pub(super) fn start(config: &AudioConfig) -> Option<AudioPlayback> {
    let buffer = Arc::new(Mutex::new(JitterBuffer::new(config.buffer_ms)));
    let (tx, rx) = mpsc::channel();
    let device = config.output_device.clone();
    let thread_buffer = buffer.clone();
    let thread_tx = tx.clone();
    let res = thread::Builder::new()
        .name("lan-mouse-audio-out".into())
        .spawn(move || run(device, thread_buffer, rx, thread_tx));
    if let Err(e) = res {
        log::error!("failed to start audio playback thread: {e}");
        return None;
    }
    log::info!(
        "audio receive enabled (jitter buffer {} ms)",
        config.buffer_ms
    );
    Some(AudioPlayback::new(
        buffer,
        Arc::new(Shutdown(Mutex::new(tx))),
    ))
}

fn run(
    device: Option<String>,
    buffer: Arc<Mutex<JitterBuffer>>,
    rx: mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
) {
    let mut last_error = None;
    loop {
        let mut wait = RETRY_INTERVAL;
        match build_stream(device.as_deref(), &buffer, &tx) {
            Ok(stream) => {
                last_error = None;
                match rx.recv() {
                    Ok(Msg::Rebuild { now }) => {
                        if now {
                            wait = Duration::ZERO;
                        }
                    }
                    Ok(Msg::Shutdown) | Err(_) => return,
                }
                drop(stream);
            }
            Err(BuildError::Fatal(e)) => {
                log::error!("audio playback disabled: {e}");
                return;
            }
            Err(BuildError::Retry(e)) => {
                // warn once per distinct problem, then keep retrying quietly
                if last_error.as_ref() != Some(&e) {
                    log::warn!("audio output unavailable: {e} (retrying every 2 s)");
                    last_error = Some(e);
                } else {
                    log::debug!("audio output unavailable: {e}");
                }
            }
        }
        // wait before retrying; stale rebuild requests are drained here
        let deadline = Instant::now() + wait;
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Msg::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Msg::Rebuild { .. }) => continue,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| "<unknown>".to_owned())
}

/// exact name match first, then case-insensitive substring match
fn find_device(host: &cpal::Host, wanted: Option<&str>) -> Result<cpal::Device, BuildError> {
    let Some(wanted) = wanted else {
        return host
            .default_output_device()
            .ok_or_else(|| BuildError::Retry("no default output device".into()));
    };
    let devices: Vec<(String, cpal::Device)> = host
        .output_devices()
        .map_err(|e| BuildError::Retry(format!("failed to list output devices: {e}")))?
        .map(|d| (device_name(&d), d))
        .collect();
    let lower = wanted.to_lowercase();
    let position = devices
        .iter()
        .position(|(name, _)| name == wanted)
        .or_else(|| {
            devices
                .iter()
                .position(|(name, _)| name.to_lowercase().contains(&lower))
        });
    match position {
        Some(i) => Ok(devices.into_iter().nth(i).expect("device").1),
        None => {
            let names: Vec<_> = devices.iter().map(|(n, _)| n.as_str()).collect();
            Err(BuildError::Retry(format!(
                "output device \"{wanted}\" not found (available: {names:?})"
            )))
        }
    }
}

fn build_stream(
    wanted: Option<&str>,
    buffer: &Arc<Mutex<JitterBuffer>>,
    tx: &mpsc::Sender<Msg>,
) -> Result<cpal::Stream, BuildError> {
    let host = cpal::default_host();
    let device = find_device(&host, wanted)?;
    let name = device_name(&device);
    let supported = device
        .default_output_config()
        .map_err(|e| BuildError::Retry(format!("{name}: no default output config: {e}")))?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.config();
    let (rate, channels) = (config.sample_rate, config.channels as usize);
    if channels == 0 {
        return Err(BuildError::Fatal(format!("{name}: device has no channels")));
    }

    let err_tx = Mutex::new(tx.clone());
    let error_callback = move |e: cpal::Error| {
        let msg = match e.kind() {
            // glitches and notifications: the stream keeps running
            ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged => {
                log::debug!("audio output: {e}");
                return;
            }
            ErrorKind::StreamInvalidated => Msg::Rebuild { now: true },
            _ => Msg::Rebuild { now: false },
        };
        log::warn!("audio output stream error: {e}");
        if let Ok(tx) = err_tx.lock() {
            let _ = tx.send(msg);
        }
    };

    let mut renderer = Renderer::new(rate, channels);
    let buffer = buffer.clone();
    let result = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| renderer.render(&buffer, data),
            error_callback,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| renderer.render(&buffer, data),
            error_callback,
            None,
        ),
        other => {
            return Err(BuildError::Fatal(format!(
                "{name}: unsupported output sample format {other} (need f32 or i16)"
            )));
        }
    };
    let stream =
        result.map_err(|e| BuildError::Retry(format!("{name}: failed to open stream: {e}")))?;
    stream
        .play()
        .map_err(|e| BuildError::Retry(format!("{name}: failed to start stream: {e}")))?;
    log::info!("audio playback on \"{name}\" ({rate} Hz, {channels} ch, {sample_format})");
    Ok(stream)
}
