//! Changes the real mouse for a second, then restores it. Opt-in only (PLAN.md, 11A):
//!
//!     $env:PCCTL_HW = "1"; cargo test -p pcctl --test mouse_hardware -- --ignored
//!
//! Close G HUB and move the mouse first: it doesn't answer while it's asleep.

use pcctl::hidpp::{Mouse, Settings};

#[test]
#[ignore = "changes the real mouse; run with PCCTL_HW=1"]
fn settings_are_applied_verified_and_restored() {
    if std::env::var("PCCTL_HW").as_deref() != Ok("1") {
        eprintln!("skipped: set PCCTL_HW=1 to run hardware tests");
        return;
    }
    let mut mouse = Mouse::open().unwrap();
    let before = mouse.status().unwrap();
    let test = Settings { dpi: before.settings.dpi + 50, report_rate: if before.settings.report_rate == 500 { 1000 } else { 500 } };
    let applied = mouse.apply(test);
    let restored = mouse.apply(before.settings);
    let released = if before.host { None } else { Some(mouse.release()) };
    let after = mouse.status().unwrap();
    println!("before:\n{before}\n{applied:?}\n{restored:?}\n{released:?}\nafter:\n{after}");
    assert!(applied.is_ok(), "{applied:?}");
    assert_eq!((after.host, after.settings), (before.host, before.settings), "not restored");
}
