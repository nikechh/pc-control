//! Lighting on its own thread: one OpenRGB connection, one queue, no idle work.

use std::collections::VecDeque;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use pcctl::openrgb::{self, Change, Client, Color, Controller, Target};
use pcctl::preset;
use pcctl::report::Outcome;

pub const TARGETS: [Target; 3] = [Target::Ram, Target::Gpu, Target::Board];
/// At most ~20 color updates a second while dragging (PLAN.md, 13A).
const MIN_GAP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Refresh,
    Preset(String),
    Set(Vec<Target>, Change),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModeInfo {
    pub name: String,
    pub takes_color: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub name: String,
    pub leds: usize,
    pub can_save: bool,
    pub mode: String,
    pub modes: Vec<ModeInfo>,
    pub color: Color,
}

impl Device {
    pub fn takes_color(&self) -> bool {
        self.modes.iter().any(|m| m.name == self.mode && m.takes_color)
    }
}

/// One entry per `TARGETS`, in that order.
pub type Devices = Vec<Result<Device, String>>;

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// `Err`: OpenRGB can't be reached at all.
    Devices(Result<Devices, String>),
    Results(Vec<(Target, Outcome)>),
    Preset { name: String, outcome: Outcome },
}

fn describe(c: &Controller) -> Device {
    use openrgb::codec::ColorMode::{ModeSpecific, PerLed};
    let own = c.active().filter(|m| m.color_kind() == ModeSpecific).and_then(|m| m.colors.first());
    Device {
        name: c.name.clone(),
        leds: c.leds.len(),
        can_save: c.modes.iter().any(|m| m.can_save()),
        mode: c.active().map_or("?".into(), |m| m.name.clone()),
        modes: c
            .modes
            .iter()
            .map(|m| ModeInfo { name: m.name.clone(), takes_color: matches!(m.color_kind(), PerLed | ModeSpecific) })
            .collect(),
        // Unused LEDs are often black; show the first lit one.
        color: own.or(c.colors.iter().find(|c| **c != Color::new(0, 0, 0))).copied().unwrap_or(Color::new(0, 0, 0)),
    }
}

fn read(client: &mut Client) -> Result<Devices, String> {
    let all = client.controllers().map_err(|e| e.to_string())?;
    Ok(TARGETS
        .iter()
        .map(|&t| openrgb::resolve(&all, t, None).map(|i| describe(&all[i])).map_err(|e| e.to_string()))
        .collect())
}

/// Takes the next command, dropping colors that a newer one for the same devices
/// replaces. The last value always gets sent.
fn next(queue: &mut VecDeque<Cmd>) -> Option<Cmd> {
    let first = queue.pop_front()?;
    if let (true, Some(newer)) = (is_color(&first), queue.front()) {
        if is_color(newer) && targets(&first) == targets(newer) {
            return next(queue);
        }
    }
    Some(first)
}

fn is_color(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Set(_, Change::Color(_) | Change::Mode { color: Some(_), .. }))
}

fn targets(cmd: &Cmd) -> &[Target] {
    match cmd {
        Cmd::Set(t, _) => t,
        _ => &[],
    }
}

/// Runs until the sending side is gone.
pub fn run(commands: Receiver<Cmd>, addr: &str, emit: impl Fn(Update)) {
    let mut client: Option<Client> = None;
    let mut queue = VecDeque::new();
    loop {
        if queue.is_empty() {
            match commands.recv() {
                Ok(cmd) => queue.push_back(cmd),
                Err(_) => return,
            }
        }
        queue.extend(commands.try_iter());
        let Some(cmd) = next(&mut queue) else { continue };
        let started = Instant::now();
        let color = is_color(&cmd);

        if client.is_none() {
            match Client::connect(addr) {
                Ok(c) => client = Some(c),
                Err(e) => {
                    emit(Update::Devices(Err(e.to_string())));
                    continue;
                }
            }
        }
        let c = client.as_mut().expect("connected above");
        let mut failed = false;
        match cmd {
            Cmd::Refresh => {}
            Cmd::Set(targets, change) => {
                let results: Vec<_> = targets.iter().map(|&t| (t, openrgb::apply(c, t, &change))).collect();
                failed = results.iter().any(|(_, o)| matches!(o, Outcome::Failed(_)));
                emit(Update::Results(results));
            }
            Cmd::Preset(name) => {
                let outcome = match preset::resolve_path(&name).and_then(|p| preset::load(&p)) {
                    Ok(preset) => openrgb::apply_profile(c, preset.openrgb_profile.as_deref().unwrap_or_default()),
                    Err(e) => Outcome::Failed(e.to_string()),
                };
                failed = matches!(outcome, Outcome::Failed(_));
                emit(Update::Preset { name, outcome });
            }
        }
        if color && !failed {
            std::thread::sleep(MIN_GAP.saturating_sub(started.elapsed()));
            continue; // the window already shows the color it sent
        }
        let devices = read(c);
        if devices.is_err() {
            client = None; // connect again next time
        }
        emit(Update::Devices(devices));
    }
}

