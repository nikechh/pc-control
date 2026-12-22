//! Mouse protocol tests against a scripted receiver (PLAN.md, 10A).

use std::collections::VecDeque;
use std::time::Duration;

use pcctl::hidpp::{is_event, Error, Mouse, Settings, REPORT_LEN};
use pcctl::report::Outcome;
use pcctl::transport::{Transport, TransportError};

/// Behaves like the real mouse where it matters: settings need host mode.
struct Fake {
    slot: u8,
    asleep: bool,
    unplugged: bool,
    /// Requests that get no answer before the mouse reacts.
    missed: u32,
    /// The answer to the second request arrives only after the fifth.
    late: bool,
    held: Option<[u8; REPORT_LEN]>,
    writes: u32,
    host: bool,
    dpi: u16,
    rate: u8,
    ignore_sets: bool,
    without: Option<u16>,
    sets: u32,
    queue: VecDeque<[u8; REPORT_LEN]>,
}

const FEATURES: [(u16, u8); 4] = [(0x1004, 6), (0x2202, 9), (0x8061, 12), (0x8100, 13)];

fn mouse() -> Fake {
    Fake {
        slot: 1, asleep: false, unplugged: false, missed: 0, late: false, held: None, writes: 0, host: false, dpi: 800, rate: 3, ignore_sets: false,
        without: None, sets: 0, queue: VecDeque::new(),
    }
}

impl Transport for &mut Fake {
    fn write(&mut self, r: &[u8]) -> Result<(), TransportError> {
        if self.unplugged {
            return Err(TransportError("device unplugged".into()));
        }
        assert_eq!((r.len(), r[0]), (REPORT_LEN, 0x11));
        assert_ne!(r[3] & 0x0F, 0, "id 0 is for events");
        if self.asleep || r[1] != self.slot {
            return Ok(());
        }
        if self.missed > 0 {
            self.missed -= 1;
            return Ok(());
        }
        let feature = FEATURES.iter().find(|f| f.1 == r[2]).map_or(0, |f| f.0);
        let p = &r[4..];
        let mut answer = vec![];
        let mut set = |allowed: bool| {
            self.sets += 1;
            allowed && !self.ignore_sets
        };
        let mut refused = false;
        match (feature, r[3] >> 4) {
            (0, 0) => {
                let id = u16::from_be_bytes([p[0], p[1]]);
                let index = FEATURES.iter().find(|f| f.0 == id && self.without != Some(id)).map_or(0, |f| f.1);
                answer = vec![index];
            }
            (0, 1) => answer = vec![4, 2, p[2]],
            (0x1004, 1) => answer = vec![44, 4, 0],
            (0x2202, 5) => {
                let [a, b] = self.dpi.to_be_bytes();
                answer = vec![0, a, b, 3, 0x20, a, b, 3, 0x20, 2];
            }
            (0x2202, 6) => {
                assert_eq!(p[5], 2, "the lift-off distance must stay");
                refused = !self.host;
                if set(self.host) {
                    self.dpi = u16::from_be_bytes([p[1], p[2]]);
                }
            }
            (0x8061, 2) => answer = vec![if p[0] == 1 { self.rate } else { 3 }],
            (0x8061, 3) => {
                refused = !self.host;
                if set(self.host) {
                    self.rate = p[0];
                }
            }
            (0x8100, 2) => answer = vec![if self.host { 2 } else { 1 }],
            (0x8100, 1) => {
                if set(true) {
                    self.host = p[0] == 2;
                }
            }
            other => panic!("unexpected request {other:02X?}"),
        }
        let mut reply = [0u8; REPORT_LEN];
        if refused {
            reply[..6].copy_from_slice(&[0x11, r[1], 0xFF, r[2], r[3], 5]);
        } else {
            reply[..4].copy_from_slice(&r[..4]);
            reply[4..4 + answer.len()].copy_from_slice(&answer);
        }
        self.writes += 1;
        if self.late && self.writes == 2 {
            self.held = Some(reply);
            return Ok(());
        }
        if self.writes == 5 {
            self.queue.extend(self.held.take());
        }
        // Another program's reply and an event come first; neither is ours.
        let mut other = reply;
        other[3] = (r[3] & 0xF0) | if r[3] & 0x0F == 1 { 2 } else { 1 };
        other[4] = 0xEE;
        self.queue.extend([other, [0x11; REPORT_LEN], reply]);
        Ok(())
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        match self.queue.pop_front() {
            Some(r) => buf.copy_from_slice(&r),
            None => {
                std::thread::sleep(timeout);
                return Ok(0);
            }
        }
        Ok(REPORT_LEN)
    }
}

