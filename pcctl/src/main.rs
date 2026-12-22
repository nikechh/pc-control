use std::process::ExitCode;

use pcctl::audio::log::{self, Output};
use pcctl::audio::{self, wasapi, AudioIo, Event, MirrorOpts};
use pcctl::hyperx::{Headset, Setting};
use pcctl::openrgb::{self, Change, Client, Color, Target, DEFAULT_ADDR};
use pcctl::preset;
use pcctl::report::{Outcome, Report};

const USAGE: &str = "\
pcctl - control PC peripherals without vendor software

LIGHTING (through the OpenRGB service):
    pcctl list                                  Show devices OpenRGB controls
    pcctl profiles                              Show profiles saved in OpenRGB
    pcctl set <ram|gpu|board> <#RRGGBB>         Solid color (Direct/Static mode)
    pcctl set <ram|gpu|board> --mode <name> [<#RRGGBB>]
                                                Switch to a named mode
    pcctl apply <preset>                        Apply %APPDATA%\\pc-control\\presets\\<preset>.toml
                                                (or a path to a .toml file)

HEADSET (HyperX Cloud III Wireless):
    pcctl headset                               Show battery, charging, mute and settings
    pcctl headset sidetone <off|1-5>            Hear your own voice in the headset
    pcctl headset auto-off <never|10|20|30>     Power off after this many idle minutes

AUDIO:
    pcctl audio list                            Show output devices (* = default)
    pcctl audio mirror --to <name> [options]    Also play the default output on <name>
                                                until Ctrl+C or `pcctl audio stop`. Names
                                                are parts of a device name, e.g. MAG
        --from <name>                           Copy this output instead of the default
        --delay-ms <0-2000>                     Play later on <name>, to line outputs up
        --wait                                  Wait for devices missing at startup, and
                                                retry unexpected errors every 30 s
        --log                                   Also write events to
                                                %LOCALAPPDATA%\\pc-control\\audio-mirror.log
        --verbose                               Print counters every 10 s
    pcctl audio stop                            Stop a running mirror (also a hidden one)
    pcctl audio autostart                       Show the sign-in autostart entry
    pcctl audio autostart --to <name> [options] Mirror at every sign-in, without a window,
                                                and start it now
                                                (adds --wait and --log; no admin needed)
    pcctl audio autostart --off                 Remove the autostart entry

EXIT CODES:
    headset:  0 done, 1 error, headset off, or change not confirmed
    lighting: 0 every device applied and verified, 2 some applied, 1 nothing applied
    audio:    0 done or stopped with Ctrl+C, 1 error";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &[&str]) -> Result<u8, String> {
    match args {
        [] | ["help"] | ["-h"] | ["--help"] => {
            println!("{USAGE}");
            Ok(0)
        }
        ["list"] => list(),
        ["profiles"] => profiles(),
        ["set", target, rest @ ..] => set(target, rest),
        ["apply", name] => apply(name),
        ["headset"] => headset_status(),
        ["headset", name, value] => headset_set(name, value),
        ["audio", "list"] => audio_list(),
        ["audio", "mirror", rest @ ..] => audio_mirror(rest),
        ["audio", "stop"] => audio_stop(),
        ["audio", "autostart", rest @ ..] => audio_autostart(rest),
        _ => Err(format!("unrecognized arguments: {}\n\n{USAGE}", args.join(" "))),
    }
}

fn headset_status() -> Result<u8, String> {
    let mut headset = Headset::open().map_err(|e| e.to_string())?;
    print!("{}", headset.status().map_err(|e| e.to_string())?);
    Ok(0)
}

fn headset_set(name: &str, value: &str) -> Result<u8, String> {
    let setting = Setting::parse(name, value).map_err(|e| format!("{e}\n\n{USAGE}"))?;
    let mut report = Report::default();
    let outcome = match Headset::open() {
        Ok(mut headset) => headset.apply(setting),
        Err(e) => Outcome::Failed(e.to_string()),
    };
    report.push("headset", outcome);
    print!("{report}");
    Ok(report.exit_code())
}

fn audio_list() -> Result<u8, String> {
    let mut io = wasapi::Wasapi::new().map_err(|e| e.to_string())?;
    let endpoints = io.endpoints().map_err(|e| e.to_string())?;
    let default = io.default_id().ok();
    if endpoints.is_empty() {
        println!("(no active output devices)");
    }
    for e in &endpoints {
        let is_default = default.as_deref() == Some(e.id.as_str());
        let format = io.mix_format(&e.id).unwrap_or_else(|err| format!("format unknown: {err}"));
        println!("{} {}  [{format}]", if is_default { "*" } else { " " }, e.name);
    }
    Ok(0)
}

