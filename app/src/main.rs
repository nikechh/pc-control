//! pc-control: the full window, and with `--flyout` the tray's quick actions.
//! Hardware work happens in worker threads (lighting.rs, audio.rs); this file only
//! moves values between them and the Slint pages.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod color;
mod lighting;
mod mouse;

use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};

use color::Hsv;
use lighting::{Update, TARGETS};
use pcctl::hidpp::{Settings as MouseSettings, Status as MouseStatus, DPI_STEP, REPORT_RATES};
use pcctl::hyperx::{Setting, AUTO_OFF_MINUTES};
use pcctl::openrgb::{Change, Color, Target, DEFAULT_ADDR};
use pcctl::report::Outcome;
use pcctl::settings::{Hotkey as Keys, Settings as Config, ACTIONS};
use pcctl::{preset, tray};
use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

slint::include_modules!();

const SWATCHES: [&str; 10] =
    ["#FF2A3D", "#FF6A00", "#FFC400", "#2BD45A", "#00C8D7", "#1F5BFF", "#7A3CFF", "#FF3CAC", "#FFFFFF", "#FF9A3C"];

enum View {
    Main(MainWindow),
    Flyout(Flyout),
}

impl View {
    fn app(&self) -> App<'_> {
        match self {
            Self::Main(w) => w.global::<App>(),
            Self::Flyout(w) => w.global::<App>(),
        }
    }
}

struct Ui {
    view: View,
    lighting: Sender<lighting::Cmd>,
    audio: Sender<audio::Cmd>,
    headset: Sender<audio::HeadsetCmd>,
    mouse: Sender<mouse::Cmd>,
    /// What the mouse page shows and changes.
    mouse_settings: Option<MouseSettings>,
    config: Config,
    demo: bool,
    presets: Vec<String>,
    active_preset: String,
    devices: lighting::Devices,
    results: [Option<Outcome>; 3],
    /// Index into TARGETS; TARGETS.len() = all.
    selected: usize,
    picked: Hsv,
    audio_state: audio::Snapshot,
    held: ModifiersState,
    /// Index into ACTIONS while its new hotkey is being pressed.
    recording: Option<usize>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui(f: impl FnOnce(&mut Ui)) {
    UI.with(|ui| {
        if let Some(ui) = ui.borrow_mut().as_mut() {
            f(ui);
        }
    });
}

/// From a worker thread: run `f` on the UI thread.
fn post(f: impl FnOnce(&mut Ui) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_ui(f));
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

fn paint(c: Color) -> slint::Color {
    slint::Color::from_rgb_u8(c.r, c.g, c.b)
}

fn option(title: impl Into<SharedString>) -> Choosable {
    Choosable { title: title.into(), ..Default::default() }
}

fn result_of(outcome: &Option<Outcome>) -> (SharedString, i32) {
    match outcome {
        None => ("".into(), 0),
        Some(o) => {
            let level = match o {
                Outcome::Ok(_) => 1,
                Outcome::Skipped(_) | Outcome::Unverified(_) => 2,
                Outcome::Failed(_) => 3,
            };
            (o.label().into(), level)
        }
    }
}

impl Ui {
    // ----- lighting -----

    fn targets(&self) -> Vec<Target> {
        TARGETS.get(self.selected).map_or(TARGETS.to_vec(), |t| vec![*t])
    }

    /// The device whose mode and color the controls show ("all" shows the first one found).
    fn lead(&self) -> Option<&lighting::Device> {
        match self.devices.get(self.selected) {
            Some(d) => d.as_ref().ok(),
            None => self.devices.iter().find_map(|d| d.as_ref().ok()),
        }
    }

    /// Modes offered for the selection; for "all", those every device has.
    fn modes(&self) -> Vec<lighting::ModeInfo> {
        let Some(lead) = self.lead() else { return Vec::new() };
        let everywhere = |name: &str| self.devices.iter().flatten().all(|d| d.modes.iter().any(|m| m.name == name));
        lead.modes.iter().filter(|m| self.selected < TARGETS.len() || everywhere(&m.name)).cloned().collect()
    }

