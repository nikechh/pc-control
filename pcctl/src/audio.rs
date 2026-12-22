//! Audio mirror: copy what plays on one output device to a second one
//! (`pcctl audio list | mirror`). Design and review decisions: PLAN-audio-mirror.md.
//!
//!   audio.rs     pure pieces: options, name matching, HRESULT table, events, AudioIo
//!   drift.rs     pure ring buffer + clock-drift controller
//!   mirror.rs    state machine over AudioIo (tested with a scripted fake)
//!   wasapi.rs    the real AudioIo: COM/WASAPI, the only unsafe code
//!   service.rs   the mirror as a hidden background process: start, stop, autostart

pub mod drift;
pub mod log;
pub mod mirror;
#[cfg(windows)]
pub mod service;
#[cfg(windows)]
pub mod wasapi;

use std::fmt;
use std::time::Duration;

use drift::{Pump, Stats};

/// A render (output) endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorOpts {
    pub to: String,
    /// `None` = follow the Windows default output.
    pub from: Option<String>,
    /// Extra delay added on the target side, to line the outputs up (TODOS T11).
    pub delay_ms: u32,
    /// Wait for a device that's missing at startup instead of failing (autostart, T10).
    pub wait: bool,
    /// Write events to the log file instead of the console (autostart, T10).
    pub log: bool,
    pub verbose: bool,
}

/// Longest accepted `--delay-ms`. The ring holds the delay, so this bounds its size.
pub const MAX_DELAY_MS: u32 = 2_000;

impl MirrorOpts {
    /// Parse the arguments after `pcctl audio mirror` (11A).
    pub fn parse(args: &[&str]) -> Result<Self, String> {
        let mut o = Self::default();
        let (mut to, mut delay) = (None, None);
        let mut rest = args.iter();
        while let Some(&arg) = rest.next() {
            let switch = match arg {
                "--verbose" | "-v" => Some(&mut o.verbose),
                "--wait" => Some(&mut o.wait),
                "--log" => Some(&mut o.log),
                _ => None,
            };
            if let Some(flag) = switch {
                if *flag {
                    return Err(format!("{arg} given twice"));
                }
                *flag = true;
                continue;
            }
            let (slot, example) = match arg {
                "--to" => (&mut to, "MAG"),
                "--from" => (&mut o.from, "HyperX"),
                "--delay-ms" => (&mut delay, "40"),
                other => return Err(format!("unknown argument \"{other}\"")),
            };
            if slot.is_some() {
                return Err(format!("{arg} given twice"));
            }
            match rest.next() {
                Some(value) if !value.starts_with("--") && !value.trim().is_empty() => {
                    if value.contains('"') {
                        return Err(format!("{arg} can't contain a double quote"));
                    }
                    *slot = Some(value.to_string());
                }
                _ => return Err(format!("{arg} needs a value, e.g. {arg} {example}")),
            }
        }
        o.to = to.ok_or("missing --to <device>; see `pcctl audio list` for names")?;
        if o.from.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(&o.to)) {
            return Err("--from and --to are the same device; that would feed back into itself".into());
        }
        if let Some(d) = delay {
            o.delay_ms = d
                .parse()
                .ok()
                .filter(|ms| *ms <= MAX_DELAY_MS)
                .ok_or(format!("--delay-ms must be a whole number of milliseconds from 0 to {MAX_DELAY_MS}"))?;
        }
        Ok(o)
    }

    /// The arguments that `parse` turns back into these options.
    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec!["--to".to_string(), self.to.clone()];
        if let Some(from) = &self.from {
            args.extend(["--from".to_string(), from.clone()]);
        }
        if self.delay_ms > 0 {
            args.extend(["--delay-ms".to_string(), self.delay_ms.to_string()]);
        }
        for (on, flag) in [(self.wait, "--wait"), (self.log, "--log"), (self.verbose, "--verbose")] {
            if on {
                args.push(flag.to_string());
            }
        }
        args
    }
}

/// The command line the autostart entry runs (T10): `conhost --headless` hosts the
/// console program without a window, and the mirror waits for devices and logs.
/// Every argument is quoted; `parse` already refuses values containing quotes.
pub fn autostart_command(conhost: &str, exe: &str, opts: &MirrorOpts) -> String {
    let quote = |a: &str| if a.starts_with("--") { a.to_string() } else { format!("\"{a}\"") };
    let args = autostart_args(exe, opts);
    let mut parts = vec![quote(conhost), args[0].clone(), quote(&args[1]), args[2].clone(), args[3].clone()];
    parts.extend(args[4..].iter().map(|a| quote(a)));
    parts.join(" ")
}

