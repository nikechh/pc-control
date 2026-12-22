//! Real-headset test: changes sidetone and auto-off briefly, then restores them.
//! Opt-in only (PLAN.md, 11A); the headset must be on:
//!
//!     $env:PCCTL_HW = "1"; cargo test -p pcctl --test hyperx_hardware -- --ignored --nocapture

use pcctl::hyperx::{Headset, Setting};

#[test]
#[ignore = "changes the real headset's settings; run with PCCTL_HW=1"]
fn settings_are_applied_verified_and_restored() {
    if std::env::var("PCCTL_HW").as_deref() != Ok("1") {
        eprintln!("skipped: set PCCTL_HW=1 to run hardware tests");
        return;
    }
    let mut headset = Headset::open().unwrap_or_else(|e| panic!("{e}"));
    let before = headset.status().unwrap_or_else(|e| panic!("{e}"));
    eprintln!("before:\n{before}");

    let auto_off = if before.auto_off_minutes == 30 { 20 } else { 30 };
    let sidetone = if before.sidetone == 1 { 2 } else { 1 };
    // No asserts until everything is restored.
    let mut outcomes = Vec::new();
    for (change, restore) in [
        (Setting::AutoOff(auto_off), Setting::AutoOff(before.auto_off_minutes)),
        (Setting::Sidetone(sidetone), Setting::Sidetone(before.sidetone)),
    ] {
        for setting in [change, restore] {
            let outcome = headset.apply(setting);
            eprintln!("{setting}: {outcome:?}");
            outcomes.push(outcome);
        }
    }
    let after = headset.status().unwrap_or_else(|e| panic!("{e}"));
    eprintln!("after:\n{after}");
    assert_eq!(
        (after.sidetone, after.auto_off_minutes),
        (before.sidetone, before.auto_off_minutes),
        "headset settings not restored"
    );
    assert!(outcomes.iter().all(|o| o.is_ok()), "{outcomes:?}");
}
