# TODOS

Deferred work from the plan review (2026-10-26). None of these are in the MVP
(MVP = Step 0 + lighting CLI + mouse spike/module + GUI; see PLAN.md milestones).
T5–T8 come from the security review (PLAN.md, section "Security").

---

## T1. Persist RAM lighting on the DIMMs and stop the OpenRGB service

- **What:** Save the chosen lighting mode into the Kingston FURY controllers so the OpenRGB service no longer has to run all the time.
- **Why:** Once G HUB and NGENUITY are uninstalled, the OpenRGB service (~31 MB working set, LocalSystem) is the largest always-running process left. The project's main goal is minimal resident memory.
- **Context:** OpenRGB reports per-mode `flags`; a manual-save flag (`MODE_FLAG_MANUAL_SAVE`) means the device supports SDK `SaveMode` (packet 1102). The 5A codec already parses `flags`. Check them on the Kingston Fury DDR4 controller (zones "Fury Slot 1/2", SMBus 0x59/0x5B). If saving is supported:
  1. Save the mode to the sticks.
  2. Confirm it survives a cold boot (full power-off, not just a restart).
  3. Switch the `OpenRGB` service to Manual start.
  4. Decide how `pcctl` starts it when needed. Starting a service needs admin unless its permissions are changed with `sc sdset`. If that route is taken, grant **start-only** rights to **your user SID only**, never to Everyone/Users, and never stop/config rights (S6): anything more lets any program control a SYSTEM service.
  If saving is not supported, write down that the 31 MB is the accepted cost.
- **Result (2026-10-28, `pcctl list`):** none of the Kingston Fury modes has a save flag, so lighting **can't** be stored on the sticks. The GPU and ASUS board modes can. Remaining idea: the RAM controller keeps its state until power is cut, so a boot-time SYSTEM scheduled task could start the service, wait for `Loading service_startup_profile` in its log, then stop it. Before trying that, check whether sleep/hibernate resets the RAM LEDs (the service's `resume_profile` exists for that case). Until then the 31 MB service is the accepted cost.
- **Depends on / blocked by:** nothing (codec check done).

---

## T2. Headset support: HyperX Cloud III Wireless (`03f0:05b7`)

- **What:** Read battery, mute and charging status, and set sidetone and auto-off, without NGENUITY. Then uninstall NGENUITY.
- **Why:** The NGenuity2Helper process uses ~85 MB all the time just to expose a handful of headset settings.
- **Context (Step 0 result, 2026-10-28):** HeadsetControl does **not** support this model (its "HyperX Cloud 3" is the wired `03f0:089d`/`03cc`, sidetone on/off only). The protocol is already documented in **LennardKittner/HyperHeadset** (Rust, MIT), `src/devices/cloud_iii_wireless.rs`, so no USB capture is needed.
  - Packets: 62-byte output reports on **interface 3, usage page `0xFF13`**. Byte 0 = `0x66`, byte 1 = command, byte 2 = parameter. Replies start with `0x66` + the same command.
  - Get: wireless `0x82`, battery `0x89` (level in byte 4), charging `0x8A`, sidetone on `0x84`, sidetone volume `0x88`, auto-shutdown `0x85` (minutes), mute `0x86`, silent mode `0x87`.
  - Set: sidetone on `0x01`, auto-shutdown `0x02` (minutes), mute `0x03`, silent mode `0x04`, sidetone volume `0x05`.
  - **Verified on this headset** with a read-only probe: connected, battery 54%, not charging, sidetone off/0, auto-shutdown 20 min. Plain output reports worked; HaloBattery PR #53 notes some Windows dongles need a feature-report fallback, so keep one.
  - Set commands are not verified yet; test them with snapshot/restore (11A).
  Implement it as `pcctl/src/hyperx.rs` on the `Transport` trait, porting the command table (MIT: keep the attribution notice). Same tests as the mouse: scripted fake transport, with hardware tests opt-in (`PCCTL_HW=1`). If a capture is ever needed for an undocumented setting, follow S2: capture only the headset's device address, never type passwords while capturing, use the gitignored `captures/`, and delete afterwards.