/// The arguments after conhost.exe, unquoted, so `audio autostart` can also start
/// the hidden mirror right away (exit review 2A).
pub fn autostart_args(exe: &str, opts: &MirrorOpts) -> Vec<String> {
    let opts = MirrorOpts { wait: true, log: true, verbose: false, ..opts.clone() };
    let mut args = vec!["--headless".to_string(), exe.to_string(), "audio".into(), "mirror".into()];
    args.extend(opts.to_args());
    args
}

/// The pcctl.exe path inside a stored autostart command (the second quoted
/// string), to warn when it was moved or deleted (exit review 2A).
pub fn autostart_exe(command: &str) -> Option<&str> {
    command.split('"').nth(3).filter(|s| !s.is_empty())
}

/// The mirror options inside a stored autostart command, so the GUI can show
/// which output and delay it uses. The inverse of [`autostart_command`].
pub fn autostart_opts(command: &str) -> Option<MirrorOpts> {
    let (_, args) = command.split_once(" audio mirror ")?;
    // Odd pieces are the quoted values; the rest is flags separated by spaces.
    let args: Vec<&str> = args
        .split('"')
        .enumerate()
        .flat_map(|(i, piece)| if i % 2 == 1 { vec![piece] } else { piece.split_whitespace().collect() })
        .collect();
    MirrorOpts::parse(&args).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchError {
    None { query: String, candidates: Vec<String> },
    Ambiguous { query: String, matches: Vec<String> },
}

impl std::error::Error for MatchError {}

impl fmt::Display for MatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None { query, candidates } => {
                write!(f, "no output device matches \"{query}\" (is it connected and on?). Output devices:")?;
                candidates.iter().try_for_each(|c| write!(f, "\n  {c}"))
            }
            Self::Ambiguous { query, matches } => {
                write!(f, "\"{query}\" matches more than one output device; use more of the name:")?;
                matches.iter().try_for_each(|c| write!(f, "\n  {c}"))
            }
        }
    }
}

/// Find the endpoint whose friendly name matches `query`: an exact
/// (case-insensitive) name wins, otherwise exactly one substring match.
pub fn match_device<'a>(endpoints: &'a [Endpoint], query: &str) -> Result<&'a Endpoint, MatchError> {
    let q = query.to_lowercase();
    if let Some(exact) = endpoints.iter().find(|e| e.name.to_lowercase() == q) {
        return Ok(exact);
    }
    let hits: Vec<&Endpoint> = endpoints.iter().filter(|e| e.name.to_lowercase().contains(&q)).collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(MatchError::None { query: query.into(), candidates: endpoints.iter().map(|e| e.name.clone()).collect() }),
        many => Err(MatchError::Ambiguous { query: query.into(), matches: many.iter().map(|e| e.name.clone()).collect() }),
    }
}

/// HRESULTs the mirror treats specially (values from the Windows SDK; a test in
/// `wasapi.rs` checks them against the `windows` crate).
pub mod hr {
    pub const AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
    pub const AUDCLNT_E_DEVICE_IN_USE: i32 = 0x8889_000A_u32 as i32;
    pub const AUDCLNT_E_ENDPOINT_CREATE_FAILED: i32 = 0x8889_000F_u32 as i32;
    pub const AUDCLNT_E_SERVICE_NOT_RUNNING: i32 = 0x8889_0010_u32 as i32;
    pub const AUDCLNT_E_RESOURCES_INVALIDATED: i32 = 0x8889_0026_u32 as i32;
    pub const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32 as i32;
    /// HRESULT_FROM_WIN32(ERROR_NOT_FOUND)
    pub const NOT_FOUND: i32 = 0x8007_0490_u32 as i32;
    /// HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)
    pub const FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
    pub const RPC_E_DISCONNECTED: i32 = 0x8001_0108_u32 as i32;
    /// HRESULT_FROM_WIN32(RPC_S_SERVER_UNAVAILABLE)
    pub const RPC_S_SERVER_UNAVAILABLE: i32 = 0x8007_06BA_u32 as i32;
    pub const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
}

