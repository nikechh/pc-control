# UI research: how existing control tools present what pc-control does

Written 2026-12-22, before any UI is built. It feeds the constructor artifact, where the
user picks a variant per slot; each variant there points at a pattern ID below.

**Verdicts:** **adopt** = take as is · **adapt** = take the idea, change the form ·
**skip** = don't · **own** = our idea, no direct model.

**Evidence marks**, because the sources are uneven:
- **[S]** read in a source listed at the end (some only as a search excerpt)
- **[M]** measured on this PC, 2026-12-22
- **[K]** general knowledge of the product, *not* checked against a source this time

## What it comes to
1. **Daily use is two actions:** switch a preset, turn the mirror on or off. Both should be one
   click from wherever the UI opens. Everything else is setup.
2. **Staying resident costs more than the window shape.** Flyout, compact or full window
   differ by 1–3 MB of pixel buffer. The rendering engine and whether a process stays
   alive decide the rest.
3. **Slint with the software renderer still fits** the < 25 MB budget in PLAN.md on the
   evidence found, but nobody has measured it on Windows for this app. Measure a hello-world
   window before committing to it.
4. **Say the state in words.** Vendor tools tend to hide failure behind a spinner or a missing device.
   `pcctl` already has precise messages; the UI should show them where the problem is.
5. **No accounts, stores, effect galleries or driver-style virtual devices.**

## Footprint

### Measured on this PC [M]
Sum over each tool's processes. Working sets count shared pages once per process, so sums
run high; private memory is the fairer column. One snapshot, not an average.

| Tool | Processes | Working set | Private |
|---|---|---|---|
| **pcctl**, audio mirror running | 1 | 11.8 MB | 2.0 MB |
| **OpenRGB** service | 1 | 23.4 MB | 9.5 MB |
| HyperX NGENUITY helper (no window open) | 1 | 93.7 MB | 51.0 MB |
| Logitech G HUB agent + tray + updater (no window open) | 3 | 243.9 MB | 251.8 MB |
| WebView2 processes (all apps using it) | 6 | 384.8 MB | 190.2 MB |
| MSI services, almost all `MSI.CentralServer` | 3 | 2348.7 MB | 2334.6 MB |

`MSI.CentralServer` at 2.3 GB looks like a leak rather than normal use, but one snapshot can't
prove it. It isn't part of this project; worth a look by the user.

### UI engines
No source compared these on Windows, so the last column is an **estimate** for pc-control.

| Engine | What the sources measured [S] | Estimate, UI open |
|---|---|---|
| Win32 (hand-written) | not covered | ~12 MB |
| **Slint, software renderer** | 13.5 MiB (hello world, Linux, PSS); ~30 MB (real app, Linux, RSS) | ~20–25 MB; budget < 25 |
| egui on the GPU | 98.3 MiB (hello world, Linux, PSS, software GPU driver); ~135 MB (same real app) | ~100 MB |
| Tauri / WebView2 | 309–739 MB peak (load tests, macOS, helpers included) | ~200 MB |
| Electron | 260 MiB (hello world, Linux); 444–644 MB peak (macOS load tests) | excluded by the user |

- The sources use different systems and metrics; compare within a source, not across.
- In the macOS load tests Slint (106–133 MB) and egui (142–157 MB) are much closer. The big gap
  on Linux comes from the GPU driver stack that egui's default backends load.
- PLAN.md already rules out Tauri/webview. It's listed only so the cost is visible.
- Slint 1.17 (June 2026) added `SystemTrayIcon`: it uses `Shell_NotifyIcon` on Windows, reports
  left-clicks, and can run with no window. That may remove the need for the `tray-icon` crate in T3.
  The docs page read was marked as the *next* version, so check the pinned release.

## Lighting and peripherals

