//! The 8A question (PLAN.md): does a DPI set in host mode survive a power cycle or sleep?
//!
//!     cargo run -p pcctl --example mouse_spike -- read      changes nothing
//!     cargo run -p pcctl --example mouse_spike -- set       host mode, DPI + 50
//!     cargo run -p pcctl --example mouse_spike -- watch <as for restore> [quiet minutes]: sets it, reads it after two absences, restores
//!     cargo run -p pcctl --example mouse_spike -- restore <1 onboard | 2 host> <dpi x> <dpi y> <lod>
//!
//! Only RAM settings; nothing is written to the mouse's onboard memory. Close G HUB first.

use std::time::{Duration, Instant};

type Res<T> = Result<T, String>;
const LONG: u8 = 0x11;
/// Seconds to wait for the person.
const LIMIT: u64 = 100 * 60;
/// Marks our requests, so answers to other programs aren't mistaken for ours.
const SW_ID: u8 = 0x0B;

struct Mouse {
    dev: hidapi::HidDevice,
    slot: u8,
}

impl Mouse {
    fn open() -> Res<Self> {
        let api = hidapi::HidApi::new().map_err(|e| e.to_string())?;
        // The receiver's HID++ collection for long reports, and nothing else (S7).
        let info = api
            .device_list()
            .find(|d| (d.vendor_id(), d.product_id(), d.usage_page(), d.usage()) == (0x046D, 0xC54D, 0xFF00, 2))
            .ok_or("receiver 046d:c54d not found")?;
        let mut mouse = Self { dev: info.open_device(&api).map_err(|e| e.to_string())?, slot: 0 };
        for slot in 1..=6 {
            mouse.slot = slot;
            if mouse.ping() {
                return Ok(mouse);
            }
        }
        Err("no mouse answers on the receiver (asleep or off?)".into())
    }

    fn ping(&self) -> bool {
        self.call(0, 1, &[0, 0, 0x5A]).is_ok_and(|a| a[2] == 0x5A)
    }

    fn call(&self, feature: u8, function: u8, params: &[u8]) -> Res<[u8; 16]> {
        let mut out = [0u8; 20];
        out[..4].copy_from_slice(&[LONG, self.slot, feature, function << 4 | SW_ID]);
        out[4..4 + params.len()].copy_from_slice(params);
        self.dev.write(&out).map_err(|e| e.to_string())?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(600) {
            let mut r = [0u8; 20];
            let n = self.dev.read_timeout(&mut r, 100).map_err(|e| e.to_string())?;
            if n < 7 || r[1] != self.slot {
                continue;
            }
            if r[2..4] == out[2..4] {
                return Ok(r[4..20].try_into().expect("16 bytes"));
            }
            if (r[2] == 0xFF || r[2] == 0x8F) && r[3..5] == out[2..4] {
                return Err(format!("HID++ error {}", r[5]));
            }
        }
        Err("no answer".into())
    }

    fn feature(&self, id: u16) -> Res<u8> {
        match self.call(0, 0, &id.to_be_bytes())?[0] {
            0 => Err(format!("the mouse has no feature {id:#06x}")),
            index => Ok(index),
        }
    }

    /// Mode (1 onboard, 2 host), DPI x, DPI y, lift-off distance.
    fn state(&self) -> Res<(u8, u16, u16, u8)> {
        let mode = self.call(self.feature(0x8100)?, 2, &[])?[0];
        let d = self.call(self.feature(0x2202)?, 5, &[0])?;
        let be = |i: usize| u16::from_be_bytes([d[i], d[i + 1]]);
        println!("mode {mode} ({}), raw DPI answer {d:02X?}", if mode == 1 { "onboard" } else { "host" });
        println!("DPI {} x {}, lift-off {}", be(1), be(5), d[9]);
        Ok((mode, be(1), be(5), d[9]))
    }

    fn set_mode(&self, mode: u8) -> Res<()> {
        self.call(self.feature(0x8100)?, 1, &[mode]).map(|_| ())
    }

    fn set_dpi(&self, x: u16, y: u16, lod: u8) -> Res<()> {
        let ([a, b], [c, d]) = (x.to_be_bytes(), y.to_be_bytes());
        self.call(self.feature(0x2202)?, 6, &[0, a, b, c, d, lod]).map(|_| ())
    }
}