    fn on_lighting(&mut self, update: Update) {
        match update {
            Update::Devices(Ok(devices)) => {
                self.devices = devices;
                self.view.app().set_lighting_problem("".into());
                self.learn_preset_colors();
                self.pick_from_device();
            }
            Update::Devices(Err(problem)) => {
                let app = self.view.app();
                app.set_lighting_problem(problem.into());
                app.set_lighting_command("Start-Service OpenRGB".into());
            }
            Update::Results(results) => {
                for (target, outcome) in results {
                    let i = TARGETS.iter().position(|t| *t == target).expect("known target");
                    self.results[i] = Some(outcome);
                }
            }
            Update::Saved { name, outcome } => {
                let app = self.view.app();
                let ok = outcome.is_ok();
                app.set_save_problem(if ok { "".into() } else { outcome.detail().into() });
                app.set_saved(if ok { format!("Saved \"{name}\".").into() } else { "".into() });
                app.set_name_taken(ok);
                if ok {
                    self.presets = preset::names();
                    // The devices are read right after this, which gives the tile its colors.
                    self.active_preset = name;
                }
            }
            Update::Preset { name, results } => {
                let _ = self.mouse.send(mouse::Cmd::Preset(name.clone()));
                let failed: Vec<_> = results.iter().filter(|(_, o)| matches!(o, Outcome::Failed(_))).map(|(_, o)| o.detail()).collect();
                self.view.app().set_preset_problem(failed.join("; ").into());
                self.active_preset = if failed.is_empty() { name } else { String::new() };
                self.results = Default::default();
                for (target, outcome) in results {
                    for (i, t) in TARGETS.iter().enumerate() {
                        if target.is_none_or(|only| only == *t) {
                            self.results[i] = Some(outcome.clone());
                        }
                    }
                }
            }
        }
        self.show_lighting();
    }

    /// Right after a preset was applied, the devices show its colors: remember them for its tile.
    fn learn_preset_colors(&mut self) {
        if self.active_preset.is_empty() || self.demo {
            return;
        }
        let Some(colors) = self.devices.iter().map(|d| Some(d.as_ref().ok()?.color.to_string())).collect::<Option<Vec<_>>>()
        else {
            return;
        };
        if self.config.colors.get(&self.active_preset) != Some(&colors) {
            self.config.colors.insert(self.active_preset.clone(), colors);
            self.save();
        }
    }

    fn save(&self) {
        if !self.demo {
            if let Err(e) = self.config.save() {
                self.view.app().set_preset_problem(e.into());
            }
        }
    }

    fn pick_from_device(&mut self) {
        if let Some(color) = self.lead().map(|d| d.color) {
            self.picked = Hsv::from_color(color);
        }
    }

    fn show_lighting(&self) {
        let app = self.view.app();
        let shorts = ["RAM", "GPU", "Board"];
        let devices = self.devices.iter().enumerate().map(|(i, d)| {
            let (result, result_level) = result_of(&self.results[i]);
            // The reason behind anything but "ok" is worth reading.
            let detail = self.results[i].as_ref().filter(|o| !o.is_ok()).map_or("", |o| o.detail());
            match d {
                Ok(d) => {
                    let leds = if d.leds == 1 { "1 LED".to_string() } else { format!("{} LEDs", d.leds) };
                    let keeps = if d.can_save { "" } else { " · can't store colors itself, needs OpenRGB running" };
                    Device {
                        short: shorts[i].into(),
                        name: d.name.as_str().into(),
                        info: format!("{leds}{keeps}").into(),
                        mode: d.mode.as_str().into(),
                        color: paint(d.color),
                        hex: d.color.to_string().into(),
                        takes_color: d.takes_color(),
                        result,
                        result_level,
                        problem: detail.into(),
                    }
                }
                Err(problem) => Device {
                    short: shorts[i].into(),
                    name: "not found".into(),
                    problem: problem.as_str().into(),
                    ..Default::default()
                },
            }
        });
        app.set_devices(model(devices.collect()));
        app.set_selected(self.selected as i32);

        let modes = self.modes();
        let current = self.lead().and_then(|d| modes.iter().position(|m| m.name == d.mode));
        app.set_mode(current.map_or(-1, |i| i as i32));
        app.set_modes(model(modes.iter().map(|m| option(m.name.as_str())).collect()));
        app.set_picker(self.selected == TARGETS.len() || self.lead().is_none_or(|d| d.takes_color()));
        self.show_picked();

        app.set_active_preset(self.active_preset.as_str().into());
        let presets = self.presets.iter().map(|name| Preset {
            name: name.as_str().into(),
            current: *name == self.active_preset,
            // Gray until the preset has been applied once.
            colors: model(match self.config.colors.get(name) {
                Some(colors) => colors.iter().filter_map(|c| Color::from_hex(c)).map(paint).collect(),
                None => vec![slint::Color::from_rgb_u8(0x80, 0x7a, 0x84)],
            }),
        });
        app.set_presets(model(presets.collect()));
    }