- **Result (built 2026-12-22):** `pcctl headset` (battery, charging, mic mute, sidetone, auto-off), `pcctl headset sidetone <off|1-5>`, `pcctl headset auto-off <never|10|20|30>`. Code in `hyperx.rs` + `transport.rs`; 16 scripted tests and 1 opt-in hardware test (`hyperx_hardware`), all passing. Peak private memory ~0.85 MB, nothing stays running. Measured on this headset, and different from the notes above:
  - A changed setting lands after 0.5–1 s and is then echoed (`66 <set command> <value>`). Until then reads return the **old** value, so `apply` waits for the echo before reading back.
  - Unchanged or unsupported values get no answer. Accepted: auto-off 0/10/20/30, sidetone volume 0–5. That 0 means "never" is assumed, not observed.
  - The sidetone on/off command (`0x01`) does nothing here; volume 0 is off.
  - The dongle can drop a request (seen once, probably with another program asking at the same time), so reads are retried.
  - Windows now and then fails a report with error 31 (about 1 in 100 while polling); reads and writes retry it.
  - User test 2026-12-22: the mute reading follows the headset button; software mute (`0x03`) does nothing on this model. **Sidetone was not audible** at 5/5 with no app using the mic; still to test with the mic open (e.g. Sound Recorder), and against NGENUITY.
  - Not verified: whether settings survive a headset power cycle, and the headset-off and charging readings on the real device. The feature-report fallback isn't exercised by this dongle.
- **Depends on / blocked by:** the sidetone question above. Keep NGENUITY until it's answered; then uninstall it and run `pcctl headset` once more.

---

## T3. Tray icon and global hotkeys for presets

**Done 2026-12-22** (`tray/`, see PLAN.md milestone 3): opt-in, 1.7 MB private memory, battery in the tooltip. It also sets the mouse again when it wakes up (`pcctl/src/mouse.rs`), because the 8A test showed that the mouse forgets its settings.

- **What:** An optional resident mode: a tray icon showing headset battery, and global hotkeys that apply presets (e.g. Ctrl+Alt+1 = "gaming").
- **Why:** Switching presets without opening the GUI or a terminal is the daily-use convenience that the vendor tools provide.
- **Context:** Both features need a process that keeps running, which conflicts with the "apply then exit, 0 MB when closed" design. Make it opt-in and keep it small (target < 3 MB, no Slint window loaded until opened; use the `tray-icon` crate and the Win32 `RegisterHotKey`). If the 8A mouse test shows that host-mode settings revert on sleep, this process should **also** be the mouse watcher that reapplies settings on reconnect, so there is one resident process rather than two. Measure it with `scripts/measure-mem.ps1` (15A).
- **Depends on / blocked by:** result of the 8A test, the GUI milestone, and T2 for battery display.

---

## T4. Write Superlight 2 onboard profiles (HID++ `0x8100`)