type State = (u8, u16, u16, u8);

/// Tries `f` until it works or `limit` is over: a waking mouse misses requests.
fn retry<T>(limit: Duration, f: impl Fn() -> Res<T>) -> Res<T> {
    let start = Instant::now();
    loop {
        match f() {
            Err(e) if start.elapsed() > limit => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
            ok => return ok,
        }
    }
}

fn set(mouse: &Mouse, (mode, x, y, lod): State) -> Res<()> {
    // DPI can only be set in host mode.
    mouse.set_mode(2)?;
    mouse.set_dpi(x, y, lod)?;
    mouse.set_mode(mode)?;
    let now = mouse.state()?;
    if now == (mode, x, y, lod) { Ok(()) } else { Err(format!("the mouse reports {now:?}")) }
}

/// Checks every 3 s and reports each absence (sleep or the power switch; only the
/// person can tell which). Always puts `original` back, whatever happened before.
fn watch(mouse: &Mouse, original: State, quiet: Duration) -> Res<()> {
    let result = observe(mouse, original, quiet);
    println!("restoring {original:?}");
    retry(Duration::from_secs(20 * 60), || set(mouse, original))?;
    println!("restored");
    result
}

fn observe(mouse: &Mouse, original: State, quiet: Duration) -> Res<()> {
    let start = Instant::now();
    let wait = Duration::from_secs(20);
    let wanted = (2, original.1 + 50, original.2 + 50, original.3);
    let found = retry(wait, || mouse.state())?;
    println!("found {found:?}; the test value is {wanted:?}");
    retry(wait, || set(mouse, wanted))?;
    // Checking might keep the mouse awake, so leave it alone first when testing sleep.
    std::thread::sleep(quiet);
    let mut absences = 0;
    while absences < if quiet.is_zero() { 2 } else { 1 } && start.elapsed() < Duration::from_secs(LIMIT) {
        std::thread::sleep(Duration::from_secs(3));
        // One lost answer isn't an absence; four in a row (over 2 s) are.
        if (0..4).any(|_| mouse.ping()) {
            continue;
        }
        let gone = Instant::now();
        println!("+{:.0?} mouse stopped answering", start.elapsed());
        while !mouse.ping() {
            if start.elapsed() > Duration::from_secs(LIMIT) {
                return Err("time is up while the mouse is away".into());
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        absences += 1;
        println!("+{:.0?} mouse is back after {:.0?}", start.elapsed(), gone.elapsed());
        let kept = retry(wait, || mouse.state())? == wanted;
        println!("RESULT {absences}: settings {}", if kept { "KEPT" } else { "LOST" });
        if !kept {
            retry(wait, || set(mouse, wanted))?;
        }
    }
    Ok(())
}

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize| args.get(i).and_then(|a| a.parse::<u16>().ok()).ok_or("see the top of this file for the arguments");
    // A sleeping mouse doesn't answer; wait for it when watching or restoring.
    let patience = if args.first().is_some_and(|a| a == "watch" || a == "restore") { LIMIT } else { 0 };
    let mouse = retry(Duration::from_secs(patience), Mouse::open)?;
    println!("mouse in slot {}", mouse.slot);
    match args.first().map(String::as_str) {
        Some("read") => {}
        Some("set") => {
            let (mode, x, y, lod) = mouse.state()?;
            println!("to undo: restore {mode} {x} {y} {lod}");
            mouse.set_mode(2)?;
            mouse.set_dpi(x + 50, if y == 0 { 0 } else { y + 50 }, lod)?;
        }
        Some("watch") => return watch(&mouse, (number(1)? as u8, number(2)?, number(3)?, number(4)? as u8), Duration::from_secs(60 * u64::from(number(5).unwrap_or(0)))),
        Some("restore") => {
            let original = (number(1)? as u8, number(2)?, number(3)?, number(4)? as u8);
            retry(Duration::from_secs(30), || set(&mouse, original))?;
        }
        _ => return Err("see the top of this file for the arguments".into()),
    }
    mouse.state().map(|_| ())
}