    fn show_picked(&self) {
        let app = self.view.app();
        let color = self.picked.to_color();
        app.set_hue(self.picked.h);
        app.set_strength(self.picked.s);
        app.set_brightness(self.picked.v * 100.0);
        app.set_picked(paint(color));
        app.set_hex(color.to_string().into());
    }

    fn set_color(&mut self, picked: Hsv) {
        self.picked = picked;
        let color = picked.to_color();
        // Keep an effect that takes a color (such as Static); otherwise use Direct.
        let mode = self.lead().filter(|d| self.selected < TARGETS.len() && d.takes_color()).map(|d| d.mode.clone());
        let change = match &mode {
            Some(name) => Change::Mode { name: name.clone(), color: Some(color) },
            None => Change::Color(color),
        };
        for target in self.targets() {
            let i = TARGETS.iter().position(|t| *t == target).expect("known target");
            self.results[i] = None;
            if let Some(Ok(d)) = self.devices.get_mut(i) {
                d.color = color;
                if mode.is_none() {
                    let direct = d.modes.iter().any(|m| m.name == "Direct");
                    d.mode = if direct { "Direct" } else { "Static" }.into();
                }
            }
        }
        self.active_preset.clear();
        let _ = self.lighting.send(lighting::Cmd::Set(self.targets(), change));
        self.show_lighting();
    }

    fn set_mode(&mut self, index: usize) {
        let Some(mode) = self.modes().get(index).cloned() else { return };
        let color = mode.takes_color.then(|| self.picked.to_color());
        self.active_preset.clear();
        self.results = Default::default();
        for target in self.targets() {
            let i = TARGETS.iter().position(|t| *t == target).expect("known target");
            if let Some(Ok(d)) = self.devices.get_mut(i) {
                d.mode.clone_from(&mode.name);
            }
        }
        let _ = self.lighting.send(lighting::Cmd::Set(self.targets(), Change::Mode { name: mode.name, color }));
        self.show_lighting();
    }

    // ----- audio -----

    fn on_audio(&mut self, state: audio::Snapshot) {
        // The sign-in entry is the best guess for an output that was never picked here.
        if self.config.target.is_empty() {
            if let Some(auto) = &state.autostart {
                self.config.target.clone_from(&auto.to);
                self.config.delay_ms = auto.delay_ms;
            }
        }
        self.audio_state = state;
        self.view.app().set_mirror_busy(false);
        self.show_audio();
    }

    fn show_audio(&self) {
        let app = self.view.app();
        let s = &self.audio_state;
        // "MAG 274QRFW (NVIDIA High Definition Audio)" -> name and driver
        let split = |name: &str| match name.split_once(" (") {
            Some((a, b)) => (a.to_string(), b.trim_end_matches(')').to_string()),
            None => (name.to_string(), String::new()),
        };
        let is_default = |e: &pcctl::audio::Endpoint| s.default_id.as_deref() == Some(e.id.as_str());
        let source = s.outputs.iter().find(|e| is_default(e)).map(|e| split(&e.name));
        // "Headphones (HyperX Cloud III Wireless)": the part in brackets says more.
        let source = source.map_or("None".into(), |(a, b)| if a == "Headphones" || a == "Speakers" { b } else { a });
        app.set_source(source.into());

        let to = &self.config.target;
        let target = pcctl::audio::match_device(&s.outputs, to).ok().filter(|_| !to.is_empty());
        let shown = target.map_or(split(to).0, |e| split(&e.name).0);
        app.set_target_name(shown.into());
        app.set_target(target.and_then(|t| s.outputs.iter().position(|e| e.id == t.id)).map_or(-1, |i| i as i32));
        let targets = s.outputs.iter().map(|e| {
            let (title, sub) = split(&e.name);
            let icon = if title == "Headphones" { "headphones" } else if sub.contains("NVIDIA") { "monitor" } else { "speaker" };
            Choosable {
                title: title.into(),
                sub: sub.into(),
                icon: icon.into(),
                tag: if is_default(e) { "Default output" } else { "" }.into(),
                disabled: is_default(e),
            }
        });
        app.set_targets(model(targets.collect()));

        let (word, level, reason) = audio::describe(s);
        app.set_mirror_on(s.running);
        app.set_mirror_word(word.into());
        app.set_mirror_level(level);
        app.set_mirror_reason(reason.into());
        app.set_delay(self.config.delay_ms as f32);
        app.set_autostart(s.autostart.is_some() || s.tray_autostart == Some(true));
        app.set_tray(s.tray);
        app.set_audio_problem(s.problem.as_str().into());
    }