/// Is this error worth waiting out (6A)? `Some(reason)` = recoverable: release
/// everything, rebuild from the enumerator up, and retry. `None` = a real bug or
/// an unsupported setup: stop with the error.
pub fn classify(code: i32) -> Option<&'static str> {
    match code {
        hr::AUDCLNT_E_DEVICE_INVALIDATED | hr::AUDCLNT_E_RESOURCES_INVALIDATED | hr::NOT_FOUND | hr::FILE_NOT_FOUND => {
            Some("was removed or changed")
        }
        hr::AUDCLNT_E_DEVICE_IN_USE => Some("is in use by another app (exclusive mode)"),
        hr::AUDCLNT_E_SERVICE_NOT_RUNNING
        | hr::AUDCLNT_E_ENDPOINT_CREATE_FAILED
        | hr::RPC_E_DISCONNECTED
        | hr::RPC_S_SERVER_UNAVAILABLE => Some("is unavailable while Windows Audio restarts"),
        _ => None,
    }
}

/// Which device an I/O error is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Target,
    Neither,
}

/// A failed audio call, as data, so the fake `AudioIo` can produce them too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoError {
    pub code: i32,
    pub op: &'static str,
    pub side: Side,
    pub message: String,
}

impl IoError {
    pub fn new(code: i32, op: &'static str, side: Side) -> Self {
        Self { code, op, side, message: String::new() }
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed (0x{:08X})", self.op, self.code as u32)?;
        if !self.message.is_empty() {
            write!(f, ": {}", self.message.trim_end())?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Match(#[from] MatchError),
    #[error("\"{0}\" is both the source and the target; that would feed back into itself")]
    SameDevice(String),
    #[error("an audio mirror is already running (maybe hidden, from autostart); stop it with `pcctl audio stop`")]
    AlreadyRunning,
    #[error(
        "{0}{hint}",
        hint = if .0.code == hr::AUDCLNT_E_UNSUPPORTED_FORMAT {
            "\nThe target device can't play the source's format, even with Windows' conversion."
        } else {
            ""
        }
    )]
    Io(IoError),
}

/// What an open pair of streams looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub frame_bytes: usize,
    pub rate: u32,
    /// Human-readable, e.g. "48000 Hz, 2 ch, 32-bit float".
    pub format: String,
}

/// Why the mirror isn't playing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    /// A `--to`/`--from` name currently matches no device.
    Missing { query: String },
    /// The default output is the target (1A).
    SameDevice { name: String },
    /// Loopback delivers nothing while the source's meter shows sound.
    SourceExclusive { name: String },
    /// The target stopped consuming audio (2A).
    TargetStalled { name: String },
    /// A recoverable error from `classify` (6A).
    Io { device: String, reason: &'static str },
    /// An error `classify` doesn't know, retried because of `--wait` (exit review 1A).
    Unexpected { device: String, error: String },
}

impl fmt::Display for WaitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { query } => write!(f, "waiting for \"{query}\" to appear"),
            Self::SameDevice { name } => {
                write!(f, "paused: the default output is now the mirror target ({name}); switch it back to resume")
            }
            Self::SourceExclusive { name } => {
                write!(f, "paused: {name} is in exclusive mode (a game?); can't mirror until it's released")
            }
            Self::TargetStalled { name } => write!(f, "waiting: {name} stopped playing (monitor asleep?)"),
            Self::Io { device, reason } => write!(f, "waiting: {device} {reason}"),
            Self::Unexpected { device, error } => write!(f, "waiting: unexpected error on {device}, retrying in 30 s: {error}"),
        }
    }
}

/// State changes the mirror reports. Each is emitted once per change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Startup checks passed; `to` is the matched device name.
    Started { to: String },
    Mirroring { from: String, to: String, format: String },
    Waiting(WaitReason),
    Idle,
    Stats(Stats),
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started { to } => write!(f, "mirror to {to} started (stop: Ctrl+C or `pcctl audio stop`)"),
            Self::Mirroring { from, to, format } => write!(f, "mirroring {from} -> {to} ({format})"),
            Self::Waiting(reason) => write!(f, "{reason}"),
            Self::Idle => write!(f, "idle: nothing playing (streams released until sound starts)"),
            Self::Stats(s) => write!(f, "glitches {}, drift corrections {}, underruns {}", s.glitches, s.corrections, s.underruns),
        }
    }
}

