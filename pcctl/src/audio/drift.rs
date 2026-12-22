//! The pure audio pump between the loopback capture and the render stream: a
//! frame-aligned ring buffer plus a drift controller. No Windows types, so every
//! rule here is unit-tested (PLAN-audio-mirror.md, "Clock drift", 7A, 14A).
//!
//!   capture packets ─► push / push_silence ─► [ ring, ≤ 200 ms + delay ] ─► render(out)
//!                                                │
//!          fill ─► moving average ─► outside target ±10 ms?   (target = 30 ms + --delay-ms)
//!                                     ├─ above ─► DropOne (skip one frame)
//!                                     ├─ below ─► PadOne  (repeat the last frame)
//!                                     └─ inside ─► Keep
//!
//!   render(out):  not primed ─► zeros until fill ≥ target, then primed
//!                 primed     ─► correction (≤ 1 per call) ─► copy frames
//!                                └─ ring runs dry ─► zeros for the rest, re-prime
//!
//! All buffers are allocated in `Pump::new`; nothing allocates afterwards.

/// Counters reported when the mirror stops (and every 10 s with `--verbose`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Audio actually lost or damaged: ring overflows and capture discontinuities.
    pub glitches: u64,
    /// Single frames dropped or repeated to follow clock drift.
    pub corrections: u64,
    /// The ring ran dry while playing. Normal when playback stops.
    pub underruns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Keep,
    DropOne,
    PadOne,
}

/// Target fill, allowed deviation and hard maximum, in milliseconds.
pub const TARGET_MS: u32 = 30;
pub const TOLERANCE_MS: u32 = 10;
pub const MAX_MS: u32 = 200;
/// Weight of each new fill sample in the moving average. One render call
/// happens about every 10 ms, so this averages over roughly half a second.
const ALPHA: f64 = 0.02;

pub struct Pump {
    frame_bytes: usize,
    ring: Box<[u8]>,
    /// Byte offset of the oldest frame.
    start: usize,
    /// Bytes stored.
    len: usize,
    last_frame: Box<[u8]>,
    target: usize,
    tolerance: usize,
    max: usize,
    average: f64,
    primed: bool,
    seen_first_packet: bool,
    stats: Stats,
}