    fn send_audio(&self, cmd: audio::Cmd) {
        self.view.app().set_mirror_busy(!self.demo);
        let _ = self.audio.send(cmd);
    }

    /// Starting anything needs an output; says so when there is none.
    fn need_target(&self) -> bool {
        let missing = self.config.target.is_empty();
        if missing {
            self.view.app().set_audio_problem("Choose an output under Audio first.".into());
        }
        missing
    }

    // ----- mouse -----

    fn on_mouse(&mut self, update: mouse::Update) {
        let app = self.view.app();
        app.set_mouse_busy(false);
        app.set_mouse_problem(update.problem.unwrap_or_default().into());
        app.set_mouse_control(update.saved.is_some());
        let known = update.status.as_ref().ok();
        // A mouse that just woke up may not have the saved settings back yet.
        self.mouse_settings = update.saved.or(known.map(|s| s.settings)).or(self.mouse_settings);
        app.set_mouse_known(self.mouse_settings.is_some());
        app.set_mouse_battery(known.map_or(String::new(), |s| format!("{}%{}", s.battery, if s.charging { " charging" } else { "" })).into());
        let dpi = self.mouse_settings.map(|s| format!("{} DPI", s.dpi));
        let line = match (&update.status, dpi) {
            (Ok(s), Some(dpi)) => format!("{dpi} · {}%", s.battery),
            (Err(_), Some(dpi)) => format!("{dpi} · asleep"),
            _ => "not answering".into(),
        };
        app.set_mouse_line(line.into());
        app.set_mouse_note(match &update.status {
            Ok(_) => "".into(),
            Err(e) => format!("{}{}. Move it to wake it up.", e[..1].to_uppercase(), &e[1..]).into(),
        });
        self.show_mouse_settings();
    }

    fn show_mouse_settings(&self) {
        if let Some(s) = self.mouse_settings {
            let app = self.view.app();
            app.set_dpi(s.dpi.into());
            app.set_rate(REPORT_RATES.iter().position(|r| *r == s.report_rate).map_or(-1, |i| i as i32));
        }
    }

    fn set_mouse(&mut self, settings: Option<MouseSettings>) {
        if settings.is_some() {
            self.mouse_settings = settings;
        }
        self.view.app().set_mouse_busy(!self.demo);
        let _ = self.mouse.send(mouse::Cmd::Set(settings));
        self.show_mouse_settings();
    }

    // ----- hotkeys -----

    fn show_hotkeys(&self) {
        let keys = self.config.hotkeys();
        let rows = ACTIONS.iter().enumerate().map(|(i, (_, action, _))| Hotkey {
            action: (*action).into(),
            keys: keys[i].to_string().into(),
            recording: self.recording == Some(i),
        });
        self.view.app().set_hotkeys(model(rows.collect()));
    }

    /// Lets the tray take the hotkeys (again) and says which ones it couldn't get.
    fn register_hotkeys(&self) {
        let taken = if self.demo { 0 } else { tray::reload_hotkeys() };
        let keys = self.config.hotkeys();
        let names: Vec<_> = (0..keys.len()).filter(|i| taken & 1 << i != 0).map(|i| keys[i].to_string()).collect();
        let problem = match names.as_slice() {
            [] => String::new(),
            names => format!("Another program already uses {}. Choose different keys.", names.join(", ")),
        };
        self.view.app().set_hotkey_problem(problem.into());
    }

    fn record(&mut self, action: Option<usize>) {
        self.recording = action;
        if action.is_some() {
            // Otherwise pressing a hotkey that's in use would run it.
            tray::post(tray::MSG_PAUSE_HOTKEYS);
            self.view.app().set_hotkey_problem("".into());
        } else {
            self.register_hotkeys();
        }
        self.show_hotkeys();
    }

    /// A key was pressed while recording.
    fn recorded(&mut self, action: usize, code: KeyCode) {
        if code == KeyCode::Escape {
            return self.record(None);
        }
        if is_modifier(code) {
            return;
        }
        let app = self.view.app();
        let Some(keys) = pressed(code, self.held) else {
            app.set_hotkey_problem("Use Ctrl or Alt together with a letter, a digit or F1 to F12.".into());
            return;
        };
        if let Some(other) = self.config.hotkeys().iter().enumerate().position(|(i, k)| i != action && *k == keys) {
            app.set_hotkey_problem(format!("{keys} is already used for \"{}\".", ACTIONS[other].1).into());
            return;
        }
        self.config.hotkeys.insert(ACTIONS[action].0.into(), keys.to_string());
        self.save();
        self.record(None);
    }

