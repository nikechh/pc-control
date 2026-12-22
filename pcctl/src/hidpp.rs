//! Logitech PRO X Superlight 2 through its LIGHTSPEED receiver, over HID++ 2.0.
//!
//! ```text
//! request  11 <slot> <feature index> <function << 4 | our id> <16 parameter bytes>
//! reply    11 <slot> <feature index> <same byte>              <16 bytes>
//! error    11 <slot> FF <feature index> <same byte> <code>
//! event    11 <slot> <feature index> <number << 4 | 0> ...    (nobody asked)
//! receiver 10 <slot> 41 <protocol> <flags, 40 = gone> <product>  (mouse came or went)
//! ```
//! Feature indexes differ between firmwares, so they're looked up by feature ID.
//!
//! DPI and report rate can only be set in host mode, and the mouse forgets them when
//! it's switched off or sleeps long enough (measured 2026-12-22): then it's back in
//! onboard mode with its own profile. `mouse::watch` sets them again. Nothing in here
//! writes the mouse's onboard memory.

use std::fmt;
use std::time::{Duration, Instant};

use crate::report::Outcome;
use crate::transport::{HidId, Transport, TransportError};

/// The receiver's collection for long reports: requests, replies, the mouse's own events.
pub const HID_ID: HidId =
    HidId { vendor: 0x046D, product: 0xC54D, interface: 2, usage_page: 0xFF00, usage: Some(2) };
/// Its collection for short reports: here the receiver says that a mouse came or went.
pub const RECEIVER_ID: HidId = HidId { usage: Some(1), ..HID_ID };

pub const REPORT_LEN: usize = 20;
const REPORT_ID: u8 = 0x11;

const ROOT: u8 = 0;
const BATTERY: u16 = 0x1004;
const DPI: u16 = 0x2202;
const REPORT_RATE: u16 = 0x8061;
const ONBOARD_PROFILES: u16 = 0x8100;

/// The mouse keeps one report rate for the cable (0) and one for the receiver (1).
const WIRELESS: u8 = 1;

const ONBOARD: u8 = 1;
const HOST: u8 = 2;

const REPLY_TIMEOUT: Duration = Duration::from_millis(400);
/// A dozing mouse misses requests for a moment, even while it's in use.
const ATTEMPTS: u32 = 3;
const SLOTS: std::ops::RangeInclusive<u8> = 1..=6;

pub const MIN_DPI: u16 = 100;
pub const MAX_DPI: u16 = 10_000;
/// The sensor's own steps are 1 to 50 in this range, so multiples of 50 always fit.
pub const DPI_STEP: u16 = 50;
/// In the mouse's order: its code for a rate is the index.
pub const REPORT_RATES: [u16; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("the mouse's LIGHTSPEED receiver isn't plugged in")]
    NotFound,
    #[error("the mouse is asleep or off")]
    Asleep,
    #[error("the mouse has no feature 0x{0:04X}")]
    NoFeature(u16),
    #[error("the mouse refused a request (HID++ error {0})")]
    Refused(u8),
    #[error("can't talk to the mouse's receiver: {0}")]
    Io(#[from] TransportError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub dpi: u16,
    /// In Hz, one of `REPORT_RATES`.
    pub report_rate: u16,
}

impl Settings {
    pub fn check(self) -> Result<Self, String> {
        if !(MIN_DPI..=MAX_DPI).contains(&self.dpi) || self.dpi % DPI_STEP != 0 {
            return Err(format!("DPI goes from {MIN_DPI} to {MAX_DPI} in steps of {DPI_STEP}, not {}", self.dpi));
        }
        if !REPORT_RATES.contains(&self.report_rate) {
            return Err(format!("the report rate is one of {REPORT_RATES:?} Hz, not {}", self.report_rate));
        }
        Ok(self)
    }
}

impl fmt::Display for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} DPI, {} Hz", self.dpi, self.report_rate)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub battery: u8,
    pub charging: bool,
    /// Host mode: our settings count. Otherwise the mouse uses its own profile.
    pub host: bool,
    pub settings: Settings,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "battery:   {}%{}", self.battery, if self.charging { ", charging" } else { "" })?;
        writeln!(f, "settings:  {}", self.settings)?;
        writeln!(f, "set by:    {}", if self.host { "pc-control" } else { "the mouse's own profile" })
    }
}

/// A report nobody asked for that can mean the mouse woke up: the receiver saw it
/// connect, or the mouse itself has something to say. Replies carry the asking
/// program's id, which is never 0.
pub fn is_event(report: &[u8]) -> bool {
    match report {
        [0x10, slot, 0x41, _, flags, ..] => SLOTS.contains(slot) && flags & 0x40 == 0,
        [REPORT_ID, slot, feature, function, ..] => {
            SLOTS.contains(slot) && !matches!(feature, 0x8F | 0xFF) && function & 0x0F == 0
        }
        _ => false,
    }
}

pub struct Mouse<T> {
    transport: T,
    slot: u8,
    /// 1-15; differs between our programs, which all see each other's replies.
    id: u8,
}

#[cfg(windows)]
impl Mouse<crate::transport::Hid> {
    pub fn open() -> Result<Self, Error> {
        Self::find(crate::transport::Hid::open(HID_ID)?.ok_or(Error::NotFound)?)
    }
}