impl Pump {
    /// `frame_bytes` is the format's `nBlockAlign`, `rate` its sample rate.
    /// `delay_ms` (`--delay-ms`, TODOS T11) is added to both the target fill and
    /// the maximum, so the output plays that much later and overflow still has
    /// the usual headroom.
    pub fn new(frame_bytes: usize, rate: u32, delay_ms: u32) -> Self {
        assert!(frame_bytes > 0 && rate > 0, "invalid audio format");
        let frames = |ms: u32| (rate as usize * ms as usize / 1000).max(1);
        let max = frames(MAX_MS + delay_ms);
        Self {
            frame_bytes,
            ring: vec![0; max * frame_bytes].into_boxed_slice(),
            start: 0,
            len: 0,
            last_frame: vec![0; frame_bytes].into_boxed_slice(),
            target: frames(TARGET_MS + delay_ms),
            tolerance: frames(TOLERANCE_MS),
            max,
            average: 0.0,
            primed: false,
            seen_first_packet: false,
            stats: Stats::default(),
        }
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// Frames currently buffered.
    pub fn fill(&self) -> usize {
        self.len / self.frame_bytes
    }

    pub fn target(&self) -> usize {
        self.target
    }

    pub fn tolerance(&self) -> usize {
        self.tolerance
    }

    pub fn capacity_bytes(&self) -> usize {
        self.ring.len()
    }

    pub fn is_primed(&self) -> bool {
        self.primed
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Note a capture packet's DATA_DISCONTINUITY flag. Windows always sets it on
    /// the first packet after a stream starts, so that one isn't a glitch.
    pub fn note_packet(&mut self, discontinuity: bool) {
        if discontinuity && self.seen_first_packet {
            self.stats.glitches += 1;
        }
        self.seen_first_packet = true;
    }

    /// Push captured frames. Returns whether any sample was non-zero, which is
    /// how the mirror tells real audio from digital silence (Idle mode, 13A).
    pub fn push(&mut self, data: &[u8]) -> bool {
        debug_assert_eq!(data.len() % self.frame_bytes, 0, "partial frame");
        let frames = data.len() / self.frame_bytes;
        let data = &data[..frames * self.frame_bytes];
        let audible = data.iter().any(|&b| b != 0);
        let kept = self.admit(frames);
        self.write_bytes(&data[(frames - kept) * self.frame_bytes..]);
        audible
    }

    /// Push frames of silence (a packet flagged AUDCLNT_BUFFERFLAGS_SILENT, whose
    /// data pointer must not be read).
    pub fn push_silence(&mut self, frames: usize) {
        let mut bytes = self.admit(frames) * self.frame_bytes;
        while bytes > 0 {
            let end = (self.start + self.len) % self.ring.len();
            let chunk = bytes.min(self.ring.len() - end);
            self.ring[end..end + chunk].fill(0);
            self.len += chunk;
            bytes -= chunk;
        }
    }

    /// Fill `out` (a whole number of frames) completely, applying at most one
    /// drift correction.
    pub fn render(&mut self, out: &mut [u8]) {
        debug_assert_eq!(out.len() % self.frame_bytes, 0, "partial frame");
        if !self.primed {
            if self.fill() < self.target {
                out.fill(0);
                return;
            }
            self.primed = true;
            self.average = self.fill() as f64;
        }
        let mut written = 0;
        match self.decide() {
            Action::Keep => {}
            Action::DropOne => {
                self.skip(1);
                self.stats.corrections += 1;
            }
            Action::PadOne => {
                if !out.is_empty() {
                    out[..self.frame_bytes].copy_from_slice(&self.last_frame);
                    written = self.frame_bytes;
                    self.stats.corrections += 1;
                }
            }
        }
        let got = self.read_bytes(&mut out[written..]);
        written += got;
        if written >= self.frame_bytes {
            self.last_frame.copy_from_slice(&out[written - self.frame_bytes..written]);
        }
        if written < out.len() {
            out[written..].fill(0);
            self.primed = false;
            self.stats.underruns += 1;
        }
    }

    /// Update the moving average with the current fill and choose a correction.
    pub fn decide(&mut self) -> Action {
        let fill = self.fill() as f64;
        self.average += (fill - self.average) * ALPHA;
        let (low, high) = ((self.target - self.tolerance) as f64, (self.target + self.tolerance) as f64);
        if self.average > high && self.fill() > 1 {
            Action::DropOne
        } else if self.average < low {
            Action::PadOne
        } else {
            Action::Keep
        }
    }

    /// Make room for `incoming` frames and return how many of them (the newest)
    /// to store. Over the 200 ms maximum, the oldest audio is dropped so that the
    /// fill after the push equals the target, and it counts as a glitch.
    fn admit(&mut self, incoming: usize) -> usize {
        if self.fill() + incoming <= self.max {
            return incoming;
        }
        self.stats.glitches += 1;
        let kept = incoming.min(self.target);
        self.skip(self.fill().saturating_sub(self.target - kept));
        kept
    }

    fn skip(&mut self, frames: usize) {
        let bytes = (frames * self.frame_bytes).min(self.len);
        self.start = (self.start + bytes) % self.ring.len();
        self.len -= bytes;
    }

    fn write_bytes(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let end = (self.start + self.len) % self.ring.len();
            let chunk = data.len().min(self.ring.len() - end);
            self.ring[end..end + chunk].copy_from_slice(&data[..chunk]);
            self.len += chunk;
            data = &data[chunk..];
        }
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> usize {
        let total = out.len().min(self.len);
        let mut done = 0;
        while done < total {
            let chunk = (total - done).min(self.ring.len() - self.start);
            out[done..done + chunk].copy_from_slice(&self.ring[self.start..self.start + chunk]);
            self.start = (self.start + chunk) % self.ring.len();
            self.len -= chunk;
            done += chunk;
        }
        total
    }
}
