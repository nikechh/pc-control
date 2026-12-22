//! Headset protocol tests against a scripted transport (PLAN.md, 10A).

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use pcctl::hyperx::{Charging, Error, Headset, Setting, REPORT_LEN};
use pcctl::report::Outcome;
use pcctl::transport::{Transport, TransportError};

/// A headset that stores what's set, with switches for each failure.
#[derive(Default)]
struct Fake {
    /// get command -> bytes 2.. of the reply
    values: HashMap<u8, Vec<u8>>,
    /// Reports waiting to be read.
    queue: VecDeque<Vec<u8>>,
    /// Sent before the next reply, like a mute-button event.
    noise: Vec<Vec<u8>>,
    /// Every (command, value) written.
    written: Vec<(u8, u8)>,
    silent: Option<u8>,
    /// Requests dropped before the dongle answers again.
    dropped: u32,
    ignore_sets: bool,
    /// (get command, new value): lands, with an echo, only after the queue runs dry
    /// during a wait, like the real 0.5-1 s delay.
    pending: Option<(u8, u8, u8)>,
    no_echo: bool,
    broken: bool,
    /// Transient I/O errors still to come.
    write_errors: u32,
    read_errors: u32,
    flood: bool,
}

impl Fake {
    fn on() -> Self {
        let values = [
            (0x82, vec![1]),
            (0x85, vec![20]),
            (0x86, vec![0]),
            (0x88, vec![0]),
            (0x89, vec![0x0E, 0x10, 54]),
            (0x8A, vec![0]),
        ];
        Self { values: values.into(), ..Self::default() }
    }

    fn with(mut self, command: u8, value: &[u8]) -> Self {
        self.values.insert(command, value.to_vec());
        self
    }
}

fn packet(command: u8, value: &[u8]) -> Vec<u8> {
    let mut p = vec![0u8; REPORT_LEN];
    p[0] = 0x66;
    p[1] = command;
    p[2..2 + value.len()].copy_from_slice(value);
    p
}

impl Transport for &mut Fake {
    fn write(&mut self, report: &[u8]) -> Result<(), TransportError> {
        if self.broken {
            return Err(TransportError("device unplugged".into()));
        }
        if self.write_errors > 0 {
            self.write_errors -= 1;
            return Err(TransportError("os error 31".into()));
        }
        assert_eq!((report.len(), report[0]), (REPORT_LEN, 0x66));
        assert!(report[3..].iter().all(|&b| b == 0));
        let (command, value) = (report[1], report[2]);
        self.written.push((command, value));
        let get = match command {
            0x02 => Some(0x85),
            0x05 => Some(0x88),
            _ => None,
        };
        if let Some(get) = get {
            // The real headset stays silent for unchanged values.
            if !self.ignore_sets && self.values[&get] != [value] {
                self.pending = Some((command, get, value));
            }
            return Ok(());
        }
        if self.dropped > 0 {
            self.dropped -= 1;
            return Ok(());
        }
        if self.silent == Some(command) {
            return Ok(());
        }
        let noise = std::mem::take(&mut self.noise);
        self.queue.extend(noise);
        let reply = packet(command, &self.values[&command]);
        self.queue.push_back(reply);
        Ok(())
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        if self.read_errors > 0 && !timeout.is_zero() {
            self.read_errors -= 1;
            return Err(TransportError("os error 31".into()));
        }
        if self.flood {
            buf[..REPORT_LEN].copy_from_slice(&packet(0x0A, &[1]));
            return Ok(REPORT_LEN);
        }
        match self.queue.pop_front() {
            Some(p) => {
                buf[..p.len()].copy_from_slice(&p);
                Ok(p.len())
            }
            None if timeout.is_zero() => Ok(0),
            None => {
                if let Some((set, get, value)) = self.pending.take() {
                    self.values.insert(get, vec![value]);
                    if !self.no_echo {
                        self.queue.push_back(packet(set, &[value]));
                        return self.read_timeout(buf, timeout);
                    }
                }
                std::thread::sleep(timeout);
                Ok(0)
            }
        }
    }
}

#[test]
fn status_decodes_every_field() {
    let mut fake = Fake::on().with(0x88, &[3]).with(0x86, &[1]).with(0x8A, &[1]);
    let s = Headset::new(&mut fake).status().unwrap();
    assert_eq!((s.battery, s.charging, s.muted), (Some(54), Charging::Yes, true));
    assert_eq!((s.sidetone, s.auto_off_minutes), (3, 20));
    let text = s.to_string();
    assert!(text.contains("54%, charging") && text.contains("muted") && text.contains("3/5"), "{text}");
    assert!(fake.written.iter().all(|(c, _)| *c >= 0x80), "status sent a set command: {:?}", fake.written);
}

#[test]
fn unreported_battery_is_unknown_not_zero() {
    let mut fake = Fake::on().with(0x89, &[0, 0, 0]);
    let s = Headset::new(&mut fake).status().unwrap();
    assert_eq!(s.battery, None);
    assert!(s.to_string().contains("unknown"));
}

