//! Real-audio tests (PLAN-audio-mirror.md, "Testing", 10A; exit review 9A–12A).
//! Opt-in only:
//!
//!     $env:PCCTL_HW = "1"; cargo test -p pcctl --test audio_hardware -- --ignored --test-threads=1
//!
//! Devices (substring of the name, as with --to):
//!   PCCTL_AUDIO_TARGET   mirror target                         default "MAG"
//!   PCCTL_AUDIO_SOURCE   where the test tone plays             default: the default output
//!   PCCTL_AUDIO_SPARE    an output with nothing plugged in, for the
//!                        exclusive-mode and CLI tests          default "Digital"
//!
//! Set PCCTL_AUDIO_SOURCE to a spare output while you're listening on the
//! default one: the tone is then audible only on the target.
//!
//!   tone thread ──1 kHz──► source ──loopback──► mirror thread ──► target
//!                                                                  │
//!   test thread ◄──────────── record the target's own loopback ◄──┘
//!     check: level > threshold, ~2000 zero crossings/s, 0 glitches,
//!            our session on the target is Active while playing and not once Idle

use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pcctl::audio::wasapi::{self, Wasapi};
use pcctl::audio::{match_device, mirror, AudioIo, Endpoint, Event, MirrorOpts, WaitReason};

fn enabled() -> bool {
    let on = std::env::var("PCCTL_HW").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set PCCTL_HW=1 to run hardware tests");
    }
    on
}

fn var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

fn find(io: &mut Wasapi, query: &str) -> Endpoint {
    let endpoints = io.endpoints().unwrap();
    match_device(&endpoints, query).unwrap_or_else(|e| panic!("{e}\n(is it connected and awake?)")).clone()
}

/// The CLI tests need the mirror name free; skip rather than fight a real mirror.
fn mirror_already_running() -> bool {
    let running = wasapi::single_instance(wasapi::MIRROR_MUTEX).unwrap().is_none();
    if running {
        eprintln!("skipped: an audio mirror is already running (stop it with `pcctl audio stop`)");
    }
    running
}