    // ----- headset -----

    fn on_headset(&self, update: audio::HeadsetUpdate) {
        let app = self.view.app();
        app.set_headset_busy(false);
        app.set_headset_problem(update.problem.unwrap_or_default().into());
        match update.status {
            Ok(s) => {
                app.set_battery(s.battery.map_or("?".into(), |b| format!("{b}%")).into());
                app.set_headset_line(format!("{} · mic {}", s.charging, if s.muted { "muted" } else { "live" }).into());
                app.set_sidetone(s.sidetone.into());
                app.set_auto_off(AUTO_OFF_MINUTES.iter().position(|m| *m == s.auto_off_minutes).map_or(-1, |i| i as i32));
            }
            Err(problem) => {
                app.set_battery("".into());
                app.set_sidetone(-1);
                app.set_headset_line(problem.into());
            }
        }
    }

    fn send_headset(&self, setting: Setting) {
        self.view.app().set_headset_busy(!self.demo);
        let _ = self.headset.send(audio::HeadsetCmd::Apply(setting));
    }
}

fn connect_callbacks(app: &App) {
    app.on_apply_preset(|name| {
        with_ui(|ui| {
            let _ = ui.lighting.send(lighting::Cmd::Preset(name.to_string()));
        })
    });
    app.on_select(|i| {
        with_ui(|ui| {
            ui.selected = (i.max(0) as usize).min(TARGETS.len());
            ui.pick_from_device();
            ui.show_lighting();
        })
    });
    app.on_set_mode(|i| with_ui(|ui| ui.set_mode(i.max(0) as usize)));
    app.on_wheel_at(|x, y| {
        with_ui(|ui| {
            let mut to = ui.picked.at_wheel(x, y);
            if to.v < 0.05 {
                to.v = 1.0; // picking a hue on a dark color would show nothing
            }
            ui.set_color(to);
        })
    });
    app.on_bright(|v| with_ui(|ui| ui.set_color(Hsv { v: v / 100.0, ..ui.picked })));
    app.on_set_hex(|text| {
        with_ui(|ui| match Color::from_hex(text.trim()) {
            Some(c) => ui.set_color(Hsv::from_color(c)),
            None => ui.show_picked(),
        })
    });
    app.on_set_swatch(|c| with_ui(|ui| ui.set_color(Hsv::from_color(Color::new(c.red(), c.green(), c.blue())))));

    app.on_toggle_mirror(|| {
        with_ui(|ui| {
            if ui.audio_state.running {
                ui.send_audio(audio::Cmd::Stop);
            } else if !ui.need_target() {
                ui.save(); // the tray reads the output from the file
                ui.send_audio(audio::Cmd::Start(ui.config.mirror_opts()));
            }
        })
    });
    app.on_set_target(|i| {
        with_ui(|ui| {
            let Some(output) = ui.audio_state.outputs.get(i.max(0) as usize) else { return };
            if output.name != ui.config.target {
                ui.config.target = output.name.clone();
                ui.save();
                ui.show_audio();
                ui.send_audio(audio::Cmd::Change(ui.config.mirror_opts()));
            }
        })
    });
    app.on_set_delay(|ms| {
        with_ui(|ui| {
            let ms = ms.clamp(0, pcctl::audio::MAX_DELAY_MS as i32) as u32;
            if ms != ui.config.delay_ms {
                ui.config.delay_ms = ms;
                ui.save();
                if !ui.config.target.is_empty() {
                    ui.send_audio(audio::Cmd::Change(ui.config.mirror_opts()));
                }
            }
        })
    });
    app.on_toggle_autostart(|| {
        with_ui(|ui| {
            if ui.view.app().get_autostart() {
                ui.send_audio(audio::Cmd::Autostart(false));
            } else if !ui.need_target() {
                ui.save();
                ui.send_audio(audio::Cmd::Autostart(true));
            }
        })
    });
    app.on_open_log(|| {
        with_ui(|ui| match pcctl::audio::log::default_path() {
            Ok(path) if path.exists() => {
                let _ = Command::new("notepad.exe").arg(path).spawn();
            }
            _ => ui.view.app().set_audio_problem("There's no log yet; it appears when the mirror first runs.".into()),
        })
    });
    app.on_set_sidetone(|i| with_ui(|ui| ui.send_headset(Setting::Sidetone(i.clamp(0, 5) as u8))));
    app.on_set_auto_off(|i| {
        with_ui(|ui| {
            if let Some(minutes) = AUTO_OFF_MINUTES.get(i.max(0) as usize) {
                ui.send_headset(Setting::AutoOff(*minutes));
            }
        })
    });
    app.on_toggle_tray(|| with_ui(|ui| ui.send_audio(audio::Cmd::Tray(!ui.audio_state.tray))));
    app.on_record_hotkey(|i| with_ui(|ui| ui.record(usize::try_from(i).ok().filter(|i| *i < ACTIONS.len()))));
    app.on_name_edited(|name| {
        with_ui(|ui| {
            let app = ui.view.app();
            app.set_name_taken(ui.presets.iter().any(|p| p.eq_ignore_ascii_case(&name)));
            app.set_saved("".into());
        })
    });
    app.on_save_preset(|name| {
        with_ui(|ui| {
            let _ = ui.lighting.send(lighting::Cmd::SavePreset(name.trim().to_string()));
        })
    });
    app.on_toggle_mouse(|| {
        with_ui(|ui| {
            let on = ui.view.app().get_mouse_control();
            // Starts from what the mouse uses now, so turning it on changes nothing yet.
            let settings = ui.mouse_settings.filter(|_| !on).map(|s| MouseSettings {
                dpi: (s.dpi + DPI_STEP / 2) / DPI_STEP * DPI_STEP,
                ..s
            });
            ui.set_mouse(settings);
        })
    });
    app.on_set_dpi(|dpi| {
        with_ui(|ui| {
            let Some(now) = ui.mouse_settings else { return };
            let dpi = u16::try_from(dpi).unwrap_or(now.dpi);
            if dpi != now.dpi {
                ui.set_mouse(Some(MouseSettings { dpi, ..now }));
            }
        })
    });
    app.on_set_rate(|i| {
        with_ui(|ui| {
            let rate = usize::try_from(i).ok().and_then(|i| REPORT_RATES.get(i));
            if let (Some(now), Some(&report_rate)) = (ui.mouse_settings, rate) {
                ui.set_mouse(Some(MouseSettings { report_rate, ..now }));
            }
        })
    });
    app.on_open_presets(|| {
        if let Ok(dir) = pcctl::preset::presets_dir() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = Command::new("explorer.exe").arg(dir).spawn();
        }
    });
    app.on_open_window(|| {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe).spawn();
        }
        let _ = slint::quit_event_loop();
    });
}

