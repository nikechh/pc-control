//! The one resident process: tray icon, hotkeys, and the audio mirror on a thread.
//! No Slint in here; clicking the icon starts `pc-control.exe --flyout`, which ends
//! when it closes. Nothing is polled: batteries are read only while you point at the
//! icon, and two threads wait for the mouse to report something.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pcctl::audio::log::{self, Output};
use pcctl::audio::{service, wasapi};
use pcctl::hidpp::Mouse;
use pcctl::hyperx::Headset;
use pcctl::openrgb::{Client, DEFAULT_ADDR};
use pcctl::report::Outcome;
use pcctl::settings::{Hotkey, Settings, ACTIONS};
use pcctl::{preset, tray};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4, NOTIFY_ICON_MESSAGE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const MSG_ICON: u32 = WM_APP + 20;
/// A worker thread left a text in NOTICE.
const MSG_NOTICE: u32 = WM_APP + 21;
/// A worker thread left a new tooltip in TIP.
const MSG_TIP: u32 = WM_APP + 22;
/// Enter or Space on the icon (shellapi.h: NINF_KEY | NIN_SELECT).
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;

const MENU_MIRROR: usize = 1;
const MENU_WINDOW: usize = 2;
const MENU_EXIT: usize = 3;
const MENU_PRESET: usize = 100;

/// Pointing at the icon reads the headset again after this long.
const TIP_AGE: Duration = Duration::from_secs(60);

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static NOTICE: Mutex<String> = Mutex::new(String::new());
static TIP: Mutex<String> = Mutex::new(String::new());
static HOSTING: AtomicBool = AtomicBool::new(false);
static READING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static ICON: Cell<HICON> = const { Cell::new(HICON(std::ptr::null_mut())) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static FLYOUT: RefCell<Option<Child>> = const { RefCell::new(None) };
    static FLYOUT_WAS_OPEN: Cell<bool> = const { Cell::new(false) };
    static TIP_READ: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn main() {
    let start_mirror = std::env::args().any(|a| a == tray::MIRROR_FLAG);
    let Ok(Some(_only)) = wasapi::single_instance("Local\\pc-control-tray") else {
        if start_mirror {
            tray::post(tray::MSG_START_MIRROR);
        }
        return;
    };
    if let Err(e) = run(start_mirror) {
        eprintln!("pc-control-tray: {e}");
        std::process::exit(1);
    }
}

fn run(start: bool) -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: instance.into(),
            lpszClassName: tray::CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        // Never shown. Not a message-only window: those miss "TaskbarCreated" and sign-out.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), tray::CLASS, w!("pc-control tray"), WINDOW_STYLE(0), 0, 0, 0, 0, None, None,
            Some(instance.into()), None,
        )?;
        WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        ICON.set(make_icon()?);
        add_icon(hwnd);
        register_hotkeys(hwnd);
        pcctl::mouse::watch();
        if start {
            start_mirror();
        }
        wasapi::trim_working_set();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn on_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        MSG_ICON => match (lparam.0 & 0xFFFF) as u32 {
            // The press already took the focus from an open flyout, which closes it;
            // the release must not open the next one.
            WM_LBUTTONDOWN => FLYOUT_WAS_OPEN.set(flyout_open()),
            NIN_SELECT | NIN_KEYSELECT => {
                if !FLYOUT_WAS_OPEN.take() {
                    open_flyout();
                }
            }
            WM_CONTEXTMENU => show_menu(hwnd),
            WM_MOUSEMOVE => refresh_tip(),
            _ => {}
        },
        WM_HOTKEY => run_action(wparam.0),
        MSG_NOTICE => notify(hwnd, &NOTICE.lock().unwrap()),
        MSG_TIP => set_tip(hwnd, &TIP.lock().unwrap()),
        tray::MSG_START_MIRROR => start_mirror(),
        tray::MSG_RELOAD_HOTKEYS => return LRESULT(register_hotkeys(hwnd) as isize),
        tray::MSG_PAUSE_HOTKEYS => unregister_hotkeys(hwnd),
        tray::MSG_EXIT | WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
        }
        // Sign-out: Windows ends the process right after this.
        WM_ENDSESSION if wparam.0 != 0 => stop_own_mirror(),
        WM_DESTROY => {
            let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd));
            stop_own_mirror();
            PostQuitMessage(0);
        }
        // Explorer restarted and forgot the icon.
        _ if msg != 0 && msg == TASKBAR_CREATED.get() => add_icon(hwnd),
        _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
    }
    LRESULT(0)
}