fn audio_mirror(args: &[&str]) -> Result<u8, String> {
    let opts = MirrorOpts::parse(args).map_err(|e| format!("{e}\n\n{USAGE}"))?;
    let mut out = match opts.log {
        true => Output::open(&log::default_path()?, true, wasapi::local_timestamp)?,
        false => Output::console(),
    };
    // Without a window (autostart), errors only reach the user through the log.
    // main() prints the error to the console itself.
    run_mirror(&opts, &mut out).inspect_err(|e| out.log_only(&format!("error: {e}")))
}

fn run_mirror(opts: &MirrorOpts, out: &mut Output) -> Result<u8, String> {
    let Some(_guard) = wasapi::single_instance(wasapi::MIRROR_MUTEX).map_err(|e| e.to_string())? else {
        return Err(audio::Error::AlreadyRunning.to_string());
    };
    let stop = wasapi::install_stop_handler().map_err(|e| e.to_string())?;
    wasapi::watch_stop_event(wasapi::STOP_EVENT, stop).map_err(|e| e.to_string())?;
    let mut io = wasapi::Wasapi::new().map_err(|e| e.to_string())?;
    io.boost_thread();
    let result = audio::mirror::run(&mut io, opts, stop, &mut |event: &Event| {
        if *event == Event::Idle {
            wasapi::trim_working_set(); // exit review 14A
        }
        out.line(&event.to_string())
    });
    drop(io); // release the streams before saying so
    if let Ok(stats) = &result {
        out.line(&format!("stopped. {}", Event::Stats(*stats)));
    }
    // A console close / sign-out waits in the handler until this point (3A).
    wasapi::mark_stopped();
    result.map(|_| 0).map_err(|e| e.to_string())
}