/// Everything the mirror needs from the audio system (9A). Real: `wasapi::Wasapi`.
/// Tests: a scripted fake with its own clock.
pub trait AudioIo {
    /// Monotonic time since an arbitrary start.
    fn now(&self) -> Duration;
    fn endpoints(&mut self) -> Result<Vec<Endpoint>, IoError>;
    fn default_id(&mut self) -> Result<String, IoError>;
    /// Open loopback capture on `source` and a render stream on `target` in the
    /// source's format, and start both.
    fn open(&mut self, source: &str, target: &str) -> Result<StreamInfo, IoError>;
    /// Release both streams (no-op if none are open).
    fn close(&mut self);
    /// Release everything, including the device enumerator, after the audio
    /// service went away.
    fn reset(&mut self);
    /// Wait for the render event, at most `timeout`. Sleeps when no stream is open.
    fn wait(&mut self, timeout: Duration) -> Result<(), IoError>;
    /// Drain every captured packet into the pump. Returns (packets, audible packets).
    fn read_into(&mut self, pump: &mut Pump) -> Result<(u32, u32), IoError>;
    /// Fill the render buffer's free space from the pump. Returns frames written.
    fn write_from(&mut self, pump: &mut Pump) -> Result<u32, IoError>;
    /// Peak level (0.0–1.0) of what's playing on `device`, without opening a stream.
    fn peak(&mut self, device: &str) -> Result<f32, IoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eps(names: &[&str]) -> Vec<Endpoint> {
        names.iter().enumerate().map(|(i, n)| Endpoint { id: format!("id{i}"), name: n.to_string() }).collect()
    }

    const PC: &[&str] = &[
        "Headphones (HyperX Cloud III Wireless)",
        "MAG 274QRFW (NVIDIA High Definition Audio)",
        "S22D390 (NVIDIA High Definition Audio)",
        "Digital Output (High Definition Audio Device)",
    ];

    #[test]
    fn parse_accepts_to_from_and_verbose_in_any_order() {
        assert_eq!(
            MirrorOpts::parse(&["--verbose", "--to", "MAG", "--from", "HyperX"]).unwrap(),
            MirrorOpts { to: "MAG".into(), from: Some("HyperX".into()), verbose: true, ..Default::default() }
        );
        assert_eq!(MirrorOpts::parse(&["--to", "MAG"]).unwrap(), MirrorOpts { to: "MAG".into(), ..Default::default() });
    }

    #[test]
    fn parse_rejects_bad_arguments() {
        for (args, expect) in [
            (&[][..], "missing --to"),
            (&["--from", "HyperX"][..], "missing --to"),
            (&["--to"][..], "needs a value"),
            (&["--to", "--verbose"][..], "needs a value"),
            (&["--to", " "][..], "needs a value"),
            (&["--to", "MAG", "--to", "S22"][..], "given twice"),
            (&["--to", "MAG", "-v", "--verbose"][..], "given twice"),
            (&["--to", "MAG", "--loud"][..], "unknown argument"),
            (&["MAG"][..], "unknown argument"),
            (&["--to", "mag", "--from", "MAG"][..], "same device"),
        ] {
            let err = MirrorOpts::parse(args).unwrap_err();
            assert!(err.contains(expect), "{args:?}: {err}");
        }
    }

    #[test]
    fn match_device_by_substring_ignoring_case() {
        let e = eps(PC);
        assert_eq!(match_device(&e, "mag").unwrap().id, "id1");
        assert_eq!(match_device(&e, "HyperX").unwrap().id, "id0");
    }

    #[test]
    fn match_device_prefers_an_exact_name() {
        let e = eps(&["Speakers", "Speakers (USB)"]);
        assert_eq!(match_device(&e, "speakers").unwrap().id, "id0");
    }

    #[test]
    fn match_device_reports_none_and_ambiguous_with_names() {
        let e = eps(PC);
        let none = match_device(&e, "Realtek").unwrap_err();
        assert!(matches!(&none, MatchError::None { candidates, .. } if candidates.len() == 4));
        assert!(none.to_string().contains("MAG 274QRFW"));
        let many = match_device(&e, "NVIDIA").unwrap_err();
        assert!(matches!(&many, MatchError::Ambiguous { matches, .. } if matches.len() == 2));
        assert!(match_device(&[], "MAG").is_err());
    }