// ----- icon -----

fn make_icon() -> windows::core::Result<HICON> {
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as usize;
    let image = tray::icon_image(size);
    unsafe { CreateIconFromResourceEx(&image, true, 0x0003_0000, size as i32, size as i32, LR_DEFAULTCOLOR) }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() }
}

/// Copies `text` into a fixed, NUL-terminated field, cutting what doesn't fit.
fn fill(field: &mut [u16], text: &str) {
    let room = field.len() - 1;
    field.fill(0);
    field.iter_mut().zip(text.encode_utf16().take(room)).for_each(|(to, from)| *to = from);
}

fn change_icon(how: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
    unsafe { Shell_NotifyIconW(how, data) }.as_bool()
}

fn add_icon(hwnd: HWND) {
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = MSG_ICON;
    data.hIcon = ICON.get();
    fill(&mut data.szTip, "pc-control");
    // Right after sign-in the taskbar may not be ready; TaskbarCreated follows then.
    if change_icon(NIM_ADD, &data) {
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        change_icon(NIM_SETVERSION, &data);
    }
}

fn set_tip(hwnd: HWND, text: &str) {
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_TIP | NIF_SHOWTIP;
    fill(&mut data.szTip, text);
    change_icon(NIM_MODIFY, &data);
}

fn notify(hwnd: HWND, text: &str) {
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_INFO;
    data.dwInfoFlags = NIIF_WARNING;
    fill(&mut data.szInfoTitle, "pc-control");
    fill(&mut data.szInfo, text);
    change_icon(NIM_MODIFY, &data);
}

/// From any thread: hand `text` to the window's thread.
fn hand_over(slot: &Mutex<String>, message: u32, text: String) {
    *slot.lock().unwrap() = text;
    let hwnd = HWND(WINDOW.load(Ordering::SeqCst) as *mut _);
    let _ = unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) };
}

fn tell(problem: String) {
    hand_over(&NOTICE, MSG_NOTICE, problem);
}

fn refresh_tip() {
    if TIP_READ.get().is_some_and(|at| at.elapsed() < TIP_AGE) || READING.swap(true, Ordering::SeqCst) {
        return;
    }
    TIP_READ.set(Some(Instant::now()));
    std::thread::spawn(|| {
        let battery = Headset::open().and_then(|mut h| h.status()).ok().and_then(|s| s.battery);
        let mirror = if service::running().unwrap_or(false) { "on" } else { "off" };
        let headset = battery.map_or(String::new(), |b| format!("\nHeadset {b}%"));
        let mouse = Mouse::open().and_then(|mut m| m.status()).map_or(String::new(), |s| format!("\nMouse {}%", s.battery));
        hand_over(&TIP, MSG_TIP, format!("pc-control\nMirror {mirror}{headset}{mouse}"));
        READING.store(false, Ordering::SeqCst);
    });
}

// ----- actions -----

fn window_exe() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.with_file_name("pc-control.exe"))
}

fn open(args: &[&str]) -> Option<Child> {
    let child = Command::new(window_exe()?).args(args).spawn();
    match child {
        Ok(child) => {
            // Windows only lets the program the user just clicked hand over the focus.
            let _ = unsafe { AllowSetForegroundWindow(child.id()) };
            Some(child)
        }
        Err(e) => {
            tell(format!("Can't start pc-control.exe: {e}"));
            None
        }
    }
}

fn flyout_open() -> bool {
    FLYOUT.with_borrow_mut(|f| f.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None))))
}

fn open_flyout() {
    if !flyout_open() {
        FLYOUT.set(open(&["--flyout"]));
    }
}

fn start_mirror() {
    std::thread::spawn(|| {
        if let Err(e) = host_mirror() {
            tell(e);
        }
    });
}

/// Runs the mirror on this thread until it's stopped.
fn host_mirror() -> Result<(), String> {
    let opts = Settings::load().mirror_opts();
    if opts.to.is_empty() {
        return Err("Choose an output for the mirror first: open the window, then Audio.".into());
    }
    if service::running()? {
        return Ok(());
    }
    let mut out = Output::open(&log::default_path()?, false, wasapi::local_timestamp)?;
    // A new flag per run (one byte): a late signal for the last run can't stop this one.
    let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    HOSTING.store(true, Ordering::SeqCst);
    let result = service::host(&opts, stop, &mut out);
    HOSTING.store(false, Ordering::SeqCst);
    result.inspect_err(|e| out.log_only(&format!("error: {e}")))
}