/// Mirror in a thread until `stop`; returns the stats and every event.
fn spawn_mirror(
    opts: MirrorOpts,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<(Result<pcctl::audio::drift::Stats, pcctl::audio::Error>, Vec<Event>)> {
    std::thread::spawn(move || {
        let mut io = Wasapi::new().unwrap();
        io.boost_thread();
        let mut events = Vec::new();
        let stats = mirror::run(&mut io, &opts, &stop, &mut |e: &Event| events.push(e.clone()));
        (stats, events)
    })
}

#[test]
#[ignore = "reads the real audio devices; run with PCCTL_HW=1"]
fn lists_output_devices_and_the_default() {
    if !enabled() {
        return;
    }
    let mut io = Wasapi::new().unwrap();
    let endpoints = io.endpoints().unwrap();
    assert!(!endpoints.is_empty());
    let default = io.default_id().unwrap();
    assert!(endpoints.iter().any(|e| e.id == default), "default output not in the list");
    for e in &endpoints {
        eprintln!("{}  [{}]", e.name, io.mix_format(&e.id).unwrap());
    }
}

#[test]
#[ignore = "plays a quiet tone on the real outputs; run with PCCTL_HW=1"]
fn a_tone_on_the_source_arrives_on_the_target_then_the_mirror_idles() {
    if !enabled() {
        return;
    }
    let mut io = Wasapi::new().unwrap();
    let target = find(&mut io, &var("PCCTL_AUDIO_TARGET", "MAG"));
    let from = std::env::var("PCCTL_AUDIO_SOURCE").ok();
    let source = match &from {
        Some(q) => find(&mut io, q).id,
        None => io.default_id().unwrap(),
    };
    assert_ne!(source, target.id, "source and target are the same device");

    let stop = Arc::new(AtomicBool::new(false));
    let opts = MirrorOpts { to: target.name.clone(), from: from.clone(), ..Default::default() };
    let mirror = spawn_mirror(opts, stop.clone());
    let tone = {
        let source = source.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            Wasapi::new().unwrap().play_tone(&source, 1000.0, 0.05, Duration::from_secs(4), false).unwrap();
        })
    };

    // While the tone plays, our render stream on the target is an active session (11A).
    std::thread::sleep(Duration::from_millis(1200));
    let me = std::process::id();
    assert!(io.session_active(&target.id, me).unwrap(), "no active session on the target while mirroring");
    std::thread::sleep(Duration::from_millis(300));
    let (samples, rate) = io.record_loopback(&target.id, Duration::from_secs(2)).unwrap();
    tone.join().unwrap();

    // 5 s after the tone ends the mirror goes Idle and releases its streams: no
    // active session left, so it doesn't keep the PC awake (13A, 11A).
    std::thread::sleep(mirror::IDLE_AFTER + Duration::from_millis(1500));
    let still_active = io.session_active(&target.id, me).unwrap();
    stop.store(true, Ordering::SeqCst);
    let (stats, events) = mirror.join().unwrap();
    let stats = stats.unwrap();
    eprintln!("events: {events:?}\nstats: {stats:?}");

    // Ignore the first and last 100 ms of the recording.
    let skip = rate as usize / 10;
    assert!(samples.len() > 3 * skip, "recorded only {} samples", samples.len());
    let body = &samples[skip..samples.len() - skip];
    let rms = (body.iter().map(|s| s * s).sum::<f32>() / body.len() as f32).sqrt();
    let crossings = body.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
    let per_second = crossings as f32 * rate as f32 / body.len() as f32;
    eprintln!("target level {rms:.4} RMS, {per_second:.0} zero crossings/s");
    assert!(rms > 0.005, "target is silent (RMS {rms})");
    assert!((1900.0..2100.0).contains(&per_second), "not a 1 kHz tone: {per_second} crossings/s");
    assert_eq!(stats.glitches, 0, "{stats:?}");
    assert!(events.iter().any(|e| matches!(e, Event::Mirroring { .. })), "{events:?}");
    assert!(events.contains(&Event::Idle), "{events:?}");
    assert!(!still_active, "the session on the target is still active while idle");
}

