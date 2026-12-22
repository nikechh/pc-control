//! Pump tests (PLAN-audio-mirror.md, "Clock drift", 7A, 14A).
//!
//! Frames carry a counter in their first 4 bytes (starting at 1, never 0), so the
//! tests can see exactly which frames came out, in what order, and which were
//! repeated (PadOne) or skipped (DropOne).

use pcctl::audio::drift::{Pump, Stats};

/// A 1 kHz "format": 1 frame per ms, so target = 30, tolerance = 10, max = 200 frames.
const RATE: u32 = 1000;

fn frames(fb: usize, from: u32, count: u32) -> Vec<u8> {
    let mut out = vec![0u8; fb * count as usize];
    fill_frames(&mut out, fb, from);
    out
}

fn fill_frames(out: &mut [u8], fb: usize, from: u32) {
    for (i, f) in out.chunks_mut(fb).enumerate() {
        let v = from + i as u32;
        f[..4].copy_from_slice(&v.to_le_bytes());
        for b in &mut f[4..] {
            *b = (v % 251) as u8 + 1;
        }
    }
}

fn counters(fb: usize, data: &[u8]) -> Vec<u32> {
    data.chunks(fb).map(|f| u32::from_le_bytes(f[..4].try_into().unwrap())).collect()
}

fn render(pump: &mut Pump, count: usize) -> Vec<u32> {
    let fb = pump.frame_bytes();
    let mut out = vec![0xAAu8; fb * count];
    pump.render(&mut out);
    counters(fb, &out)
}

#[test]
fn outputs_silence_until_the_target_fill_is_reached_then_plays_in_order() {
    let mut pump = Pump::new(4, RATE, 0);
    pump.push(&frames(4, 1, 29));
    assert_eq!(render(&mut pump, 10), vec![0; 10], "must not play before priming");
    assert!(!pump.is_primed());
    pump.push(&frames(4, 30, 1));
    assert_eq!(render(&mut pump, 10), (1..=10).collect::<Vec<_>>());
    assert!(pump.is_primed());
}

#[test]
fn silent_packets_push_zeros_and_are_not_audible() {
    let mut pump = Pump::new(8, RATE, 0);
    pump.push_silence(30);
    assert_eq!(pump.fill(), 30);
    assert_eq!(render(&mut pump, 30), vec![0; 30]);
    assert!(!pump.push(&[0u8; 8 * 5]), "digital silence isn't audible");
    assert!(pump.push(&frames(8, 1, 5)), "real samples are audible");
}

#[test]
fn the_first_discontinuity_after_a_start_is_not_a_glitch() {
    let mut pump = Pump::new(4, RATE, 0);
    pump.note_packet(true);
    pump.note_packet(false);
    assert_eq!(pump.stats().glitches, 0);
    pump.note_packet(true);
    assert_eq!(pump.stats().glitches, 1);
}

#[test]
fn overflow_drops_the_oldest_audio_down_to_the_target() {
    let mut pump = Pump::new(4, RATE, 0);
    pump.push(&frames(4, 1, 190));
    pump.push(&frames(4, 191, 20));
    assert_eq!(pump.stats().glitches, 1);
    assert_eq!(pump.fill(), 30);
    // The newest 30 frames survive: 181..=210.
    assert_eq!(render(&mut pump, 30), (181..=210).collect::<Vec<_>>());
}

#[test]
fn a_packet_larger_than_the_maximum_keeps_only_its_newest_frames() {
    let mut pump = Pump::new(4, RATE, 0);
    pump.push(&frames(4, 1, 250));
    assert_eq!(pump.stats().glitches, 1);
    assert_eq!(pump.fill(), 30);
    assert_eq!(render(&mut pump, 30), (221..=250).collect::<Vec<_>>());
}

#[test]
fn running_dry_pads_with_zeros_counts_an_underrun_and_reprimes() {
    let mut pump = Pump::new(4, RATE, 0);
    pump.push(&frames(4, 1, 30));
    let out = render(&mut pump, 40);
    assert_eq!(&out[..30], (1..=30).collect::<Vec<_>>().as_slice());
    assert_eq!(&out[30..], &[0; 10]);
    assert_eq!(pump.stats(), Stats { underruns: 1, ..Stats::default() });
    assert!(!pump.is_primed());
    pump.push(&frames(4, 31, 10));
    assert_eq!(render(&mut pump, 5), vec![0; 5], "re-primes before playing again");
}

#[test]
fn buffers_never_grow_after_construction() {
    let mut pump = Pump::new(32, 48_000, 0);
    let capacity = pump.capacity_bytes();
    for i in 0..2_000 {
        pump.push(&frames(32, i * 480 + 1, 480));
        if i % 7 == 0 {
            pump.push_silence(5_000);
        }
        render(&mut pump, 441);
    }
    assert_eq!(pump.capacity_bytes(), capacity);
}