fn stop_own_mirror() {
    if HOSTING.load(Ordering::SeqCst) {
        let _ = service::stop();
    }
}

fn toggle_mirror() {
    std::thread::spawn(|| {
        let result = match service::stop() {
            Ok(false) => host_mirror(),
            other => other.map(|_| ()),
        };
        if let Err(e) = result {
            tell(e);
        }
    });
}

fn apply_preset(name: String) {
    std::thread::spawn(move || {
        let mut results = match Client::connect(DEFAULT_ADDR) {
            Ok(mut client) => preset::apply(&mut client, &name),
            Err(e) => vec![(None, Outcome::Failed(e.to_string()))],
        };
        results.extend(preset::apply_mouse(&name).map(|o| (None, o)));
        // A sleeping mouse isn't a problem: it gets its settings when it wakes up.
        let problems: Vec<_> = results.iter().filter(|(_, o)| !matches!(o, Outcome::Ok(_) | Outcome::Skipped(_))).map(|(_, o)| o.detail()).collect();
        if !problems.is_empty() {
            tell(format!("Preset \"{name}\": {}", problems.join("; ")));
        }
    });
}

/// Index into `ACTIONS`: the presets in the order the window shows them, then the rest.
fn run_action(index: usize) {
    match ACTIONS.get(index).map(|(id, ..)| *id) {
        Some("mirror") => toggle_mirror(),
        Some("window") => {
            open(&[]);
        }
        Some(_) => {
            if let Some(name) = preset::names().into_iter().nth(index) {
                apply_preset(name);
            }
        }
        None => {}
    }
}

// ----- hotkeys -----

fn unregister_hotkeys(hwnd: HWND) {
    for id in 0..ACTIONS.len() {
        let _ = unsafe { UnregisterHotKey(Some(hwnd), id as i32) };
    }
}

fn modifiers(key: &Hotkey) -> HOT_KEY_MODIFIERS {
    [(key.ctrl, MOD_CONTROL), (key.alt, MOD_ALT), (key.shift, MOD_SHIFT)]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(MOD_NOREPEAT, |all, (_, one)| all | one)
}

/// Registers the saved hotkeys. Returns a bit per action another program already has.
fn register_hotkeys(hwnd: HWND) -> usize {
    unregister_hotkeys(hwnd);
    let keys = Settings::load().hotkeys();
    keys.iter().enumerate().fold(0, |taken, (i, key)| {
        let ok = unsafe { RegisterHotKey(Some(hwnd), i as i32, modifiers(key), key.key.into()) }.is_ok();
        if ok { taken } else { taken | 1 << i }
    })
}

// ----- menu -----

fn show_menu(hwnd: HWND) {
    let presets = preset::names();
    let mirror = service::running().unwrap_or(false);
    let picked = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let add = |flags, id, text: &str| {
            let _ = AppendMenuW(menu, flags, id, &HSTRING::from(text));
        };
        for (i, name) in presets.iter().enumerate() {
            add(MF_STRING, MENU_PRESET + i, name);
        }
        if !presets.is_empty() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        add(if mirror { MF_CHECKED } else { MF_STRING }, MENU_MIRROR, "Mirror");
        add(MF_STRING, MENU_WINDOW, "Open full window");
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(MF_STRING, MENU_EXIT, "Exit");

        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // Without these two calls the menu stays open when you click elsewhere (documented).
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        picked.0 as usize
    };
    match picked {
        MENU_MIRROR => toggle_mirror(),
        MENU_WINDOW => {
            open(&[]);
        }
        MENU_EXIT => {
            tray::post(tray::MSG_EXIT);
        }
        id => {
            if let Some(name) = id.checked_sub(MENU_PRESET).and_then(|i| presets.into_iter().nth(i)) {
                apply_preset(name);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_and_stays_terminated() {
        let mut field = [7u16; 5];
        fill(&mut field, "abcdefgh");
        assert_eq!(field, [b'a'.into(), b'b'.into(), b'c'.into(), b'd'.into(), 0]);
        fill(&mut field, "x");
        assert_eq!(field, [b'x'.into(), 0, 0, 0, 0]);
    }

    #[test]
    fn windows_accepts_the_icon() {
        assert!(!make_icon().unwrap().is_invalid());
    }

    #[test]
    fn the_first_actions_are_the_presets() {
        let ids = ACTIONS.map(|(id, ..)| id);
        assert_eq!(&ids[..4], ["preset1", "preset2", "preset3", "preset4"]);
        assert_eq!(&ids[4..], ["mirror", "window"]);
    }
}