#[test]
#[ignore = "holds a spare output in exclusive mode; run with PCCTL_HW=1"]
fn a_source_in_exclusive_mode_is_reported() {
    // Exit review 12A. The tone goes to the spare output (nothing plugged in).
    if !enabled() {
        return;
    }
    let mut io = Wasapi::new().unwrap();
    let spare = find(&mut io, &var("PCCTL_AUDIO_SPARE", "Digital"));
    let target = find(&mut io, &var("PCCTL_AUDIO_TARGET", "MAG"));
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = {
        let id = spare.id.clone();
        std::thread::spawn(move || {
            let result = Wasapi::new().unwrap().play_tone(&id, 1000.0, 0.05, Duration::from_secs(6), true);
            let _ = held_tx.send(result.clone());
            result
        })
    };
    // play_tone returns only at the end, or at once on failure.
    if let Ok(Err(e)) = held_rx.recv_timeout(Duration::from_millis(700)) {
        eprintln!("skipped: {} refuses exclusive mode here: {e}", spare.name);
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let opts = MirrorOpts { to: target.name.clone(), from: Some(spare.name.clone()), ..Default::default() };
    let mirror = spawn_mirror(opts, stop.clone());
    std::thread::sleep(Duration::from_secs(4));
    stop.store(true, Ordering::SeqCst);
    let (stats, events) = mirror.join().unwrap();
    holder.join().unwrap().unwrap();
    stats.unwrap();
    eprintln!("events: {events:?}");
    let reported = events.iter().any(|e| match e {
        Event::Waiting(WaitReason::SourceExclusive { .. }) => true,
        Event::Waiting(WaitReason::Io { reason, .. }) => reason.contains("exclusive"),
        _ => false,
    });
    assert!(reported, "no exclusive-mode message: {events:?}");
    assert!(!events.iter().any(|e| matches!(e, Event::Mirroring { .. })), "{events:?}");
}

// ---- The real binary (exit review 10A) ----------------------------------------

const EXE: &str = env!("CARGO_BIN_EXE_pcctl");

/// A mirror from the spare output (silent) to the target: it starts, then idles.
fn mirror_args() -> Vec<String> {
    let spare = var("PCCTL_AUDIO_SPARE", "Digital");
    vec!["audio".into(), "mirror".into(), "--to".into(), var("PCCTL_AUDIO_TARGET", "MAG"), "--from".into(), spare]
}

fn pcctl(args: &[&str]) -> Output {
    Command::new(EXE).args(args).output().unwrap()
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Wait until the child holds the mirror name (it got past startup checks).
/// Probing takes the name for a moment, so give the child a head start first:
/// probing while it starts could make *it* see "already running".
fn wait_until_running(child: &mut Child) {
    std::thread::sleep(Duration::from_millis(1500));
    let start = Instant::now();
    while wasapi::single_instance(wasapi::MIRROR_MUTEX).unwrap().is_some() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("the mirror exited during startup: {status:?}");
        }
        assert!(start.elapsed() < Duration::from_secs(5), "the mirror didn't start within 5 s");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "runs pcctl.exe against the real outputs; run with PCCTL_HW=1"]
fn ctrl_break_stops_the_cli_mirror_cleanly() {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    if !enabled() || mirror_already_running() {
        return;
    }
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut child = Command::new(EXE)
        .args(mirror_args())
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until_running(&mut child);
    if let Err(e) = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) } {
        let _ = child.kill();
        eprintln!("skipped: no console to send Ctrl+Break through ({e})");
        return;
    }
    let status = wait_exit(&mut child, Duration::from_secs(3)).unwrap_or_else(|| {
        let _ = child.kill();
        panic!("still running 3 s after Ctrl+Break")
    });
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(status.success(), "{status:?}");
    assert!(stdout.contains("started") && stdout.contains("stopped. glitches 0"), "{stdout}");
}

#[test]
#[ignore = "runs pcctl.exe hidden against the real outputs; run with PCCTL_HW=1"]
fn a_hidden_mirror_refuses_a_second_copy_and_audio_stop_ends_it() {
    if !enabled() || mirror_already_running() {
        return;
    }
    // The way autostart runs it, with the log redirected to a scratch folder.
    let scratch = std::env::temp_dir().join(format!("pcctl-hw-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let conhost = format!(r"{}\System32\conhost.exe", var("SystemRoot", r"C:\Windows"));
    let mut args = vec!["--headless".to_string(), EXE.to_string()];
    args.extend(mirror_args());
    args.extend(["--wait".into(), "--log".into()]);
    // Spawned exactly like `audio autostart` starts it (main.rs `start_hidden`):
    // no console and null stdio. conhost --headless with an inherited stdout
    // pipe exits at once without running pcctl.
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut child = Command::new(conhost)
        .args(&args)
        .env("LOCALAPPDATA", &scratch)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until_running(&mut child);

    let second = pcctl(&mirror_args().iter().map(String::as_str).collect::<Vec<_>>());
    let err = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "{err}");
    assert!(err.contains("already running") && err.contains("pcctl audio stop"), "{err}");

    let stop = pcctl(&["audio", "stop"]);
    let said = String::from_utf8_lossy(&stop.stdout);
    assert!(stop.status.success() && said.contains("audio mirror stopped"), "{said}");
    let status = wait_exit(&mut child, Duration::from_secs(3)).expect("conhost still running after audio stop");
    assert!(status.success(), "{status:?}");
    let log = std::fs::read_to_string(scratch.join("pc-control").join("audio-mirror.log")).unwrap();
    eprintln!("{log}");
    assert!(log.contains("started") && log.contains("stopped. glitches 0"), "{log}");
    let again = pcctl(&["audio", "stop"]);
    assert!(String::from_utf8_lossy(&again.stdout).contains("no audio mirror is running"));
    let _ = std::fs::remove_dir_all(&scratch);
}