/// Preset names in the presets folder. A missing folder is just an empty list.
pub fn preset_names() -> Vec<String> {
    let Ok(dir) = preset::presets_dir() else { return Vec::new() };
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .filter_map(|p| Some(p.file_stem()?.to_str()?.to_string()))
        .collect();
    // "default" first, then by name.
    names.sort_by_key(|n| (n != "default", n.to_lowercase()));
    names
}

#[cfg(test)]
#[path = "../../pcctl/tests/common/mod.rs"]
mod common;

#[cfg(test)]
mod tests {
    use super::common::{FakeServer, Script};
    use super::*;
    use std::sync::mpsc;

    fn color(hex: &str) -> Cmd {
        Cmd::Set(vec![Target::Ram], Change::Color(Color::from_hex(hex).unwrap()))
    }

    fn run_all(addr: &str, commands: Vec<Cmd>) -> Vec<Update> {
        let (tx, rx) = mpsc::channel();
        commands.into_iter().for_each(|c| tx.send(c).unwrap());
        drop(tx);
        let out = std::cell::RefCell::new(Vec::new());
        run(rx, addr, |u| out.borrow_mut().push(u));
        out.into_inner()
    }

    #[test]
    fn newer_colors_replace_older_ones_but_nothing_else_is_dropped() {
        let gpu = Cmd::Set(vec![Target::Gpu], Change::Color(Color::new(1, 2, 3)));
        let mut queue: VecDeque<Cmd> =
            [color("#000001"), color("#000002"), gpu.clone(), color("#000003"), Cmd::Refresh, color("#000004")].into();
        let got: Vec<Cmd> = std::iter::from_fn(|| next(&mut queue)).collect();
        assert_eq!(got, [color("#000002"), gpu, color("#000003"), Cmd::Refresh, color("#000004")]);
    }

    #[test]
    fn refresh_lists_the_three_devices() {
        let server = FakeServer::start(Script::default());
        let updates = run_all(&server.addr, vec![Cmd::Refresh]);
        let [Update::Devices(Ok(devices))] = updates.as_slice() else { panic!("{updates:?}") };
        assert_eq!(devices.len(), 3);
        let ram = devices[0].as_ref().unwrap();
        assert!(ram.leds > 0 && ram.modes.iter().any(|m| m.name == "Direct" && m.takes_color), "{ram:?}");
    }

    #[test]
    fn dragging_sends_the_last_color() {
        let server = FakeServer::start(Script::default());
        let updates = run_all(&server.addr, (0..100).map(|i| color(&format!("#0000{i:02X}"))).collect());
        let [Update::Results(results)] = updates.as_slice() else { panic!("{updates:?}") };
        assert!(results[0].1.is_ok(), "{results:?}");
        let ram = &server.controllers()[0];
        assert!(ram.colors.iter().all(|c| *c == Color::new(0, 0, 99)), "{:?}", ram.colors.first());
    }

    #[test]
    fn a_dropped_write_is_reported_as_unverified() {
        let server = FakeServer::start(Script { ignore_writes: true, ..Script::default() });
        let updates = run_all(&server.addr, vec![color("#123456")]);
        assert!(matches!(&updates[0], Update::Results(r) if matches!(r[0].1, Outcome::Unverified(_))), "{updates:?}");
    }

    #[test]
    fn openrgb_not_running_is_one_error() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let updates = run_all(&free, vec![Cmd::Refresh]);
        assert!(matches!(updates.as_slice(), [Update::Devices(Err(_))]), "{updates:?}");
    }

    #[test]
    fn missing_ram_only_affects_the_ram() {
        let mut script = Script::default();
        script.controllers.remove(0);
        let server = FakeServer::start(script);
        let updates = run_all(&server.addr, vec![Cmd::Refresh]);
        let [Update::Devices(Ok(devices))] = updates.as_slice() else { panic!("{updates:?}") };
        assert!(devices[0].is_err() && devices[1].is_ok() && devices[2].is_ok());
    }
}
