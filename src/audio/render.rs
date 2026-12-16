//! Converts jitter buffer contents into the output device's format:
//! channel mapping, linear-interpolation resampling and sample conversion.
//! Used from the realtime output callback, so nothing here logs or
//! allocates in steady state.

use std::sync::{Mutex, PoisonError};

use super::jitter::JitterBuffer;

/// output sample types supported by the playback backend
pub(crate) trait OutputSample: Copy {
    fn from_f32(v: f32) -> Self;
}

impl OutputSample for f32 {
    fn from_f32(v: f32) -> Self {
        v
    }
}

impl OutputSample for i16 {
    fn from_f32(v: f32) -> Self {
        (v.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
    }
}

fn i16_to_f32(s: i16) -> f32 {
    s as f32 / 32768.0
}

/// Map interleaved `src` (`src_ch` channels) to interleaved `dst`
/// (`dst_ch` channels). Mono output averages all source channels, mono
/// input is copied to the first two outputs, otherwise channels are
/// copied by index and extra output channels are zeroed.
pub(crate) fn map_channels(src: &[i16], src_ch: usize, dst: &mut [f32], dst_ch: usize) {
    for (s, d) in src.chunks_exact(src_ch).zip(dst.chunks_exact_mut(dst_ch)) {
        if dst_ch == 1 {
            let sum: f32 = s.iter().map(|&v| i16_to_f32(v)).sum();
            d[0] = sum / src_ch as f32;
        } else if src_ch == 1 {
            let v = i16_to_f32(s[0]);
            d[0] = v;
            d[1] = v;
            d[2..].fill(0.0);
        } else {
            let n = src_ch.min(dst_ch);
            for (d, &s) in d[..n].iter_mut().zip(&s[..n]) {
                *d = i16_to_f32(s);
            }
            d[n..].fill(0.0);
        }
    }
}

/// Stateful linear-interpolation resampler using exact rational
/// position tracking, so the number of consumed input frames never
/// drifts from `src_rate / dst_rate`.
pub(crate) struct LinearResampler {
    src_rate: u64,
    dst_rate: u64,
    channels: usize,
    /// position between `prev` and `cur`, in units of 1 / `dst_rate`
    frac: u64,
    prev: Vec<f32>,
    cur: Vec<f32>,
}

impl LinearResampler {
    pub(crate) fn new(src_rate: u32, dst_rate: u32, channels: usize) -> Self {
        Self {
            src_rate: src_rate as u64,
            dst_rate: dst_rate as u64,
            channels,
            frac: 0,
            prev: vec![0.0; channels],
            cur: vec![0.0; channels],
        }
    }

    pub(crate) fn rates(&self) -> (u32, u32) {
        (self.src_rate as u32, self.dst_rate as u32)
    }

    /// number of input frames [`Self::process`] consumes for `out_frames`
    pub(crate) fn input_frames_needed(&self, out_frames: usize) -> usize {
        ((self.frac + out_frames as u64 * self.src_rate) / self.dst_rate) as usize
    }

    /// `input` must hold exactly `input_frames_needed(out.len() / channels)` frames
    pub(crate) fn process(&mut self, input: &[f32], out: &mut [f32]) {
        let ch = self.channels;
        let mut input = input.chunks_exact(ch);
        for o in out.chunks_exact_mut(ch) {
            let t = self.frac as f32 / self.dst_rate as f32;
            for ((o, &p), &c) in o.iter_mut().zip(&self.prev).zip(&self.cur) {
                *o = p + (c - p) * t;
            }
            self.frac += self.src_rate;
            while self.frac >= self.dst_rate {
                self.frac -= self.dst_rate;
                std::mem::swap(&mut self.prev, &mut self.cur);
                if let Some(frame) = input.next() {
                    self.cur.copy_from_slice(frame);
                } else {
                    // only reachable if the caller supplied too few frames
                    self.cur.copy_from_slice(&self.prev);
                }
            }
        }
    }
}

/// Pulls audio from the jitter buffer and renders it for an output
/// device with `out_rate` / `out_channels`.
pub(crate) struct Renderer {
    out_rate: u32,
    out_channels: usize,
    resampler: Option<LinearResampler>,
    pcm: Vec<i16>,
    mapped: Vec<f32>,
    resampled: Vec<f32>,
}

impl Renderer {
    pub(crate) fn new(out_rate: u32, out_channels: usize) -> Self {
        Self {
            out_rate,
            out_channels,
            resampler: None,
            pcm: Vec::new(),
            mapped: Vec::new(),
            resampled: Vec::new(),
        }
    }

