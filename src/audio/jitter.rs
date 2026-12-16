//! Receiver-side jitter buffer for [`AudioPacket`]s.
//!
//! Holds interleaved i16 frames. Output is silence until the buffer has
//! been filled to its target level ("primed"); an underrun outputs silence
//! for the remainder and unprimes it again. If the buffer grows past
//! `target + MAX_EXTRA_MS` the oldest frames are dropped down to the
//! target, which also absorbs sender/receiver clock drift.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use lan_mouse_proto::AudioPacket;

/// headroom above the target before old frames are dropped
pub(crate) const MAX_EXTRA_MS: u32 = 40;

/// Allow short reorders but follow a restarted sender immediately.
const REORDER_WINDOW: i32 = 64;
const MAX_FORWARD_JUMP: i32 = 1000;

/// interval between statistics reports
pub(crate) const REPORT_INTERVAL: Duration = Duration::from_secs(10);

/// format assumed until the first packet arrives
const DEFAULT_RATE: u32 = 48000;
const DEFAULT_CHANNELS: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct JitterStats {
    /// packets accepted
    pub packets: u64,
    /// frames accepted
    pub frames: u64,
    /// times the buffer ran dry while playing
    pub underruns: u64,
    /// times old frames were dropped because the buffer was too full
    pub overflow_drops: u64,
    /// frames dropped by overflow handling
    pub dropped_frames: u64,
    /// packets missing according to their sequence numbers
    pub lost: u64,
    /// duplicate or out-of-order packets that were discarded
    pub late: u64,
}

impl JitterStats {
    /// true if any error counter differs (packets are not an error)
    fn errors_differ(&self, other: &Self) -> bool {
        (self.underruns, self.overflow_drops, self.lost, self.late)
            != (
                other.underruns,
                other.overflow_drops,
                other.lost,
                other.late,
            )
    }
}

/// periodic statistics snapshot, see [`JitterBuffer::take_report`]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JitterReport {
    pub stats: JitterStats,
    /// error counters changed since the previous report
    pub changed: bool,
    pub buffered_ms: u32,
    /// frames received per second since the previous report
    pub frames_per_sec: u32,
}

pub(crate) struct JitterBuffer {
    target_ms: u32,
    sample_rate: u32,
    channels: usize,
    target_frames: usize,
    max_frames: usize,
    samples: VecDeque<i16>,
    primed: bool,
    last_seq: Option<u32>,
    stats: JitterStats,
    reported: JitterStats,
    last_report: Option<Instant>,
}

fn ms_to_frames(ms: u32, rate: u32) -> usize {
    (ms as u64 * rate as u64 / 1000) as usize
}

impl JitterBuffer {
    pub(crate) fn new(target_ms: u32) -> Self {
        let mut buffer = Self {
            target_ms,
            sample_rate: DEFAULT_RATE,
            channels: DEFAULT_CHANNELS,
            target_frames: 0,
            max_frames: 0,
            samples: VecDeque::new(),
            primed: false,
            last_seq: None,
            stats: Default::default(),
            reported: Default::default(),
            last_report: None,
        };
        buffer.set_format(DEFAULT_RATE, DEFAULT_CHANNELS);
        buffer
    }

    fn set_format(&mut self, sample_rate: u32, channels: usize) {
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.target_frames = ms_to_frames(self.target_ms, sample_rate).max(1);
        self.max_frames = self.target_frames + ms_to_frames(MAX_EXTRA_MS, sample_rate);
        let cap = (self.max_frames + ms_to_frames(10, sample_rate)) * channels;
        self.samples = VecDeque::with_capacity(cap);
        self.reset();
    }

    /// Discard the previous stream while retaining cumulative statistics.
    pub(crate) fn reset(&mut self) {
        self.samples.clear();
        self.primed = false;
        self.last_seq = None;
    }

    /// current stream format: (sample rate, channels)
    pub(crate) fn format(&self) -> (u32, usize) {
        (self.sample_rate, self.channels)
    }