fn audio_stop() -> Result<u8, String> {
    if !wasapi::request_stop(wasapi::STOP_EVENT).map_err(|e| e.to_string())? {
        println!("no audio mirror is running");
        return Ok(0);
    }
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(5) {
        // The mirror holds this name until it has released its streams.
        if wasapi::single_instance(wasapi::MIRROR_MUTEX).map_err(|e| e.to_string())?.is_some() {
            println!("audio mirror stopped");
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("asked the audio mirror to stop, but it's still running after 5 s".into())
}

fn audio_autostart(args: &[&str]) -> Result<u8, String> {
    let entry = &wasapi::AUTOSTART;
    match args {
        [] => {
            match wasapi::reg_get(entry).map_err(|e| e.to_string())? {
                Some(command) => {
                    println!("autostart is on:\n  {command}");
                    // A moved or deleted pcctl.exe makes Windows run nothing, silently (2A).
                    match audio::autostart_exe(&command) {
                        Some(exe) if !std::path::Path::new(exe).exists() => println!(
                            "warning: {exe} no longer exists, so nothing starts at sign-in.\n\
                             Run `pcctl audio autostart --to <name>` again from where pcctl.exe is now."
                        ),
                        _ => {}
                    }
                }
                None => println!("autostart is off"),
            }
            Ok(0)
        }
        ["--off"] => {
            if wasapi::reg_remove(entry).map_err(|e| e.to_string())? {
                println!("autostart is off. A mirror running now keeps running; stop it with `pcctl audio stop`.");
            } else {
                println!("autostart was already off");
            }
            Ok(0)
        }
        rest => {
            let opts = MirrorOpts::parse(rest).map_err(|e| format!("{e}\n\n{USAGE}"))?;
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let conhost = format!(r"{root}\System32\conhost.exe");
            if !std::path::Path::new(&conhost).exists() {
                return Err(format!("{conhost} not found; it's needed to run the mirror without a window"));
            }
            let exe = std::env::current_exe().map_err(|e| format!("can't find pcctl.exe's own path: {e}"))?;
            let exe = exe.to_string_lossy().into_owned();
            let command = audio::autostart_command(&conhost, &exe, &opts);
            wasapi::reg_set(entry, &command).map_err(|e| e.to_string())?;
            println!("autostart is on. At every sign-in Windows runs, without a window:\n  {command}");
            println!("Events go to {}.", log::default_path()?.display());
            println!("Turn it off with `pcctl audio autostart --off` (or in Settings > Apps > Startup).");
            if exe.to_lowercase().contains(r"\target\") {
                println!(
                    "note: {exe} is a build output; `cargo build` replaces it and `cargo clean` deletes it.\n\
                     Copy pcctl.exe somewhere stable and run `audio autostart` from there."
                );
            }
            start_hidden(&conhost, &exe, &opts)?;
            Ok(0)
        }
    }
}

/// Start the autostart command now, so it works without signing out (2A). A
/// mirror that's already running (hidden or in a console) is left alone.
fn start_hidden(conhost: &str, exe: &str, opts: &MirrorOpts) -> Result<(), String> {
    if wasapi::single_instance(wasapi::MIRROR_MUTEX).map_err(|e| e.to_string())?.is_none() {
        println!("An audio mirror is already running; it keeps its old settings until it's restarted\n\
                  (`pcctl audio stop`, then sign out and in, or run `audio autostart` again).");
        return Ok(());
    }
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    std::process::Command::new(conhost)
        .args(audio::autostart_args(exe, opts))
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("autostart is set, but starting the mirror now failed: {e}"))?;
    println!("Started it now, too (stop: `pcctl audio stop`).");
    Ok(())
}

fn connect() -> Result<Client, String> {
    Client::connect(DEFAULT_ADDR).map_err(|e| e.to_string())
}

fn parse_color(s: &str) -> Result<Color, String> {
    Color::from_hex(s).ok_or_else(|| format!("\"{s}\" isn't a color; use #RRGGBB, e.g. #0000FF"))
}

fn list() -> Result<u8, String> {
    let mut client = connect()?;
    let controllers = client.controllers().map_err(|e| e.to_string())?;
    println!("OpenRGB at {DEFAULT_ADDR} (SDK protocol {})", client.version());
    for (i, c) in controllers.iter().enumerate() {
        println!("[{i}] {:<11} {}", c.device_type.label(), c.name);
        println!("     location: {}", c.location);
        let zones: Vec<String> = c.zones.iter().map(|z| format!("{} ({} LEDs)", z.name, z.leds_count)).collect();
        println!("     zones:    {}", zones.join(", "));
        println!("     mode:     {}", c.active().map_or("?", |m| m.name.as_str()));
        let modes: Vec<&str> = c.modes.iter().map(|m| m.name.as_str()).collect();
        println!("     modes:    {}", modes.join(", "));
        let savable: Vec<&str> = c.modes.iter().filter(|m| m.can_save()).map(|m| m.name.as_str()).collect();
        println!("     can save to device: {}", if savable.is_empty() { "no".to_string() } else { savable.join(", ") });
    }
    Ok(0)
}

fn profiles() -> Result<u8, String> {
    let mut client = connect()?;
    let names = client.profiles().map_err(|e| e.to_string())?;
    if names.is_empty() {
        println!("(no profiles saved in OpenRGB)");
    }
    for name in names {
        println!("{name}");
    }
    Ok(0)
}

fn set(target: &str, rest: &[&str]) -> Result<u8, String> {
    let target = Target::parse(target).ok_or_else(|| format!("unknown device \"{target}\"; use ram, gpu or board"))?;
    let change = match rest {
        [color] => Change::Color(parse_color(color)?),
        ["--mode", name] => Change::Mode { name: name.to_string(), color: None },
        ["--mode", name, color] => Change::Mode { name: name.to_string(), color: Some(parse_color(color)?) },
        _ => return Err(format!("expected a color or --mode <name>\n\n{USAGE}")),
    };
    let mut report = Report::default();
    let outcome = match connect() {
        Ok(mut client) => openrgb::apply(&mut client, target, &change),
        Err(e) => Outcome::Failed(e),
    };
    report.push(target.label(), outcome);
    print!("{report}");
    Ok(report.exit_code())
}

fn apply(name: &str) -> Result<u8, String> {
    let path = preset::resolve_path(name).map_err(|e| e.to_string())?;
    let preset = preset::load(&path).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    if let Some(profile) = &preset.openrgb_profile {
        let outcome = match connect() {
            Ok(mut client) => openrgb::apply_profile(&mut client, profile),
            Err(e) => Outcome::Failed(e),
        };
        report.push("lighting", outcome);
    }
    print!("{report}");
    Ok(report.exit_code())
}