- **What:** Write DPI, report rate and button settings directly into the mouse's onboard profile memory, so they survive sleep and power cycles with no running process.
- **Why:** This is the only way to get persistent mouse settings with **zero** resident memory if the 8A test shows that host-mode changes (`0x2202` DPI, `0x8061` report rate; this mouse has no `0x2201`) are lost when the mouse sleeps.
- **Context:** This is the riskiest code in the project: memory-page reads and writes, per-sector checksums, and flash wear. Required safeguards:
  1. Read and back up the full onboard profile area to a file before the first write.
  2. Provide `pcctl mouse restore-backup`.
  3. Verify after each write by reading back and comparing checksums.
  4. Never run it from automated tests (11A).
  References: Solaar and libratbag source (GPL; read them, don't copy). Mouse PID `40A9` via receiver `046d:c54d`. The device must not be in use by G HUB.
- **Depends on / blocked by:** the 8A test result (only needed if host mode is volatile **and** T3's watcher isn't wanted), plus the HID++ base module (Milestone 2).

---

## T5. Firewall rule blocking inbound TCP 6742

- **What:** Add a Windows Firewall rule that blocks inbound connections to TCP port 6742 on all profiles.
- **Why:** The OpenRGB SDK has no authentication and runs as SYSTEM (S3). Today it only listens on `127.0.0.1`, so it's not reachable from the network, but one config change (`default_host` → `0.0.0.0`) or a future default change would expose it to the LAN. The rule is a backstop.
- **Context:** Verified 2026-10-26: listener bound to `127.0.0.1` only, no firewall rules mention OpenRGB. Run in an admin terminal:
  `New-NetFirewallRule -DisplayName "Block OpenRGB SDK inbound" -Direction Inbound -Protocol TCP -LocalPort 6742 -Action Block`
  Loopback traffic isn't filtered by this rule, so `pcctl` keeps working.
- **Result:** done; rule confirmed enabled and blocking on 2026-12-22.
- **Depends on / blocked by:** nothing.

---

## T6. GitHub account and repo hardening

- **What:** Turn on 2FA for the account; on `nikechh/pc-control` enable secret scanning with push protection, Dependabot alerts, and branch protection for `main` (no force-push, no deletion).
- **Why:** The repo is public, and later CI/releases (T7) will produce binaries meant to run on this PC. A compromised account or a force-pushed `main` is a direct route to running attacker code.
- **Context:** Commits use the author email nikitakirichevskiy@gmail.com, which is public in the history (chosen deliberately). Settings live under the account's Settings → Password and authentication, and the repo's Settings → Code security / Branches.
- **Depends on / blocked by:** nothing; do before T7.

---

## T7. CI, then releases with checksums and artifact attestations

- **What:** A GitHub Actions workflow running `cargo test`, `cargo clippy` and `cargo deny check` on every push. Later, a release workflow that builds `pcctl.exe` / `pc-control.exe`, publishes SHA256 checksums, and creates GitHub artifact attestations.
- **Why:** S4 and S5. CI catches vulnerable or wrongly-licensed dependencies automatically, and attestations let you prove a downloaded binary was built from this repo by this workflow before running it.
- **Context:** Until this exists, the rule is to build from source only (S5). Verify a release with `gh attestation verify <file> --repo nikechh/pc-control`. Pin third-party actions to full commit SHAs, give workflows minimal `permissions:`, and never run release jobs on pull requests from forks.
- **Depends on / blocked by:** Milestone 1 (there must be code and a `deny.toml`), T6.

---

## T8. Keep OpenRGB and PawnIO updated and re-verify each update

- **What:** Check for OpenRGB and PawnIO updates periodically; verify every new installer before running it.
- **Why:** Both run with the highest privileges on the machine (SYSTEM service and kernel driver). OpenRGB isn't code-signed and its SDK parser accepts input from any local process, so bug fixes there are security fixes.
- **Context:** Verified 2026-10-26: OpenRGB 1.1 MSI SHA256 `A4CE48A5E1532750AD4F5248424D42F7F2C710775CEE88DB070CCDB63C549CAA` matches the official download from openrgb.org (which links to codeberg.org/OpenRGB releases; the site publishes no checksums, so compare against a fresh download from that link). PawnIO installer signed by namazso.eu, driver signed by Microsoft WHCP. For updates: download only via openrgb.org / pawnio.eu, check `Get-AuthenticodeSignature` for PawnIO, and compare OpenRGB hashes against a second official download.
- **Depends on / blocked by:** nothing; recurring.

---

## T9. Support OpenRGB SDK protocol 6

- **What:** Add protocol 6 to the `openrgb` client, alongside 3–5.
- **Why:** The installed OpenRGB 1.1 speaks protocol 6, which adds an `ACK` packet (10) for writes, `GET_ACTIVE_PROFILE` (156) and `PROFILE_LOADED` (158), and stable unique controller IDs in the packet header. Today `pcctl apply` can't confirm a profile load (it reports "OpenRGB can't confirm profile loads before SDK protocol 6"), and write confirmation relies on reading the controller back (17A).
- **Context:** Milestone 1 deliberately caps the client at protocol 5 (`codec::MAX_VERSION`), because OpenRGB's SDK documentation still marks protocol 6 as unreleased and its layout changes a lot: `mode_value` and `led_value` are removed, zones gain per-zone modes, controllers gain `display_name` and a configuration blob. Capture v6 fixtures with `cargo run -p pcctl --example capture_fixtures` after raising the version, and keep the round-trip tests byte-exact for both 5 and 6. The hardware test `loading_a_profile_through_the_sdk_changes_the_ram` confirmed that profile loads through the SDK do work today.
- **Depends on / blocked by:** nothing; nice to have before the GUI shows profile state.

---

## T10. Audio mirror: autostart without a console window

- **What:** Start `pcctl audio mirror --to MAG` at logon with no visible console window.
- **Why:** The mirror (see [PLAN-audio-mirror.md](PLAN-audio-mirror.md)) is a console program. A Startup-folder shortcut leaves a terminal window open all day, and starting it by hand each time is easy to forget.
- **Context:** Decided in the audio-mirror plan review (2026-12-22) to keep this out of the first build. Two routes:
  1. A non-elevated scheduled task at logon (S6) that runs the binary hidden. A console-subsystem exe still flashes a window, so this probably needs a `#![windows_subsystem = "windows"]` launcher or a `--background` flag that calls `FreeConsole`.
  2. Fold the mirror into the T3 tray process, so there's **one** resident process rather than two. Preferred if T3 gets built.
  The single-instance mutex (`Local\pcctl-audio-mirror`, review 4A) already prevents a duplicate when both a manual run and autostart happen. Idle mode (13A) means a resident mirror costs ≈ 0% CPU and doesn't block sleep; confirm with `powercfg /requests` after setting up autostart.
- **Result (done 2026-12-22):** neither route. T3 doesn't exist, and a logon-triggered scheduled task normally needs admin. Instead:
  - `pcctl audio autostart --to MAG [options]` writes a per-user `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value, `pc-control audio mirror`. No admin needed (S6), and it's visible and switchable in Settings → Apps → Startup. `--off` removes it; with no arguments it shows the current entry.
  - The entry runs `conhost.exe --headless "<pcctl.exe>" audio mirror … --wait --log`: conhost hosts the console program with no window (no flash either, unlike `FreeConsole`).
  - `--wait`: devices or an audio service missing at startup are waited for instead of being errors (the monitor is often asleep at sign-in). Ambiguous names and `--from` = `--to` still fail.
  - `--log`: events also go to `%LOCALAPPDATA%\pc-control\audio-mirror.log` with local timestamps; over 256 KB at startup it's moved to `audio-mirror.old.log`.
  - `pcctl audio stop` signals the named event `Local\pcctl-audio-mirror-stop` and waits up to 5 s for the mirror to release its mutex. Works for hidden and console mirrors.
  - Verified: launched exactly as the entry would with the MAG asleep → no window (window handles 0), log shows "waiting for "MAG" to appear", a second copy is refused, `audio stop` ended it cleanly. The registry write itself wasn't exercised (left for the user to turn on).
  - If T3 is ever built, the tray process can host the mirror instead, and this entry goes away.
- **Depends on / blocked by:** nothing left. User step: `powercfg /requests` in an admin terminal while the mirror is idle, to confirm it doesn't block sleep.

---

## T11. Audio mirror: per-output delay (`--delay-ms`)

- **What:** Add a fixed delay to the mirrored output so the HyperX and the MAG play in sync.
- **Why:** Each output has its own delay (wireless headset link, NVIDIA HDMI/DP audio, plus about 50 ms in the mirror itself). For two separate listeners that doesn't matter, but one person hearing both, or speakers plus headset in one room, would hear an echo.
- **Context:** Out of scope in the 2026-12-22 review because the use case is two listeners. The mirror can only *add* delay to the MAG side. If the MAG is already later than the HyperX, the only fix is delaying the source, which needs a different design (capture → delay → render to both outputs). Start by measuring the real offset: play a click, record both outputs with one microphone, compare. Implement as a larger target fill in `drift.rs`, so it's one parameter and the drift tests cover it.
- **Result (done 2026-12-22):** `pcctl audio mirror --to MAG --delay-ms <0-2000>` (also accepted by `audio autostart`). The delay is added to the pump's target fill **and** its maximum, so overflow headroom stays the same. Tests: priming waits for target + delay, a 2 s delay doesn't overflow at 2 s, drift is still followed with a delay, and the option reaches the pump through the state machine. Not done: measuring the real acoustic offset between the outputs, which needs one microphone hearing both; tune by ear instead (raise until the echo collapses). If the MAG turns out to be the *later* output, this can't help (see Context).
- **Depends on / blocked by:** nothing left.

---

## T12. Audio mirror: per-output gain

- **What:** A `--gain <dB>` option (or following the target's own volume only) if the mirrored level turns out to depend on the HyperX volume.
- **Why:** If WASAPI loopback captures the HyperX mix *after* its volume slider, turning the headset down also turns the MAG listener down, and the two people can't set their volumes independently.
- **Context:** This is open question 1 in [PLAN-audio-mirror.md](PLAN-audio-mirror.md), to be answered during the build. If loopback is taken *before* the endpoint volume (common for devices with hardware volume), nothing is needed: the MAG listener uses the MAG endpoint's own Windows volume. If it's after, apply a gain in the copy step (a multiply on float samples, with clipping protection) or compensate with `IAudioEndpointVolume` on the source.
- **Result (closed, not needed, 2026-12-22):** loopback is taken **before** the HyperX volume. Evidence: with the HyperX endpoint at 58% (−8.2 dB, read with `IAudioEndpointVolume`, not changed), the hardware round trip received the 0.05-amplitude tone at 0.0354 RMS, exactly 0.05/√2, so no attenuation. The MAG listener sets their level with the MAG's own Windows volume (or the monitor's OSD), independently of the headset. Reopen only if the source becomes a device that applies volume in software before the loopback tap (re-run the round trip with that device's volume below 100% and compare the level).
- **Depends on / blocked by:** nothing.

---

## T13. Audio mirror: verify exclusive-mode detection on the HyperX itself

- **What:** Confirm that while an app holds the HyperX in exclusive mode, the mirror reports "… is in exclusive mode (a game?)" instead of sitting silently in Idle.
- **Why:** The detection relies on the source's peak meter still showing a level while loopback delivers nothing. That's device-dependent; it was verified only on the motherboard's Digital Output (exit review 12A, 2026-12-22), because testing on the HyperX would have interrupted the user's audio.
- **Context:** With the HyperX as default and `pcctl audio mirror --to MAG --verbose` running, start something that takes exclusive mode (e.g. a game with exclusive audio, or `Sound settings → device → Advanced → Allow applications to take exclusive control` plus an exclusive-mode player). Expected: a `paused: … exclusive mode` line within ~2 s, and mirroring resumes after the app exits. If the meter reads 0 during exclusive use, the mirror will instead show `idle`, and the message logic in `mirror.rs` (`NO_PACKETS` + `peak`) needs another signal (e.g. `IAudioSessionManager2` showing a foreign active session while loopback is empty).
- **Depends on / blocked by:** nothing; needs ~5 minutes when the headset isn't in use.
