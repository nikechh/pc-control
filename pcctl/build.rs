//! Delay-load the COM/audio/registry DLLs that the `windows` crate imports, so
//! only `pcctl audio ...` maps them. Without this, every lighting command loads
//! ole32, combase, oleaut32, propsys, avrt and advapi32 at startup: about +2.5 MB
//! working set (PLAN-audio-mirror.md, "Dependency"). The HID DLLs are
//! only needed by `pcctl headset`. All of them ship with every Windows 10/11.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        for dll in ["ole32.dll", "combase.dll", "oleaut32.dll", "propsys.dll", "avrt.dll", "advapi32.dll", "hid.dll", "cfgmgr32.dll"] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
        }
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
}