impl<T: Transport> Mouse<T> {
    /// Looks for the mouse behind the receiver. Slot 1 is asked first and again last,
    /// because a dozing mouse can miss the first request.
    pub fn find(transport: T) -> Result<Self, Error> {
        let id = (std::process::id() / 4 % 15) as u8 + 1;
        let mut mouse = Self { transport, slot: 0, id };
        for slot in SLOTS.chain([1]) {
            mouse.slot = slot;
            match mouse.ask(ROOT, 1, &[0, 0, 0x5A]) {
                Ok(Some(answer)) if answer[2] == 0x5A => return Ok(mouse),
                Err(e @ Error::Io(_)) => return Err(e),
                _ => {}
            }
        }
        Err(Error::Asleep)
    }

    pub fn status(&mut self) -> Result<Status, Error> {
        let battery = self.call(BATTERY, 1, &[])?;
        Ok(Status {
            battery: battery[0],
            charging: matches!(battery[2], 1..=3),
            host: self.call(ONBOARD_PROFILES, 2, &[])?[0] == HOST,
            settings: self.settings()?,
        })
    }

    fn settings(&mut self) -> Result<Settings, Error> {
        let dpi = self.call(DPI, 5, &[0])?;
        let rate = self.call(REPORT_RATE, 2, &[WIRELESS])?[0];
        Ok(Settings {
            dpi: u16::from_be_bytes([dpi[1], dpi[2]]),
            report_rate: REPORT_RATES.get(usize::from(rate)).copied().unwrap_or(0),
        })
    }

    /// Writes only what differs, and reads it back; only a match is `Ok`.
    pub fn apply(&mut self, wanted: Settings) -> Outcome {
        self.try_apply(wanted).unwrap_or_else(outcome)
    }

    fn try_apply(&mut self, wanted: Settings) -> Result<Outcome, Error> {
        if self.call(ONBOARD_PROFILES, 2, &[])?[0] != HOST {
            self.call(ONBOARD_PROFILES, 1, &[HOST])?;
        }
        let now = self.settings()?;
        if now.dpi != wanted.dpi {
            // The lift-off distance is part of the same request; keep it.
            let lift_off = self.call(DPI, 5, &[0])?[9];
            let [a, b] = wanted.dpi.to_be_bytes();
            self.call(DPI, 6, &[0, a, b, a, b, lift_off])?;
        }
        if let Some(code) = REPORT_RATES.iter().position(|r| *r == wanted.report_rate && now.report_rate != *r) {
            self.call(REPORT_RATE, 3, &[code as u8])?;
        }
        let after = self.status()?;
        Ok(if after.host && after.settings == wanted {
            Outcome::Ok(wanted.to_string())
        } else {
            Outcome::Unverified(format!("{wanted} was sent, but the mouse reports {}", after.settings))
        })
    }

    /// Gives the mouse back to its own profile.
    pub fn release(&mut self) -> Outcome {
        let result = self.call(ONBOARD_PROFILES, 1, &[ONBOARD]).and_then(|_| self.call(ONBOARD_PROFILES, 2, &[]));
        match result {
            Ok(mode) if mode[0] == ONBOARD => Outcome::Ok("using the mouse's own profile".into()),
            Ok(_) => Outcome::Unverified("the mouse didn't go back to its own profile".into()),
            Err(e) => outcome(e),
        }
    }

    fn call(&mut self, feature: u16, function: u8, parameters: &[u8]) -> Result<[u8; 16], Error> {
        let index = match self.repeat(ROOT, 0, &feature.to_be_bytes())?[0] {
            0 => return Err(Error::NoFeature(feature)),
            index => index,
        };
        self.repeat(index, function, parameters)
    }

    fn repeat(&mut self, index: u8, function: u8, parameters: &[u8]) -> Result<[u8; 16], Error> {
        for _ in 0..ATTEMPTS {
            if let Some(answer) = self.ask(index, function, parameters)? {
                return Ok(answer);
            }
        }
        Err(Error::Asleep)
    }

    /// One request; `None` without an answer in time.
    fn ask(&mut self, index: u8, function: u8, parameters: &[u8]) -> Result<Option<[u8; 16]>, Error> {
        let mut request = [0u8; REPORT_LEN];
        request[..4].copy_from_slice(&[REPORT_ID, self.slot, index, function << 4 | self.id]);
        request[4..4 + parameters.len()].copy_from_slice(parameters);
        self.transport.write(&request)?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Its answer may still come; under a new id it can't pass for a later one.
                self.id = self.id % 15 + 1;
                return Ok(None);
            }
            let mut r = [0u8; REPORT_LEN];
            let n = self.transport.read_timeout(&mut r, left)?;
            if n < REPORT_LEN || r[..2] != request[..2] {
                continue;
            }
            if r[2..4] == request[2..4] {
                return Ok(Some(r[4..].try_into().expect("16 bytes")));
            }
            if r[2] == 0xFF && r[3..5] == request[2..4] {
                return Err(Error::Refused(r[5]));
            }
        }
    }
}

pub(crate) fn outcome(e: Error) -> Outcome {
    match e {
        Error::Asleep => Outcome::Skipped(e.to_string()),
        e => Outcome::Failed(e.to_string()),
    }
}
