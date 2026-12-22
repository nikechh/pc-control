//! HyperX Cloud III Wireless (`03f0:05b7`) status and settings, without NGENUITY.
//!
//! ```text
//! request  66 <command> <parameter> 00 ...   (62-byte output report)
//! reply    66 <command> <value> ...          (same command; battery level in byte 4)
//! ```
//! The dongle also sends reports nobody asked for (mute button, battery, replies to
//! NGENUITY's own queries), so a reply is matched by its command byte.
//! A changed setting is echoed back once it has landed; an unsupported or unchanged
//! value gets no answer. HyperHeadset's sidetone on/off switch (0x01/0x84) does nothing
//! on this model: the volume is the switch, with 0 = off.
//!
//! The command table is ported from HyperHeadset, `src/devices/cloud_iii_wireless.rs`
//! (https://github.com/LennardKittner/HyperHeadset), under the MIT License:
//!
//! Copyright (c) 2023 Lennard Kittner
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use std::fmt;
use std::time::{Duration, Instant};

use crate::report::Outcome;
use crate::transport::{HidId, Transport, TransportError};

pub const HID_ID: HidId =
    HidId { vendor: 0x03F0, product: 0x05B7, interface: 3, usage_page: 0xFF13, usage: None };

pub const REPORT_LEN: usize = 62;
const REPORT_ID: u8 = 0x66;

const GET_WIRELESS: u8 = 0x82;
const GET_AUTO_OFF: u8 = 0x85;
const GET_MUTE: u8 = 0x86;
const GET_SIDETONE_VOLUME: u8 = 0x88;
const GET_BATTERY: u8 = 0x89;
const GET_CHARGING: u8 = 0x8A;
const SET_AUTO_OFF: u8 = 0x02;
const SET_SIDETONE_VOLUME: u8 = 0x05;

const REPLY_TIMEOUT: Duration = Duration::from_millis(500);
/// The dongle can drop a request while another program (NGENUITY) is also asking.
const QUERY_ATTEMPTS: u32 = 3;
/// Windows now and then fails one report with "device is not functioning" (error 31,
/// about 1 in 100 while polling, measured 2026-12-22); the next one works.
const IO_ATTEMPTS: u32 = 3;
const IO_PAUSE: Duration = Duration::from_millis(50);
/// A changed setting is echoed after 0.5-1 s (measured 2026-12-22).
const ECHO_TIMEOUT: Duration = Duration::from_secs(2);
/// Queued reports discarded before a request; bounded in case the device never stops.
const MAX_STALE: usize = 64;

/// Highest sidetone level the headset accepts (measured: 6 is ignored).
pub const MAX_SIDETONE: u8 = 5;
/// Auto-off values the headset accepts; 0 = never.
pub const AUTO_OFF_MINUTES: [u8; 4] = [0, 10, 20, 30];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("the HyperX Cloud III Wireless dongle isn't plugged in")]
    NotFound,
    #[error("the headset is off or out of range")]
    Off,
    #[error("the headset dongle didn't answer request 0x{0:02X}; try again, or replug the dongle")]
    NoReply(u8),
    #[error("can't talk to the headset dongle: {0}")]
    Io(#[from] TransportError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charging {
    No,
    Yes,
    Full,
    /// Any other code; HyperHeadset calls these charging errors.
    Error(u8),
}

impl fmt::Display for Charging {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::No => write!(f, "not charging"),
            Self::Yes => write!(f, "charging"),
            Self::Full => write!(f, "fully charged"),
            Self::Error(code) => write!(f, "charging error (code {code})"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// `None` when the headset hasn't reported a level yet.
    pub battery: Option<u8>,
    pub charging: Charging,
    pub muted: bool,
    /// 0 = off.
    pub sidetone: u8,
    pub auto_off_minutes: u8,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let battery = self.battery.map_or("unknown".to_string(), |b| format!("{b}%"));
        writeln!(f, "battery:   {battery}, {}", self.charging)?;
        writeln!(f, "mic:       {}", if self.muted { "muted" } else { "live" })?;
        match self.sidetone {
            0 => writeln!(f, "sidetone:  off")?,
            level => writeln!(f, "sidetone:  {level}/{MAX_SIDETONE}")?,
        }
        match self.auto_off_minutes {
            0 => writeln!(f, "auto-off:  never"),
            minutes => writeln!(f, "auto-off:  {minutes} min"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// 0 = off, up to [`MAX_SIDETONE`].
    Sidetone(u8),
    /// Minutes, one of [`AUTO_OFF_MINUTES`]; 0 = never.
    AutoOff(u8),
}

impl Setting {
    /// Only values this headset accepts: it silently ignores all others.
    pub fn parse(name: &str, value: &str) -> Result<Self, String> {
        match name {
            "sidetone" => match value {
                "off" => Some(0),
                _ => value.parse().ok().filter(|v| *v <= MAX_SIDETONE),
            }
            .map(Self::Sidetone)
            .ok_or_else(|| format!("sidetone is off or a level from 1 to {MAX_SIDETONE}, not \"{value}\"")),
            "auto-off" => match value {
                "never" => Some(0),
                _ => value.parse().ok().filter(|v| AUTO_OFF_MINUTES.contains(v)),
            }
            .map(Self::AutoOff)
            .ok_or_else(|| format!("auto-off is never, 10, 20 or 30 (minutes), not \"{value}\"")),
            _ => Err(format!("unknown headset setting \"{name}\"; use sidetone or auto-off")),
        }
    }

    /// (set command, get command, parameter)
    fn wire(self) -> (u8, u8, u8) {
        match self {
            Self::Sidetone(level) => (SET_SIDETONE_VOLUME, GET_SIDETONE_VOLUME, level),
            Self::AutoOff(minutes) => (SET_AUTO_OFF, GET_AUTO_OFF, minutes),
        }
    }
}

impl fmt::Display for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sidetone(0) => write!(f, "sidetone off"),
            Self::Sidetone(level) => write!(f, "sidetone {level}/{MAX_SIDETONE}"),
            Self::AutoOff(0) => write!(f, "auto-off never"),
            Self::AutoOff(minutes) => write!(f, "auto-off {minutes} min"),
        }
    }
}