    pub(crate) fn buffered_frames(&self) -> usize {
        self.samples.len() / self.channels
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> JitterStats {
        self.stats
    }

    /// insert a received packet
    pub(crate) fn push(&mut self, packet: &AudioPacket) {
        let channels = packet.channels as usize;
        if packet.sample_rate == 0 {
            return;
        }
        if (packet.sample_rate, channels) != (self.sample_rate, self.channels) {
            log::info!(
                "audio stream format: {} Hz, {} channel(s)",
                packet.sample_rate,
                channels
            );
            self.set_format(packet.sample_rate, channels);
        }

        if let Some(last) = self.last_seq {
            let diff = packet.seq.wrapping_sub(last) as i32;
            if !(-REORDER_WINDOW..=MAX_FORWARD_JUMP).contains(&diff) {
                self.reset();
            } else if diff <= 0 {
                self.stats.late += 1;
                return;
            } else {
                self.stats.lost += (diff - 1) as u64;
            }
        }
        self.last_seq = Some(packet.seq);
        self.stats.packets += 1;
        self.stats.frames += packet.frames() as u64;

        let (samples, _) = packet.samples.as_chunks::<2>();
        self.samples
            .extend(samples.iter().map(|&b| i16::from_le_bytes(b)));

        let buffered = self.buffered_frames();
        if buffered > self.max_frames {
            let drop_frames = buffered - self.target_frames;
            self.samples.drain(..drop_frames * self.channels);
            self.stats.overflow_drops += 1;
            self.stats.dropped_frames += drop_frames as u64;
        }
    }

    /// Fill `out` (interleaved, `out.len()` a multiple of the channel count)
    /// with buffered frames, padding with silence. Returns the number of
    /// frames of real audio written.
    pub(crate) fn pop(&mut self, out: &mut [i16]) -> usize {
        let frames_out = out.len() / self.channels;
        if !self.primed {
            if self.buffered_frames() >= self.target_frames {
                self.primed = true;
            } else {
                out.fill(0);
                return 0;
            }
        }
        let frames = frames_out.min(self.buffered_frames());
        let n = frames * self.channels;
        for (o, s) in out[..n].iter_mut().zip(self.samples.drain(..n)) {
            *o = s;
        }
        out[n..].fill(0);
        if frames < frames_out {
            self.stats.underruns += 1;
            self.primed = false;
        }
        frames
    }

    /// Returns a statistics report every [`REPORT_INTERVAL`].
    pub(crate) fn take_report(&mut self, now: Instant) -> Option<JitterReport> {
        let Some(last) = self.last_report else {
            self.last_report = Some(now);
            return None;
        };
        if now.duration_since(last) < REPORT_INTERVAL {
            return None;
        }
        let changed = self.stats.errors_differ(&self.reported);
        let elapsed = now.duration_since(last).as_secs_f64();
        let frames_per_sec = ((self.stats.frames - self.reported.frames) as f64 / elapsed) as u32;
        self.reported = self.stats;
        self.last_report = Some(now);
        let buffered_ms = (self.buffered_frames() as u64 * 1000 / self.sample_rate as u64) as u32;
        Some(JitterReport {
            stats: self.stats,
            changed,
            buffered_ms,
            frames_per_sec,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48000;
    /// 5 ms packets
    const PACKET_FRAMES: usize = 240;

    fn pcm(frames: usize, channels: usize, value: i16) -> Vec<u8> {
        std::iter::repeat_n(value.to_le_bytes(), frames * channels)
            .flatten()
            .collect()
    }

    fn push(jb: &mut JitterBuffer, seq: u32, frames: usize, value: i16) {
        let samples = pcm(frames, 2, value);
        jb.push(&AudioPacket {
            seq,
            sample_rate: RATE,
            channels: 2,
            samples: &samples,
        });
    }

    fn pop(jb: &mut JitterBuffer, frames: usize) -> (usize, Vec<i16>) {
        let mut out = vec![-1i16; frames * 2];
        let n = jb.pop(&mut out);
        (n, out)
    }

    #[test]
    fn silence_until_primed() {
        let mut jb = JitterBuffer::new(20); // 960 frames
        push(&mut jb, 0, PACKET_FRAMES, 7);
        push(&mut jb, 1, PACKET_FRAMES, 7);
        push(&mut jb, 2, PACKET_FRAMES, 7);
        let (n, out) = pop(&mut jb, 480);
        assert_eq!(n, 0);
        assert!(out.iter().all(|&s| s == 0));
        assert_eq!(jb.buffered_frames(), 3 * PACKET_FRAMES);

        push(&mut jb, 3, PACKET_FRAMES, 7);
        let (n, out) = pop(&mut jb, 480);
        assert_eq!(n, 480);
        assert!(out.iter().all(|&s| s == 7));
        assert_eq!(jb.buffered_frames(), 480);
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn underrun_pads_and_unprimes() {
        let mut jb = JitterBuffer::new(10); // 480 frames
        push(&mut jb, 0, PACKET_FRAMES, 3);
        push(&mut jb, 1, PACKET_FRAMES, 3);
        let (n, _) = pop(&mut jb, 400);
        assert_eq!(n, 400);
        // 80 frames left, ask for 200
        let (n, out) = pop(&mut jb, 200);
        assert_eq!(n, 80);
        assert!(out[..160].iter().all(|&s| s == 3));
        assert!(out[160..].iter().all(|&s| s == 0));
        assert_eq!(jb.stats().underruns, 1);
        // unprimed again: one packet is not enough
        push(&mut jb, 2, PACKET_FRAMES, 3);
        assert_eq!(pop(&mut jb, 100).0, 0);
        // an empty, unprimed buffer does not count further underruns
        assert_eq!(jb.stats().underruns, 1);
        push(&mut jb, 3, PACKET_FRAMES, 3);
        assert_eq!(pop(&mut jb, 100).0, 100);
    }

    #[test]
    fn overflow_drops_oldest_to_target() {
        let mut jb = JitterBuffer::new(20); // target 960, max 960 + 1920
        let mut seq = 0;
        // 12 packets = 2880 frames == max: no drop yet
        for _ in 0..12 {
            push(&mut jb, seq, PACKET_FRAMES, seq as i16);
            seq += 1;
        }
        assert_eq!(jb.buffered_frames(), 2880);
        assert_eq!(jb.stats().overflow_drops, 0);
        push(&mut jb, seq, PACKET_FRAMES, seq as i16);
        assert_eq!(jb.buffered_frames(), 960);
        assert_eq!(jb.stats().overflow_drops, 1);
        assert_eq!(jb.stats().dropped_frames, 3120 - 960);
        // the newest audio is kept: packets 9..=12
        let (n, out) = pop(&mut jb, 960);
        assert_eq!(n, 960);
        assert_eq!(out[0], 9);
        assert_eq!(*out.last().expect("sample"), 12);
    }

    #[test]
    fn duplicates_and_late_packets_dropped() {
        let mut jb = JitterBuffer::new(5);
        push(&mut jb, 10, PACKET_FRAMES, 1);
        push(&mut jb, 10, PACKET_FRAMES, 1); // duplicate
        push(&mut jb, 9, PACKET_FRAMES, 1); // older
        assert_eq!(jb.stats().late, 2);
        assert_eq!(jb.stats().packets, 1);
        assert_eq!(jb.buffered_frames(), PACKET_FRAMES);
    }

    #[test]
    fn loss_counted_without_inserting_silence() {
        let mut jb = JitterBuffer::new(5);
        push(&mut jb, 1, PACKET_FRAMES, 1);
        push(&mut jb, 4, PACKET_FRAMES, 1);
        assert_eq!(jb.stats().lost, 2);
        assert_eq!(jb.buffered_frames(), 2 * PACKET_FRAMES);
    }

    #[test]
    fn sequence_wraps() {
        let mut jb = JitterBuffer::new(5);
        push(&mut jb, u32::MAX - 1, PACKET_FRAMES, 1);
        push(&mut jb, u32::MAX, PACKET_FRAMES, 1);
        push(&mut jb, 0, PACKET_FRAMES, 1);
        push(&mut jb, 2, PACKET_FRAMES, 1);
        push(&mut jb, u32::MAX, PACKET_FRAMES, 1); // late across the wrap
        let stats = jb.stats();
        assert_eq!(stats.packets, 4);
        assert_eq!(jb.buffered_frames(), 4 * PACKET_FRAMES);
        assert_eq!(stats.lost, 1);
        assert_eq!(stats.late, 1);
    }

    #[test]
    fn restart_at_zero_replaces_queued_audio() {
        let mut jb = JitterBuffer::new(5);
        push(&mut jb, 900, PACKET_FRAMES, 1);
        push(&mut jb, 836, PACKET_FRAMES, 2); // exactly 64 behind
        assert_eq!(jb.stats().late, 1);
        push(&mut jb, 0, PACKET_FRAMES, 3);
        assert_eq!(jb.stats().packets, 2);
        assert_eq!(jb.buffered_frames(), PACKET_FRAMES);
        assert_eq!(pop(&mut jb, 1), (1, vec![3, 3]));
    }

    #[test]
    fn reconnect_forgets_sequence_and_requires_priming_again() {
        let mut jb = JitterBuffer::new(10);
        push(&mut jb, 5, 2 * PACKET_FRAMES, 1);
        assert_eq!(pop(&mut jb, 1).0, 1);
        jb.reset();
        push(&mut jb, 0, PACKET_FRAMES, 2);
        assert_eq!(jb.stats().late, 0);
        assert_eq!(jb.buffered_frames(), PACKET_FRAMES);
        assert_eq!(pop(&mut jb, 1).0, 0);
        push(&mut jb, 1, PACKET_FRAMES, 2);
        assert_eq!(pop(&mut jb, 1), (1, vec![2, 2]));
    }

    #[test]
    fn sender_restart_resyncs() {
        let mut jb = JitterBuffer::new(5);
        push(&mut jb, 500_000, PACKET_FRAMES, 1);
        // sender restarted from 0: far "behind", must not be dropped as late
        push(&mut jb, 0, PACKET_FRAMES, 1);
        push(&mut jb, 1, PACKET_FRAMES, 1);
        let stats = jb.stats();
        assert_eq!(stats.packets, 3);
        assert_eq!(stats.late, 0);
        assert_eq!(stats.lost, 0);
    }

    #[test]
    fn format_change_resets() {
        let mut jb = JitterBuffer::new(10);
        push(&mut jb, 0, PACKET_FRAMES, 1);
        let samples = pcm(441, 1, 5);
        jb.push(&AudioPacket {
            seq: 100,
            sample_rate: 44100,
            channels: 1,
            samples: &samples,
        });
        assert_eq!(jb.format(), (44100, 1));
        assert_eq!(jb.buffered_frames(), 441); // target 441 frames => primed
        let mut out = vec![0i16; 441];
        assert_eq!(jb.pop(&mut out), 441);
        assert!(out.iter().all(|&s| s == 5));
    }

    #[test]
    fn reports_every_interval() {
        let mut jb = JitterBuffer::new(5);
        let t0 = Instant::now();
        assert_eq!(jb.take_report(t0), None);
        push(&mut jb, 0, PACKET_FRAMES, 1);
        assert_eq!(jb.take_report(t0 + Duration::from_secs(1)), None);
        let report = jb.take_report(t0 + REPORT_INTERVAL).expect("report");
        assert!(!report.changed);
        assert_eq!(report.stats.packets, 1);
        assert_eq!(report.buffered_ms, 5);
        assert_eq!(report.stats.frames, PACKET_FRAMES as u64);
        assert_eq!(report.frames_per_sec, 24); // 240 frames in 10 s

        push(&mut jb, 5, PACKET_FRAMES, 1);
        assert_eq!(jb.take_report(t0 + REPORT_INTERVAL), None);
        let report = jb.take_report(t0 + 2 * REPORT_INTERVAL).expect("report");
        assert!(report.changed);
        assert_eq!(report.stats.lost, 4);
        let report = jb.take_report(t0 + 3 * REPORT_INTERVAL).expect("report");
        assert!(!report.changed);
    }
}