### OpenRGB GUI
Full Qt window. **Navigation:** a Devices tab with a device list; plugins add tabs [S]. **Device
view:** click a device to see its modes; Ctrl+click several to set them together, then Apply [S].
**Picker:** color wheel with RGB/HSV fields and hex [K]. **Profiles:** saved by name; hold
mode, color and speed per device [S]. **Tray:** `--startminimized` starts in the tray [S].
**Status:** missing devices are explained in the docs, not the app [S]. **Footprint:** the service
is 23.4 MB here [M]; the GUI wasn't measured.

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| OR1 | Device list → that device's modes, zones and color | adapt | Complete, but three devices don't need a list |
| OR2 | Apply button after choosing | adapt | Good for slow or unverified writes; live is nicer (13A allows ~20/s) |
| OR3 | Wheel + number fields + hex | adapt | Keep wheel and hex, drop the six number fields |
| OR4 | Named profiles as the unit of switching | adopt | Our presets already point at them (1A) |

### SignalRGB
Full window with a left menu: Discover, Shop, Library, Lighting, Devices, Cooling, Macros,
Monitoring, Settings; an effect player along the bottom [S]. Devices that need setup are listed first [S].
A layout canvas places devices so effects flow across them [S]. Closing goes to the tray [S].
**Footprint:** users report 350–400 MB, some far more [S, forum posts].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| SR1 | Picture of the setup where lights are shown in place | adapt | A fixed drawing of this PC; no draggable canvas |
| SR2 | Devices needing attention come first | adopt | Cheap and useful |
| SR3 | Store and effect discovery in the main menu | skip | Nothing to sell or browse |
| SR4 | Always-visible player bar | adapt | Becomes a one-line status bar |

### Logitech G HUB
**Home** shows a carousel of devices with the active profile in a banner on top [S]. A device opens to its own
tabs: Sensitivity (DPI), Assignments, LIGHTSYNC… [S]. **Picker:** wheel + brightness + saved swatches [S].
**Profiles** switch by themselves per game [S]. **Status:** the FAQ describes hanging on the
logo when the background service stalls [S]. **Footprint:** 252 MB private with no window open [M].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| GH1 | Home = one card per device | adopt | Matches how the user thinks: RAM, GPU, board, mouse, headset |
| GH2 | Active profile always visible at the top | adopt | Answers "what's on now?" |
| GH3 | Wheel + brightness + swatches you can save | adopt | The best picker of the set |
| GH4 | DPI as a track with several stages | adapt | Useful only once onboard profiles exist (T4) |
| GH5 | Automatic profile per game | skip | Needs a watcher process all day |
| GH6 | Endless loading logo when the service is down | skip | The example of what not to do |

### HyperX NGENUITY
Microsoft Store app; EQ, mic gain, sidetone and sound presets, battery level [S]. Layout: devices
on the left, tabs per device [K]. **Footprint:** the helper alone is 51 MB private [M].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| NG1 | Battery percentage beside the headset name | adopt | The one thing worth a glance (needs T2) |
| NG2 | Separate resident helper per brand | skip | One process at most |

### Razer Synapse 4
Dashboard of devices, then a tabbed page per device; quieter colors than version 3 [S]. Lighting
(Chroma) is a separate app [S]. Razer claims up to 30% faster than Synapse 3 [S]; no memory figures found.

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| RZ1 | Tabs across the top | adapt | Four or five sections fit in one row |
| RZ2 | Lighting split into another app | skip | One tool is the point |

### MSI Center
Modules are installed one by one from Feature Sets; Mystic Light handles lighting [S]. "User Scenario" picks
one mode for the whole PC (Silent, Customize…) [S]. **Footprint:** see the table above [M].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| MC1 | One scenario switch for the whole PC | adopt | This is our preset |
| MC2 | Installable modules | skip | Four features |

### ASUS Armoury Crate
Dashboard with tiles, left icon rail, Aura Sync page to choose which devices follow one effect [K].
Reviewers complain about its size and many background processes [S].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| AC1 | Narrow icon rail | adapt | Saves width in a full window; needs labels |
| AC2 | "Sync all devices" switch | adopt | An "All" target next to RAM / GPU / Board |

## Audio