/// Feed a source whose clock is `ppm` faster (+) or slower (−) than the sink's, in
/// 10 ms wakeups, for `seconds`. Checks the content of every output frame.
fn simulate(fb: usize, ppm: f64, seconds: u32, delay_ms: u32) -> (Stats, usize, usize) {
    let rate = 48_000u32;
    let mut pump = Pump::new(fb, rate, delay_ms);
    let per_tick_sink = (rate / 100) as usize;
    let per_tick_source = rate as f64 / 100.0 * (1.0 + ppm / 1e6);
    let mut owed = 0.0;
    let mut next = 1u32;
    let mut last_out = 0u32;
    let (mut min_fill, mut max_fill) = (usize::MAX, 0);
    let mut out = vec![0u8; fb * per_tick_sink];
    let mut input = vec![0u8; fb * (per_tick_sink + 2)];
    for tick in 0..seconds * 100 {
        owed += per_tick_source;
        let n = owed.floor() as u32;
        owed -= n as f64;
        let input = &mut input[..fb * n as usize];
        fill_frames(input, fb, next);
        pump.push(input);
        next += n;
        // Sample where the controller looks: after the capture, before the render.
        if tick >= 100 {
            min_fill = min_fill.min(pump.fill());
            max_fill = max_fill.max(pump.fill());
        }
        pump.render(&mut out);
        for f in out.chunks(fb) {
            let v = u32::from_le_bytes(f[..4].try_into().unwrap());
            if last_out != 0 {
                assert_ne!(v, 0, "tick {tick}: silence inside continuous audio");
                assert!(v == last_out || v == last_out + 1 || v == last_out + 2, "tick {tick}: {last_out} -> {v}");
            }
            last_out = v;
        }
    }
    (pump.stats(), min_fill, max_fill)
}

fn check_drift(fb: usize, ppm: f64) {
    let seconds = 3_600;
    let (stats, min_fill, max_fill) = simulate(fb, ppm, seconds, 0);
    // 48 kHz: target 1440 frames ± 480 tolerance, plus a little for the moving
    // average's lag (≤ 0.5 s of drift: 24 frames at 1000 ppm) and one frame of rounding.
    assert!(min_fill >= 1440 - 480 - 30, "{ppm} ppm: fill fell to {min_fill}");
    assert!(max_fill <= 1440 + 480 + 30, "{ppm} ppm: fill rose to {max_fill}");
    assert_eq!(stats.glitches, 0, "{ppm} ppm: {stats:?}");
    assert_eq!(stats.underruns, 0, "{ppm} ppm: {stats:?}");
    let drift_frames = (ppm.abs() * 48_000.0 * seconds as f64 / 1e6) as u64;
    assert!(
        stats.corrections.abs_diff(drift_frames) <= 1_000,
        "{ppm} ppm: {} corrections for {drift_frames} frames of drift",
        stats.corrections
    );
}

#[test]
fn a_fast_source_is_followed_for_an_hour_with_single_frame_drops() {
    check_drift(8, 100.0);
}

#[test]
fn a_slow_source_is_followed_for_an_hour_by_repeating_frames() {
    check_drift(8, -100.0);
}

#[test]
fn extreme_drift_is_still_followed() {
    check_drift(8, 1_000.0);
    check_drift(8, -1_000.0);
}

#[test]
fn matching_clocks_need_no_corrections() {
    let (stats, _, _) = simulate(8, 0.0, 600, 0);
    assert_eq!(stats, Stats::default());
}

#[test]
fn eight_channel_frames_stay_aligned() {
    check_drift(32, 100.0);
}

#[test]
fn a_delay_raises_the_target_so_playback_starts_that_much_later() {
    // T11: 100 ms extra at 1 frame/ms = 130 frames before anything plays.
    let mut pump = Pump::new(4, RATE, 100);
    assert_eq!(pump.target(), 130);
    pump.push(&frames(4, 1, 129));
    assert_eq!(render(&mut pump, 10), vec![0; 10]);
    pump.push(&frames(4, 130, 1));
    assert_eq!(render(&mut pump, 3), vec![1, 2, 3]);
}

#[test]
fn a_delay_keeps_its_headroom_against_overflow() {
    // Max grows with the delay, so a 2 s delay doesn't overflow at 2 s of fill.
    let mut pump = Pump::new(4, RATE, 2_000);
    pump.push(&frames(4, 1, 2_100));
    assert_eq!(pump.stats().glitches, 0);
    pump.push(&frames(4, 2_101, 200));
    assert_eq!(pump.stats().glitches, 1, "over 2 s + 200 ms is an overflow");
}

#[test]
fn drift_is_still_followed_with_a_delay() {
    let (stats, min_fill, max_fill) = simulate(8, 100.0, 600, 100);
    let target = 1_440 + 4_800;
    assert!(min_fill >= target - 480 - 30 && max_fill <= target + 480 + 30, "{min_fill}..{max_fill}");
    assert_eq!((stats.glitches, stats.underruns), (0, 0), "{stats:?}");
}