/// Sample data, so the look can be checked without touching any device.
fn fill_demo(ui: &mut Ui) {
    let device = |name: &str, leds, mode: &str, modes: &[&str], color: &str, can_save| {
        Ok(lighting::Device {
            name: name.into(),
            leds,
            can_save,
            mode: mode.into(),
            modes: modes.iter().map(|m| lighting::ModeInfo { name: m.to_string(), takes_color: !m.starts_with("Rain") }).collect(),
            color: Color::from_hex(color).expect("valid"),
        })
    };
    let ram = ["Direct", "Static", "Breath", "Comet", "Flame", "Fury", "Rainbow", "Slide", "Twilight", "Voltage", "Wind"];
    ui.presets = ["default", "evening", "focus", "gaming"].map(String::from).to_vec();
    let sets = [["#1F5BFF", "#1F5BFF", "#7A3CFF"], ["#FF9A3C", "#7A2D00", "#7A2D00"], ["#E9F1FF", "#0C1220", "#0C1220"], ["#FF2A3D", "#FF2A3D", "#FF6A00"]];
    ui.config.colors = ui.presets.iter().cloned().zip(sets.map(|s| s.map(String::from).to_vec())).collect();
    ui.config.target = "MAG 274QRFW (NVIDIA High Definition Audio)".into();
    ui.on_lighting(Update::Preset { name: "default".into(), results: vec![(None, Outcome::Ok("demo".into()))] });
    ui.on_lighting(Update::Devices(Ok(vec![
        device("Kingston Fury Beast DDR4", 20, "Direct", &ram, "#1F5BFF", false),
        device("Gigabyte GeForce RTX 5070 Ti Aero OC", 1, "Direct", &["Direct", "Static", "Rainbow"], "#1F5BFF", true),
        device("ASUS PRIME Z690-P D4", 4, "Static", &["Direct", "Static", "Rainbow"], "#7A3CFF", true),
    ])));
    let names = ["Headphones (HyperX Cloud III Wireless)", "MAG 274QRFW (NVIDIA High Definition Audio)", "S22D390 (NVIDIA High Definition Audio)", "Digital Output (High Definition Audio Device)"];
    ui.on_audio(audio::Snapshot {
        outputs: names.iter().map(|n| pcctl::audio::Endpoint { id: n.to_string(), name: n.to_string() }).collect(),
        default_id: Some(names[0].into()),
        running: true,
        event: Some("mirroring Headphones (HyperX Cloud III Wireless) -> MAG 274QRFW (48000 Hz, 2 ch, 32-bit float)".into()),
        ..Default::default()
    });
    let settings = MouseSettings { dpi: 1600, report_rate: 1000 };
    ui.on_mouse(mouse::Update {
        status: Ok(MouseStatus { battery: 44, charging: false, host: true, settings }),
        saved: Some(settings),
        problem: None,
    });
    let app = ui.view.app();
    app.set_battery("54%".into());
    app.set_headset_line("not charging · mic live".into());
    app.set_sidetone(0);
    app.set_auto_off(2);
    app.set_tray(true);
}