### SteelSeries GG / Sonar
Mixer window with a channel each for Game, Chat, Media, Aux and Mic; Streamer Mode adds a second mix; apps are
dragged onto channels [S]. Every channel is a virtual device in Windows [S]. No memory figures found.

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| SG1 | Output picker right on the channel | adopt | The target belongs next to the switch |
| SG2 | Channel strips with level meters | adapt | Two strips (HyperX, MAG) make "is it playing there?" visible |
| SG3 | Virtual audio devices | skip | We never install a driver |

### Voicemeeter
One dense mixer window: inputs, buses A/B, a device menu behind the A1 button top right [S].
Needs a driver, admin rights and a reboot [S]. Min. spec says 512 MB RAM [S]; PLAN puts it at ~20–30 MB resident.

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| VM1 | Signal path you can see (input → output) | adapt | One line: HyperX → MAG |
| VM2 | Everything on one dense panel | skip | Hard to read for two devices |

### EarTrumpet
Tray icon → flyout with sliders grouped under each output; full mixer window and context menu as
extras; hotkeys; follows Windows theme and accent [S].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| ER1 | Left-click the tray icon → flyout, right-click → menu | adopt | Also Microsoft's guidance |
| ER2 | Live level while audio plays | adapt | The mirror already reads a peak meter (~10×/s) |
| ER3 | Follow the Windows theme and accent | adopt | Looks at home, no setting needed |

### Windows 11 Quick Settings
Flyout in the bottom-right corner; toggle tiles, sliders, and an arrow that slides to a detail page
with a back button [K]. Win+Ctrl+V opens the sound page with outputs, spatial sound and app volumes [S].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| QS1 | Toggle tile + arrow to a detail page | adopt | Fits a narrow flyout; no menu needed |
| QS2 | Output list with the current one highlighted | adopt | Target picker people already know |
| QS3 | No live level per app | skip | Reviewers miss it from Windows 10 |

## General

### PowerToys
Settings window with a searchable left menu and a dashboard of on/off switches; a Quick Access flyout
from the tray toggles tools without opening Settings [S; dashboard details K]. Update errors show as a status
surface in the page [S].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| PT1 | Small flyout for daily use, full window for setup | adapt | Good split; two UIs to build |
| PT2 | Labelled left menu | adapt | Clear, but heavy for five sections |
| PT3 | Status message in the page with its action | adopt | Our errors come with a fix |
| PT4 | Command palette | skip | `pcctl` is already the keyboard interface |

### FanControl
One window of control cards; each card has a curve menu and a manual switch [S]. Multiple saved profiles [S];
tray icons can show values, and the tray menu lists configurations [S, changelogs].
Its FAQ explains missing cards [S].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| FC1 | One screen of cards, no navigation | adopt | We have five cards |
| FC2 | Switch configurations from the tray menu | adopt | Preset switch without drawing a window |

### Stream Deck
Grid of tiles; drag actions from a list onto it; profiles, pages and folders; can switch
profile with the foreground app [S].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| SD1 | Big tiles, one press each | adapt | Presets as tiles, with the colors they set |
| SD2 | Drag-and-drop editor | skip | Presets are small TOML files |

### Microsoft guidance for tray icons
Left-click shows something useful, a flyout closes on an outside click and sits near the icon, status is an
overlay in the icon's bottom-right corner, no flashing [S; written for Windows 7].

| ID | Pattern | Verdict | Why |
|---|---|---|---|
| MS1 | Status overlay on the tray icon | adopt | "Waiting" is visible without opening anything |

## Our own patterns
| ID | Pattern | Why |
|---|---|---|
| PC1 | Exact reason in a sentence ("waiting for "MAG" to appear") | `pcctl` already produces it |
| PC2 | Per-device result after applying a preset: ok / skipped / unverified / failed | Same words as `report.rs`; writes have no acknowledgement (17A) |
| PC3 | Hotkey strip in the middle of the screen, gone after one action | Fastest preset switch |
| PC4 | Accent follows the current lighting color | Ties the UI to the hardware; needs a contrast guard |
| PC5 | Copy the fix command instead of elevating | Our binaries never run elevated (S6) |
| PC6 | One resident process: tray icon hosts the mirror, the window is a separate program that exits | T3/T10; closing the window frees its memory |