    #[test]
    fn classify_separates_waitable_errors_from_bugs() {
        for code in [
            hr::AUDCLNT_E_DEVICE_INVALIDATED,
            hr::AUDCLNT_E_RESOURCES_INVALIDATED,
            hr::NOT_FOUND,
            hr::FILE_NOT_FOUND,
            hr::AUDCLNT_E_DEVICE_IN_USE,
            hr::AUDCLNT_E_SERVICE_NOT_RUNNING,
            hr::AUDCLNT_E_ENDPOINT_CREATE_FAILED,
            hr::RPC_E_DISCONNECTED,
            hr::RPC_S_SERVER_UNAVAILABLE,
        ] {
            assert!(classify(code).is_some(), "0x{:08X} should be recoverable", code as u32);
        }
        for code in [hr::AUDCLNT_E_UNSUPPORTED_FORMAT, hr::E_ACCESSDENIED, 0x8000_4005_u32 as i32] {
            assert!(classify(code).is_none(), "0x{:08X} should be fatal", code as u32);
        }
        assert!(classify(hr::AUDCLNT_E_DEVICE_IN_USE).unwrap().contains("exclusive"));
    }

    #[test]
    fn io_errors_read_well() {
        let mut e = IoError::new(hr::AUDCLNT_E_UNSUPPORTED_FORMAT, "IAudioClient::Initialize (render)", Side::Target);
        e.message = "The requested audio format is not supported.\r\n".into();
        assert_eq!(e.to_string(), "IAudioClient::Initialize (render) failed (0x88890008): The requested audio format is not supported.");
        assert!(Error::Io(e).to_string().contains("can't play the source's format"));
    }

    #[test]
    fn parse_reads_delay_wait_and_log() {
        let o = MirrorOpts::parse(&["--to", "MAG", "--delay-ms", "40", "--wait", "--log"]).unwrap();
        assert_eq!((o.delay_ms, o.wait, o.log), (40, true, true));
        assert_eq!(MirrorOpts::parse(&["--to", "MAG", "--delay-ms", "2000"]).unwrap().delay_ms, MAX_DELAY_MS);
        for bad in ["-5", "2001", "1.5", "lots"] {
            let err = MirrorOpts::parse(&["--to", "MAG", "--delay-ms", bad]).unwrap_err();
            assert!(err.contains("--delay-ms must be"), "{bad}: {err}");
        }
        assert!(MirrorOpts::parse(&["--to", "MAG", "--wait", "--wait"]).unwrap_err().contains("given twice"));
        assert!(MirrorOpts::parse(&["--to", "M\"AG"]).unwrap_err().contains("double quote"));
    }

    #[test]
    fn to_args_round_trips_through_parse() {
        for args in [
            &["--to", "MAG"][..],
            &["--to", "MAG 274QRFW", "--from", "Headphones (HyperX Cloud III Wireless)", "--delay-ms", "35", "--wait", "--log", "--verbose"][..],
        ] {
            let o = MirrorOpts::parse(args).unwrap();
            let again: Vec<String> = o.to_args();
            let again: Vec<&str> = again.iter().map(String::as_str).collect();
            assert_eq!(MirrorOpts::parse(&again).unwrap(), o);
        }
    }

    #[test]
    fn autostart_command_runs_hidden_waits_and_logs() {
        let o = MirrorOpts::parse(&["--to", "MAG 274", "--delay-ms", "20", "--verbose"]).unwrap();
        assert_eq!(
            autostart_command(r"C:\Windows\System32\conhost.exe", r"C:\Tools\pcctl.exe", &o),
            r#""C:\Windows\System32\conhost.exe" --headless "C:\Tools\pcctl.exe" audio mirror --to "MAG 274" --delay-ms "20" --wait --log"#
        );
    }

    #[test]
    fn autostart_args_match_the_command_and_the_exe_reads_back() {
        let o = MirrorOpts::parse(&["--to", "MAG 274", "--from", "Head"]).unwrap();
        let exe = r"C:\My Tools\pcctl.exe";
        let args = autostart_args(exe, &o);
        assert_eq!(args[..4], ["--headless", exe, "audio", "mirror"]);
        let again: Vec<&str> = args[4..].iter().map(String::as_str).collect();
        assert_eq!(MirrorOpts::parse(&again).unwrap(), MirrorOpts { wait: true, log: true, ..o.clone() });
        let command = autostart_command(r"C:\Windows\System32\conhost.exe", exe, &o);
        assert_eq!(autostart_exe(&command), Some(exe));
        assert_eq!(autostart_opts(&command), Some(MirrorOpts { wait: true, log: true, ..o }));
        assert_eq!(autostart_opts("something else"), None);
        assert_eq!(autostart_exe("something else"), None);
        assert_eq!(autostart_exe(r#""C:\conhost.exe" --headless"#), None);
    }
}