const WANTED: Settings = Settings { dpi: 1600, report_rate: 2000 };

#[test]
fn status_reads_battery_mode_and_settings() {
    let mut fake = mouse();
    let status = Mouse::find(&mut fake).unwrap().status().unwrap();
    assert_eq!((status.battery, status.charging, status.host), (44, false, false));
    assert_eq!(status.settings, Settings { dpi: 800, report_rate: 1000 });
    assert_eq!(fake.sets, 0, "reading must not change anything");
}

#[test]
fn settings_are_applied_in_host_mode_and_only_once() {
    let mut fake = mouse();
    let outcome = Mouse::find(&mut fake).unwrap().apply(WANTED);
    assert_eq!(outcome, Outcome::Ok("1600 DPI, 2000 Hz".into()));
    assert_eq!((fake.host, fake.dpi, fake.rate, fake.sets), (true, 1600, 4, 3));
    // The tray calls this after every message from the mouse.
    assert!(Mouse::find(&mut fake).unwrap().apply(WANTED).is_ok());
    assert_eq!(fake.sets, 3, "nothing differed, so nothing should be written");
}

#[test]
fn releasing_goes_back_to_the_onboard_profile() {
    let mut fake = Fake { host: true, ..mouse() };
    assert!(Mouse::find(&mut fake).unwrap().release().is_ok());
    assert!(!fake.host);
}

#[test]
fn a_mouse_in_another_slot_is_found() {
    let mut fake = Fake { slot: 3, ..mouse() };
    assert_eq!(Mouse::find(&mut fake).unwrap().status().unwrap().battery, 44);
}

#[test]
fn a_dozing_mouse_gets_another_chance() {
    let mut fake = Fake { missed: 1, ..mouse() };
    let mut found = Mouse::find(&mut fake).unwrap();
    assert!(found.apply(WANTED).is_ok());
}

#[test]
fn a_late_answer_is_not_taken_for_the_next_one() {
    let mut fake = Fake { late: true, ..mouse() };
    let status = Mouse::find(&mut fake).unwrap().status().unwrap();
    assert_eq!((status.battery, status.settings.dpi), (44, 800));
}

#[test]
fn asleep_is_skipped_and_unplugged_fails() {
    let mut fake = Fake { asleep: true, ..mouse() };
    assert_eq!(Mouse::find(&mut fake).err(), Some(Error::Asleep));
    let mut fake = Fake { unplugged: true, ..mouse() };
    assert!(matches!(Mouse::find(&mut fake).err(), Some(Error::Io(_))));
}

#[test]
fn a_dropped_write_is_unverified_and_a_missing_feature_is_named() {
    let mut fake = Fake { ignore_sets: true, host: true, ..mouse() };
    assert!(matches!(Mouse::find(&mut fake).unwrap().apply(WANTED), Outcome::Unverified(_)));
    let mut fake = Fake { without: Some(0x8061), ..mouse() };
    let outcome = Mouse::find(&mut fake).unwrap().apply(WANTED);
    assert!(matches!(&outcome, Outcome::Failed(e) if e.contains("0x8061")), "{outcome:?}");
}

#[test]
fn only_unasked_reports_are_events() {
    assert!(is_event(&[0x11, 1, 4, 0x00, 1, 1]));
    assert!(!is_event(&[0x11, 1, 4, 0x0B, 1, 1]), "a reply");
    assert!(!is_event(&[0x11, 1, 0xFF, 0x00, 1, 1]), "an error");
    assert!(!is_event(&[0x10, 1, 4, 0x00]), "a short report");
    assert!(is_event(&[0x10, 1, 0x41, 0x11, 0x22, 0xA9, 0x40]), "connected");
    // Captured from the real receiver when the mouse fell asleep.
    assert!(!is_event(&[0x10, 1, 0x41, 0x11, 0x62, 0xA9, 0x40]), "gone");
    assert!(!is_event(&[0x10, 2, 0x8F, 0x00, 0x14, 0x08, 0x00]), "an empty slot");
    assert!(!is_event(&[]));
}

#[test]
fn only_values_the_mouse_takes_are_accepted() {
    for (dpi, report_rate, ok) in [(800, 1000, true), (10_000, 8000, true), (825, 1000, false), (50, 1000, false), (800, 999, false)] {
        assert_eq!(Settings { dpi, report_rate }.check().is_ok(), ok, "{dpi} {report_rate}");
    }
}