    /// fill `out` (interleaved, `out_channels`) from `buffer`
    pub(crate) fn render<T: OutputSample>(&mut self, buffer: &Mutex<JitterBuffer>, out: &mut [T]) {
        let out_ch = self.out_channels;
        let out_frames = out.len() / out_ch;

        // keep the critical section to a copy out of the buffer
        let (src_ch, in_frames) = {
            let mut jb = buffer.lock().unwrap_or_else(PoisonError::into_inner);
            let (src_rate, src_ch) = jb.format();
            if src_rate == self.out_rate {
                self.resampler = None;
            } else if self.resampler.as_ref().map(|r| r.rates()) != Some((src_rate, self.out_rate))
            {
                self.resampler = Some(LinearResampler::new(src_rate, self.out_rate, out_ch));
            }
            let in_frames = match &self.resampler {
                Some(r) => r.input_frames_needed(out_frames),
                None => out_frames,
            };
            self.pcm.resize(in_frames * src_ch, 0);
            jb.pop(&mut self.pcm);
            (src_ch, in_frames)
        };

        self.mapped.resize(in_frames * out_ch, 0.0);
        map_channels(&self.pcm, src_ch, &mut self.mapped, out_ch);

        let rendered = match &mut self.resampler {
            Some(r) => {
                self.resampled.resize(out_frames * out_ch, 0.0);
                r.process(&self.mapped, &mut self.resampled);
                &self.resampled
            }
            None => &self.mapped,
        };
        for (o, &s) in out.iter_mut().zip(rendered.iter()) {
            *o = T::from_f32(s);
        }
        // a partial trailing frame (should not happen) stays silent
        for o in out.iter_mut().skip(rendered.len()) {
            *o = T::from_f32(0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_proto::AudioPacket;

    #[test]
    fn channel_mapping() {
        let stereo = [16384i16, -16384, 0, 32767];
        let mut six = [9.0f32; 12];
        map_channels(&stereo, 2, &mut six, 6);
        assert_eq!(&six[..6], &[0.5, -0.5, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(six[6], 0.0);
        assert!((six[7] - 32767.0 / 32768.0).abs() < 1e-6);
        assert!(six[8..].iter().all(|&s| s == 0.0));

        let mut mono = [9.0f32; 2];
        map_channels(&stereo, 2, &mut mono, 1);
        assert_eq!(mono[0], 0.0);
        assert!((mono[1] - 32767.0 / 65536.0).abs() < 1e-6);

        let mut stereo_out = [9.0f32; 4];
        map_channels(&[16384, -16384], 1, &mut stereo_out, 2);
        assert_eq!(stereo_out, [0.5, 0.5, -0.5, -0.5]);

        let mut same = [9.0f32; 4];
        map_channels(&stereo, 2, &mut same, 2);
        assert_eq!(&same[..2], &[0.5, -0.5]);
    }

    #[test]
    fn sample_conversion() {
        assert_eq!(i16::from_f32(1.0), i16::MAX);
        assert_eq!(i16::from_f32(-2.0), -i16::MAX);
        assert_eq!(i16::from_f32(0.0), 0);
        assert_eq!(f32::from_f32(0.25), 0.25);
    }

    /// consumption matches the rate ratio exactly over many callbacks
    #[test]
    fn resampler_consumes_exact_ratio() {
        for (src, dst) in [
            (48000, 44100),
            (44100, 48000),
            (48000, 96000),
            (48000, 47999),
        ] {
            let mut r = LinearResampler::new(src, dst, 2);
            let mut consumed = 0usize;
            let mut produced = 0usize;
            for i in 0..1000 {
                let out_frames = 100 + (i * 37) % 400; // irregular callback sizes
                let needed = r.input_frames_needed(out_frames);
                let input = vec![0.0f32; needed * 2];
                let mut out = vec![0.0f32; out_frames * 2];
                r.process(&input, &mut out);
                consumed += needed;
                produced += out_frames;
            }
            let expected = produced as u64 * src as u64 / dst as u64;
            assert_eq!(consumed as u64, expected, "{src} -> {dst}");
        }
    }

    #[test]
    fn resampler_constant_signal() {
        let mut r = LinearResampler::new(48000, 44100, 1);
        let mut out_all = Vec::new();
        for _ in 0..10 {
            let needed = r.input_frames_needed(441);
            let input = vec![0.5f32; needed];
            let mut out = vec![0.0f32; 441];
            r.process(&input, &mut out);
            out_all.extend(out);
        }
        // after the initial one-frame ramp from silence the signal is exact
        assert!(out_all[2..].iter().all(|&s| (s - 0.5).abs() < 1e-6));
    }

    /// linear interpolation reproduces a linear ramp exactly (delayed by two input frames)
    #[test]
    fn resampler_linear_ramp() {
        for (src, dst) in [(48000u32, 44100u32), (44100, 48000)] {
            let mut r = LinearResampler::new(src, dst, 1);
            let mut next_in = 0usize;
            let mut produced = 0usize;
            for _ in 0..20 {
                let out_frames = 300;
                let needed = r.input_frames_needed(out_frames);
                let input: Vec<f32> = (next_in..next_in + needed)
                    .map(|i| i as f32 * 1e-4)
                    .collect();
                next_in += needed;
                let mut out = vec![0.0f32; out_frames];
                r.process(&input, &mut out);
                for (k, &o) in out.iter().enumerate() {
                    let k = produced + k;
                    // output k sits at input position k * src / dst - 2
                    let pos = k as f64 * src as f64 / dst as f64 - 2.0;
                    if pos >= 0.0 {
                        let expected = pos * 1e-4;
                        assert!((o as f64 - expected).abs() < 1e-4, "{src}->{dst} k={k}");
                    }
                }
                produced += out_frames;
            }
        }
    }

    fn push_stereo(jb: &Mutex<JitterBuffer>, seq: u32, frames: usize, l: i16, r: i16) {
        let samples: Vec<u8> = (0..frames)
            .flat_map(|_| [l.to_le_bytes(), r.to_le_bytes()])
            .flatten()
            .collect();
        jb.lock().expect("lock").push(&AudioPacket {
            seq,
            sample_rate: 48000,
            channels: 2,
            samples: &samples,
        });
    }

    #[test]
    fn renderer_passthrough_and_mapping() {
        let jb = Mutex::new(JitterBuffer::new(5));
        push_stereo(&jb, 0, 480, 16384, -16384);
        let mut renderer = Renderer::new(48000, 4);
        let mut out = vec![1.0f32; 240 * 4];
        renderer.render(&jb, &mut out);
        for frame in out.as_chunks::<4>().0 {
            assert_eq!(frame, &[0.5, -0.5, 0.0, 0.0]);
        }
        assert_eq!(jb.lock().expect("lock").buffered_frames(), 240);

        let mut renderer = Renderer::new(48000, 2);
        let mut out = vec![0i16; 240 * 2];
        renderer.render(&jb, &mut out);
        let frames = out.as_chunks::<2>().0;
        assert!(frames.iter().all(|f| f[0] > 16000 && f[1] < -16000));
    }

    #[test]
    fn renderer_resamples() {
        let jb = Mutex::new(JitterBuffer::new(20));
        for seq in 0..10 {
            push_stereo(&jb, seq, 240, 8192, 8192);
        }
        let mut renderer = Renderer::new(44100, 2);
        let mut out = vec![0.0f32; 441 * 2];
        renderer.render(&jb, &mut out);
        // 441 output frames at 44.1 kHz consume 480 input frames
        assert_eq!(jb.lock().expect("lock").buffered_frames(), 2400 - 480);
        assert!(out[4..].iter().all(|&s| (s - 0.25).abs() < 1e-6));
    }
}