fn is_modifier(code: KeyCode) -> bool {
    let name = format!("{code:?}"); // "ControlLeft", "AltRight"
    ["Control", "Alt", "Shift", "Super"].iter().any(|m| name.starts_with(m))
}

/// The hotkey for a key pressed while `held` is down; `None` if it can't be one.
fn pressed(code: KeyCode, held: ModifiersState) -> Option<Keys> {
    let name = format!("{code:?}"); // "KeyA", "Digit1", "F5"
    let key = name.strip_prefix("Key").or(name.strip_prefix("Digit")).unwrap_or(&name);
    let modifiers = [(held.control_key(), "Ctrl+"), (held.alt_key(), "Alt+"), (held.shift_key(), "Shift+")];
    let text: String = modifiers.iter().filter(|(on, _)| *on).map(|(_, m)| *m).chain([key]).collect();
    Keys::parse(&text)
}

/// Alt shows the hotkeys; while one is being recorded, keys go to it instead of the page.
fn on_key(event: &WindowEvent) -> EventResult {
    let mut result = EventResult::Propagate;
    with_ui(|ui| match event {
        WindowEvent::ModifiersChanged(m) => {
            ui.held = m.state();
            ui.view.app().set_alt(ui.held.alt_key());
        }
        WindowEvent::Focused(false) => {
            ui.view.app().set_alt(false);
            if ui.recording.is_some() {
                ui.record(None);
            }
        }
        WindowEvent::KeyboardInput { event, .. } => {
            if let (Some(action), PhysicalKey::Code(code)) = (ui.recording, event.physical_key) {
                result = EventResult::PreventDefault;
                if event.state == ElementState::Pressed {
                    ui.recorded(action, code);
                }
            }
        }
        _ => {}
    });
    result
}

/// Brings an open window to the front instead of opening a second one.
fn show_open_window() -> bool {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE};
    // winit's class name, so an Explorer window on a folder named pc-control doesn't count.
    match unsafe { FindWindowW(w!("Window Class"), w!("pc-control")) } {
        Ok(window) if !window.is_invalid() => unsafe {
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            SetForegroundWindow(window).as_bool()
        },
        _ => false,
    }
}