#[test]
fn unexpected_charging_code_is_kept() {
    let mut fake = Fake::on().with(0x8A, &[9]);
    assert_eq!(Headset::new(&mut fake).status().unwrap().charging, Charging::Error(9));
}

#[test]
fn headset_off_is_reported_and_nothing_is_set() {
    let mut fake = Fake::on().with(0x82, &[0]);
    assert_eq!(Headset::new(&mut fake).status(), Err(Error::Off));
    let outcome = Headset::new(&mut fake).apply(Setting::Sidetone(1));
    assert!(matches!(outcome, Outcome::Skipped(_)), "{outcome:?}");
    assert!(fake.written.iter().all(|(c, _)| *c == 0x82));
}

#[test]
fn stale_replies_events_and_foreign_reports_are_skipped() {
    let mut fake = Fake::on();
    fake.queue.push_back(packet(0x82, &[0])); // old reply: "off"
    let mut foreign = packet(0x82, &[0]);
    foreign[0] = 0x05;
    fake.noise = vec![packet(0x0A, &[1]), foreign, vec![0x66, 0x82, 0]];
    assert_eq!(Headset::new(&mut fake).status().unwrap().battery, Some(54));
}

#[test]
fn a_dropped_request_is_retried() {
    let mut fake = Fake::on();
    fake.dropped = 2;
    assert!(Headset::new(&mut fake).status().is_ok());
}

#[test]
fn no_reply_times_out() {
    let mut fake = Fake::on();
    fake.silent = Some(0x89);
    assert_eq!(Headset::new(&mut fake).status(), Err(Error::NoReply(0x89)));
}

#[test]
fn endless_unrelated_reports_still_time_out() {
    let mut fake = Fake::on();
    fake.flood = true;
    assert_eq!(Headset::new(&mut fake).status(), Err(Error::NoReply(0x82)));
}

#[test]
fn settings_are_sent_and_confirmed() {
    for (setting, wire) in [
        (Setting::AutoOff(30), (0x02, 30)),
        (Setting::Sidetone(5), (0x05, 5)),
    ] {
        let mut fake = Fake::on();
        assert_eq!(Headset::new(&mut fake).apply(setting), Outcome::Ok(setting.to_string()));
        assert!(fake.written.contains(&wire), "{:?}", fake.written);
    }
}

#[test]
fn an_old_value_that_matches_does_not_confirm_a_change() {
    // 20 -> 30 -> 20: the second write must wait for its own echo.
    let mut fake = Fake::on();
    let mut headset = Headset::new(&mut fake);
    assert!(headset.apply(Setting::AutoOff(30)).is_ok());
    assert!(headset.apply(Setting::AutoOff(20)).is_ok());
    assert_eq!(headset.status().unwrap().auto_off_minutes, 20);
    assert!(fake.pending.is_none());
}

#[test]
fn an_unchanged_value_is_ok_without_a_write() {
    let mut fake = Fake::on();
    assert!(Headset::new(&mut fake).apply(Setting::AutoOff(20)).is_ok());
    assert!(fake.written.iter().all(|(c, _)| *c >= 0x80), "{:?}", fake.written);
}

#[test]
fn a_lost_echo_falls_back_to_the_read_back() {
    let mut fake = Fake::on();
    fake.no_echo = true;
    assert!(Headset::new(&mut fake).apply(Setting::AutoOff(30)).is_ok());
}

#[test]
fn an_ignored_change_is_unverified() {
    let mut fake = Fake::on();
    fake.ignore_sets = true;
    let outcome = Headset::new(&mut fake).apply(Setting::AutoOff(30));
    assert!(matches!(&outcome, Outcome::Unverified(d) if d.contains("reports 20")), "{outcome:?}");
}

#[test]
fn transient_io_errors_are_retried() {
    let mut fake = Fake::on();
    (fake.write_errors, fake.read_errors) = (2, 2);
    assert!(Headset::new(&mut fake).status().is_ok());
    (fake.write_errors, fake.read_errors) = (2, 2);
    assert!(Headset::new(&mut fake).apply(Setting::AutoOff(30)).is_ok());
}

#[test]
fn io_errors_are_failures() {
    let mut fake = Fake::on();
    fake.broken = true;
    let outcome = Headset::new(&mut fake).apply(Setting::Sidetone(1));
    assert!(matches!(&outcome, Outcome::Failed(d) if d.contains("unplugged")), "{outcome:?}");
}

#[test]
fn only_accepted_values_parse() {
    assert_eq!(Setting::parse("sidetone", "off"), Ok(Setting::Sidetone(0)));
    assert_eq!(Setting::parse("sidetone", "5"), Ok(Setting::Sidetone(5)));
    assert_eq!(Setting::parse("auto-off", "never"), Ok(Setting::AutoOff(0)));
    assert_eq!(Setting::parse("auto-off", "20"), Ok(Setting::AutoOff(20)));
    for (name, value) in [("sidetone", "on"), ("sidetone", "6"), ("auto-off", "7"), ("auto-off", "256"), ("auto-off", ""), ("mute", "on")] {
        assert!(Setting::parse(name, value).is_err(), "{name} {value}");
    }
}