## Constraints the UI has to respect
- **Not built yet:** mouse (milestone 2, after the 8A spike), tray and hotkeys (T3). Headset support (T2) is in progress.
- Mirror target and delay are read at start, so changing them restarts the mirror.
- RAM lighting can't be stored on the sticks; the GPU and the board can (T1).
- `pcctl set` colors a whole device; the CLI has no per-zone command yet.
- A profile load can't be confirmed before SDK protocol 6 (T9): it can end as `unverified`.
- The MAG drops its audio endpoint in standby, so "waiting" is normal, not an error.

## Gaps
Pages for Armoury Crate, MSI Center, NGENUITY, Sonar and Synapse's support site were blocked or unreadable, so those
sections rest on search excerpts and **[K]**. None of the tools were installed or opened for this; the
memory figures are for what was already running.

## Sources
- Engines: [15-framework memory benchmark](https://zenn.dev/mizugeeks/articles/1019cf2353d343?locale=en) ·
  [egui → Slint, 135 → 30 MB](https://trystan-sarrade.com/article/rust-gui-135mb-to-30mb-egui-to-slint/) ·
  [hello-world figures](https://news.ycombinator.com/item?id=50597912) ·
  [Slint SystemTrayIcon](https://docs.slint.dev/latest/docs/slint/reference/window/systemtrayicon/) ·
  [Slint 1.17](https://slint.dev/blog/slint-1.17-released)
- OpenRGB: [FAQ](https://openrgb-wiki.readthedocs.io/en/latest/Frequently-Asked-Questions/) ·
  [setup guide](https://gamerhardware.org/openrgb-setup-guide/)
- SignalRGB: [navigation](https://docs.signalrgb.com/quick-start/understanding-the-dashboard/) ·
  [layouts](https://docs.signalrgb.com/guides/device-configuration/how-to-create-a-layout/) ·
  [memory](https://docs.signalrgb.com/troubleshooting/common-issues/memory-leaks/) ·
  [forum report](https://forum.signalrgb.com/t/signal-rgb-taking-up-a-ton-of-ram/4356)
- G HUB: [FAQ](https://support.logi.com/hc/articles/4461144061975-Logitech-G-HUB-FAQs) ·
  Synapse 4: [launch article](https://windowscentral.com/software-apps/razer-synapse-4-launch)
- NGENUITY: [HP overview](https://www.hp.com/us-en/shop/tech-takes/hyperx-ngenuity-software) ·
  [Cloud III Wireless review](https://www.hp.com/us-en/shop/tech-takes/hyperx-cloud-iii-wireless-gaming-headset-review)
- MSI Center: [introduction](https://us.msi.com/support/technical_details/MB_SW_MSI_Center) ·
  Armoury Crate: [alternatives review](https://www.notebookcheck.net/Unbloated-G-Helper-The-best-open-source-alternative-to-Asus-Armoury-Crate-Part-2.1213486.0.html)
- Sonar: [product page](https://steelseries.com/en-ee/gg/sonar-for-streamers) ·
  [virtual devices](https://support.steelseries.com/hc/en-us/articles/16955010049933-Why-do-I-have-so-many-Virtual-devices-in-Windows) ·
  Voicemeeter: [product page](https://vb-audio.com/Voicemeeter/)
- EarTrumpet: [README](https://github.com/File-New-Project/EarTrumpet) ·
  Windows mixer: [guide](https://www.ghacks.net/windows-11-volume-mixer/)
- PowerToys: [general settings](https://learn.microsoft.com/en-us/windows/powertoys/general) ·
  FanControl: [docs](https://getfancontrol.com/docs/), [releases](https://github.com/Rem0o/FanControl.Releases) ·
  Stream Deck: [app page](https://www.elgato.com/ww/en/s/stream-deck-app), [profiles](https://docs.elgato.com/en/stream-deck/profiles/what-are-profiles)
- Tray icons: [Microsoft notification area guide](https://learn.microsoft.com/en-us/windows/win32/uxguide/winenv-notification)