/// Bottom right of the screen's usable area, just above the clock.
fn place_flyout(window: &slint::Window) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};
    let mut area = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut area as *mut RECT as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    if ok.is_ok() {
        let size = window.size();
        let margin = (12.0 * window.scale_factor()) as i32;
        window.set_position(slint::PhysicalPosition::new(
            area.right - size.width as i32 - margin,
            area.bottom - size.height as i32 - margin,
        ));
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let (flyout, demo) = (has("--flyout"), has("--demo"));

    if !flyout && !demo && show_open_window() {
        return Ok(());
    }

    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(move |attributes| {
            use winit::platform::windows::WindowAttributesExtWindows;
            if flyout { attributes.with_skip_taskbar(true) } else { attributes }
        })
        .select()?;

    let view = if flyout { View::Flyout(Flyout::new()?) } else { View::Main(MainWindow::new()?) };
    let app = view.app();
    connect_callbacks(&app);
    app.set_swatches(model(SWATCHES.iter().filter_map(|h| Color::from_hex(h)).map(paint).collect()));
    if let Some(page) = args.iter().position(|a| a == "--page").and_then(|i| args.get(i + 1)) {
        app.set_page(page.as_str().into());
    }

    let icon = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&tray::icon_rgba(64), 64, 64);
    app.set_icon(Image::from_rgba8(icon));

    let (lighting_tx, lighting_rx) = mpsc::channel();
    let (audio_tx, audio_rx) = mpsc::channel();
    let (headset_tx, headset_rx) = mpsc::channel();
    let (mouse_tx, mouse_rx) = mpsc::channel();
    app.set_rates(model(REPORT_RATES.iter().map(|r| r.to_string().into()).collect::<Vec<SharedString>>()));
    let mut ui = Ui {
        view,
        lighting: lighting_tx,
        audio: audio_tx,
        headset: headset_tx,
        mouse: mouse_tx,
        mouse_settings: None,
        config: if demo { Config::default() } else { Config::load() },
        demo,
        presets: if demo { Vec::new() } else { preset::names() },
        active_preset: String::new(),
        devices: Vec::new(),
        results: Default::default(),
        selected: 0,
        picked: Hsv { h: 0.0, s: 0.0, v: 1.0 },
        audio_state: Default::default(),
        held: Default::default(),
        recording: None,
    };
    if demo {
        fill_demo(&mut ui); // the receivers are dropped: nothing reaches a device
    } else {
        ui.show_lighting();
        let _ = ui.lighting.send(lighting::Cmd::Refresh);
        let _ = ui.audio.send(audio::Cmd::Refresh);
        std::thread::spawn(move || lighting::run(lighting_rx, DEFAULT_ADDR, |u| post(move |ui| ui.on_lighting(u))));
        std::thread::spawn(move || audio::run(audio_rx, |s| post(move |ui| ui.on_audio(s))));
        if !flyout {
            let _ = ui.mouse.send(mouse::Cmd::Read);
        }
        // Also in the flyout: presets can hold mouse settings.
        std::thread::spawn(move || mouse::run(mouse_rx, flyout, |u| post(move |ui| ui.on_mouse(u))));
        if !flyout {
            ui.view.app().set_headset_line("reading…".into());
            let _ = ui.headset.send(audio::HeadsetCmd::Read);
            std::thread::spawn(move || audio::run_headset(headset_rx, |u| post(move |ui| ui.on_headset(u))));
        }
    }

    ui.show_hotkeys();
    if !flyout {
        ui.register_hotkeys();
    }
    match &ui.view {
        View::Main(w) => {
            w.window().on_winit_window_event(|_, event| on_key(event));
            w.show()?;
            // Exactly as many pixels as this screen's scaling needs.
            let size = (184.0 * w.window().scale_factor()).round() as u32;
            let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&color::wheel_rgba(size), size, size);
            w.global::<App>().set_wheel(Image::from_rgba8(pixels));
        }
        View::Flyout(w) => {
            w.on_dismiss(|| {
                let _ = slint::quit_event_loop();
            });
            // Like Windows' own flyouts: gone when you click elsewhere.
            let mut was_active = false;
            w.window().on_winit_window_event(move |window, event| {
                match event {
                    winit::event::WindowEvent::Focused(true) => was_active = true,
                    winit::event::WindowEvent::Focused(false) if was_active && !demo => {
                        let _ = slint::quit_event_loop();
                    }
                    winit::event::WindowEvent::Resized(_) => place_flyout(window),
                    _ => {}
                }
                on_key(event)
            });
            w.show()?;
            place_flyout(w.window());
        }
    }
    UI.with(|cell| *cell.borrow_mut() = Some(ui));
    slint::run_event_loop()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressed_keys_become_hotkeys() {
        let text = |code, held| pressed(code, held).map(|k| k.to_string());
        let (ctrl, alt, shift) = (ModifiersState::CONTROL, ModifiersState::ALT, ModifiersState::SHIFT);
        assert_eq!(text(KeyCode::KeyM, ctrl | alt).as_deref(), Some("Ctrl+Alt+M"));
        assert_eq!(text(KeyCode::Digit1, alt).as_deref(), Some("Alt+1"));
        assert_eq!(text(KeyCode::F9, ctrl | shift).as_deref(), Some("Ctrl+Shift+F9"));
        assert_eq!(text(KeyCode::KeyM, shift), None);
        assert_eq!(text(KeyCode::Space, ctrl), None);
        assert!(is_modifier(KeyCode::ControlLeft) && is_modifier(KeyCode::AltRight) && !is_modifier(KeyCode::KeyA));
    }
}