pub struct Headset<T> {
    transport: T,
}

#[cfg(windows)]
impl Headset<crate::transport::Hid> {
    pub fn open() -> Result<Self, Error> {
        crate::transport::Hid::open(HID_ID)?.map(Self::new).ok_or(Error::NotFound)
    }
}

impl<T: Transport> Headset<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn status(&mut self) -> Result<Status, Error> {
        self.require_on()?;
        let battery = self.query(GET_BATTERY)?;
        Ok(Status {
            // Bytes 2 and 3 are both zero until the headset has reported a level.
            battery: (battery[2] != 0 || battery[3] != 0).then_some(battery[4]),
            charging: match self.query(GET_CHARGING)?[2] {
                0 => Charging::No,
                1 => Charging::Yes,
                2 => Charging::Full,
                code => Charging::Error(code),
            },
            muted: self.query(GET_MUTE)?[2] == 1,
            sidetone: self.query(GET_SIDETONE_VOLUME)?[2],
            auto_off_minutes: self.query(GET_AUTO_OFF)?[2],
        })
    }

    /// Writes one setting and reads it back; only a matching read-back is `Ok`.
    pub fn apply(&mut self, setting: Setting) -> Outcome {
        match self.write_and_read_back(setting) {
            Ok(None) => Outcome::Ok(setting.to_string()),
            Ok(Some(actual)) => {
                Outcome::Unverified(format!("{setting} was sent, but the headset still reports {actual}"))
            }
            Err(e @ Error::Off) => Outcome::Skipped(e.to_string()),
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }

    /// `None` when the value was confirmed, otherwise the value the headset reports.
    ///
    /// ```text
    /// set 02 1E ──► (0.5-1 s, reads still give the OLD value) ──► echo 02 1E ──► get
    /// ```
    /// Reading before the echo would confirm an old value that happens to match.
    /// An unchanged value gets no echo, so it isn't written at all.
    fn write_and_read_back(&mut self, setting: Setting) -> Result<Option<u8>, Error> {
        self.require_on()?;
        let (set, get, value) = setting.wire();
        if self.query(get)?[2] == value {
            return Ok(None);
        }
        self.drain()?;
        self.send(set, value)?;
        // Without an echo the read-back still decides, after the full wait.
        self.receive(ECHO_TIMEOUT, |r| r[1] == set && r[2] == value)?;
        let actual = self.query(get)?[2];
        Ok((actual != value).then_some(actual))
    }

    /// Values the dongle gives while the headset is off can't be trusted, so check first.
    fn require_on(&mut self) -> Result<(), Error> {
        match self.query(GET_WIRELESS)?[2] {
            1 => Ok(()),
            _ => Err(Error::Off),
        }
    }

    fn send(&mut self, command: u8, value: u8) -> Result<(), Error> {
        let mut report = [0u8; REPORT_LEN];
        report[..3].copy_from_slice(&[REPORT_ID, command, value]);
        let mut attempt = 1;
        loop {
            match self.transport.write(&report) {
                Ok(()) => return Ok(()),
                Err(e) if attempt == IO_ATTEMPTS => return Err(e.into()),
                Err(_) => std::thread::sleep(IO_PAUSE),
            }
            attempt += 1;
        }
    }

    /// Drop queued reports: an old reply (e.g. to NGENUITY) must not pass for a new one.
    fn drain(&mut self) -> Result<(), Error> {
        let mut buf = [0u8; REPORT_LEN];
        for _ in 0..MAX_STALE {
            if matches!(self.transport.read_timeout(&mut buf, Duration::ZERO), Ok(0) | Err(_)) {
                break;
            }
        }
        Ok(())
    }

    fn query(&mut self, command: u8) -> Result<[u8; REPORT_LEN], Error> {
        for _ in 0..QUERY_ATTEMPTS {
            self.drain()?;
            self.send(command, 0)?;
            if let Some(reply) = self.receive(REPLY_TIMEOUT, |r| r[1] == command)? {
                return Ok(reply);
            }
        }
        Err(Error::NoReply(command))
    }

    /// The first report that `wanted` accepts, or `None` after `timeout`.
    fn receive(
        &mut self,
        timeout: Duration,
        wanted: impl Fn(&[u8; REPORT_LEN]) -> bool,
    ) -> Result<Option<[u8; REPORT_LEN]>, Error> {
        let deadline = Instant::now() + timeout;
        let mut last_error = None;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return last_error.map_or(Ok(None), |e: TransportError| Err(e.into()));
            }
            let mut buf = [0u8; REPORT_LEN];
            let n = match self.transport.read_timeout(&mut buf, left) {
                Ok(n) => n,
                Err(e) => {
                    last_error = Some(e);
                    std::thread::sleep(IO_PAUSE.min(left));
                    continue;
                }
            };
            last_error = None;
            // Byte 4 is the last one used; anything shorter isn't a reply.
            if n >= 5 && buf[0] == REPORT_ID && wanted(&buf) {
                return Ok(Some(buf));
            }
        }
    }
}
