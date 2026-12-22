# pc-control: audio mirror plan

Play the same sound on two outputs at once: the **HyperX Cloud III Wireless** headset
and headphones plugged into the **MAG 274QRFW** monitor (HDMI/DP audio via NVIDIA).
Windows can only send sound to one output at a time. This adds the second output to
`pcctl` instead of installing Voicemeeter (~20–30 MB resident) or running SteelSeries GG.

Written and reviewed 2026-12-22 (BIG CHANGE review, full scope kept). Decision numbers
(1A … 15A) refer to that review. Follows the rules in [PLAN.md](PLAN.md): low memory,
no async runtime, permissive licenses, S4/S6. Deferred work is in [TODOS.md](TODOS.md) T10–T12.

## Verified environment (2026-12-22)
Render endpoints present (`Get-PnpDevice -Class AudioEndpoint`):
- `Headphones (HyperX Cloud III Wireless)`: USB, usually the Windows default
- `MAG 274QRFW (NVIDIA High Definition Audio)`: monitor; the user's headphones are in its jack
- `S22D390 (NVIDIA High Definition Audio)`, `Digital Output (High Definition Audio Device)`
- `SteelSeries Sonar Virtual Audio Device` is installed but GG isn't running

## Goal and non-goals
**Goal:** `pcctl audio mirror --to MAG` copies everything playing on the default output
(the HyperX) to the MAG until stopped. Budget: under 1% of one core while audio plays,
about 0% when silent, it must never block sleep (13A), and memory as low as Windows
audio allows. The original "< 5 MB working set" guess was wrong: COM and the audio
stack's shared DLLs alone are ~9 MB of working set. Private memory is the number we
control (see Results).

**Non-goals:**
- Exact sync between the two outputs. Each one adds its own delay (wireless link,
  HDMI audio). This is for two listeners, not one person wearing both (TODOS T11).
- Separate mixes per app (Windows' per-app output setting already does that).
- A virtual audio driver. We never install a kernel driver.
- Per-output gain (TODOS T12; closed as not needed: loopback is taken before the
  HyperX volume).

## CLI
```
pcctl audio list                         Output devices; marks the default
pcctl audio mirror --to <name> [--from <name>] [--delay-ms N] [--wait] [--log] [--verbose]
                                         Copy <from> (default: the default output)
                                         to <name> until Ctrl+C or `pcctl audio stop`
pcctl audio stop                         Stop a running mirror, including a hidden one
pcctl audio autostart [--to <name> [options] | --off]
                                         Show, set or remove the sign-in entry (T10); setting
                                         it also starts the hidden mirror now (exit review 2A)
```
- `<name>` is a case-insensitive substring of the device's friendly name, e.g. `MAG`.
  An exact name wins over substring matches. No match, or more than one, is an error that
  lists the candidates. "No match" is an error at startup only (unless `--wait`); later
  the device is waited for (a monitor in standby drops its endpoint).
- `--delay-ms` (T11), `--wait`, `--log` and `audio stop`/`autostart` (T10) were added
  after the review, from the TODOs; see TODOS.md for their design.
- `--from` and `--to` naming the same device is refused at startup.
- Argument parsing is `audio::MirrorOpts::parse` in the library, unit-tested (11A).
- Only one mirror runs at a time: a named mutex `Local\pcctl-audio-mirror`; a second copy
  exits with "already running" (4A).
- Ctrl+C, Ctrl+Break, closing the console, sign-out or shutdown: `SetConsoleCtrlHandler`
  sets an atomic flag; for close, sign-out and shutdown the handler then waits (≤ 2 s) for
  the loop to finish, since Windows ends the process when it returns (exit review 3A). The loop
  exits within 100 ms, streams are released. Exit code 0 when stopped, 1 on error.

## How it works
```
            ┌─ default output (HyperX) ────────────────────────┐
apps ─► Windows mixer ─┬─► HyperX endpoint (normal playback)   │
                       └─► WASAPI loopback capture ──┐          │
                                                     ▼          │
                  pcctl main thread: Pump (ring + drift control)
                                                     │
                                                     ▼
                        WASAPI shared-mode render ──► MAG 274QRFW endpoint
```
WASAPI has a loopback mode: a *capture* client opened on a *render* endpoint receives
exactly the mix being played there. We render that into a second shared-mode client on
the target device. Both are shared mode, so other apps keep working normally.

### Formats
- Capture in the source's mix format (`GetMixFormat`, normally 32-bit float, 48 kHz).
- Open the render client **in the same format** with
  `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`, so
  Windows does any resampling or channel remapping. We write no DSP code.
- Everything in the ring is whole frames (`nBlockAlign` bytes), so any channel count
  works, including HyperX virtual 7.1 (7A).

### Threading and timing
- One thread (the main thread): COM MTA, registered with MMCSS "Pro Audio".
- The **render** client is event-driven. The thread waits on its event with a **100 ms
  timeout** (2A), so the stop flag and the timers below are checked at least 10×/s even
  when a device stops sending events.
- Each wakeup drains every captured packet into the ring (polled, not event-driven:
  loopback produces no packets while nothing plays), then fills the render buffer's free
  space from the ring.
- Render buffer 20 ms, target ring fill 30 ms: about 50 ms added delay on the MAG.
- Buffers are allocated once per stream open (ring = 200 ms, plus one frame for padding).
  The `AudioIo` trait copies into and out of the caller's `Pump`; nothing allocates in the
  loop (14A).

### Captured packets (7A)
- `AUDCLNT_BUFFERFLAGS_SILENT`: the data pointer is not read; zeros are pushed instead.
- `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`: counted as a glitch, except on the first
  packet after a stream opens (Windows always sets it there).

### Clock drift
The HyperX and the NVIDIA HDMI device run on separate clocks. 100 ppm is about 5 frames/s
at 48 kHz, so the ring slowly fills or drains.
- `drift.rs` holds the pure `Pump` (ring + controller, no Windows types). Before each
  render it updates a moving average of the ring fill (about a 0.5 s window) and decides
  `Keep`, `DropOne` (skip one frame) or `PadOne` (repeat the last frame, never zeros).
- At most one correction per wakeup (≤ 100/s, enough for 2000 ppm), and only while the
  average is outside target ±10 ms.
- Priming: after a stream opens or the ring runs dry, the pump outputs silence until the
  fill reaches the target, then plays.
- Overflow (> 200 ms): drop the oldest audio down to the target; counted as a glitch.
- Underrun while playing: the rest of the buffer is silence, the pump re-primes; counted
  as an underrun (normal when playback stops), not a glitch.
- Counters (glitches, corrections, underruns) print when the mirror stops; `--verbose`
  also prints them every 10 s.

### States
```
               ┌──────────────── stop flag (any state) ─────────────► Stopped (exit 0)
               │                 fatal error (any state) ───────────► Error   (exit 1)
               │
  start ─► Connect: resolve source + target, open both streams
               │  ok                     │ source == target (1A)  │ not found / recoverable error
               ▼                         ▼                        ▼
            Running ◄────────────── Waiting(reason) ◄─────────────┘
            │  │  │   retry Connect after 2 s (30 s for unexpected errors);
            │  │  │   one message per reason change
            │  │  └─ no packets 2 s but source peak > 0 ─► Waiting(source in exclusive mode)
            │  ├──── render made no progress for 2 s (2A) ─► Waiting(target stalled)
            │  ├──── recoverable error (6A) ─► reset COM objects ─► Waiting(reason)
            │  ├──── unexpected error: with --wait ─► reset ─► Waiting(30 s); else ─► Error
            │  ├──── default output changed (2 s poll, 3A) ─► Connect
            │  └──── no audible packets for 5 s (13A) ─► Idle (streams released)
            │
           Idle: poll the source peak meter every 100 ms
                 peak > 0 ─► Connect │ default output changed ─► Connect
```
The same diagram goes in a comment at the top of `audio/mirror.rs`.

**Idle mode (13A):** an open audio stream registers a power request that blocks automatic
sleep, and shared-mode events wake the thread ~100×/s. After 5 s with no audible packet,
both streams are released and the source's `IAudioMeterInformation` peak is polled at
10 Hz. When it goes above 0, the streams reopen; about 100–150 ms at the start of the new
playback is missed on the MAG.

**Exclusive-mode source (critical gap from the review):** if a game opens the HyperX in
exclusive mode, loopback delivers nothing. If the meter still shows a level, the mirror
goes to Waiting with "HyperX is in exclusive mode (a game?)". Whether the meter reports
a level during exclusive mode is device-dependent; verify on the HyperX.

### Errors (6A)
`classify(HRESULT)` is one table in `audio.rs`, unit-tested:

| HRESULT | Meaning | Handling |
|---|---|---|
| `AUDCLNT_E_DEVICE_INVALIDATED`, `AUDCLNT_E_RESOURCES_INVALIDATED`, `HRESULT_FROM_WIN32(ERROR_NOT_FOUND / FILE_NOT_FOUND)` | device removed or changed | Waiting |
| `AUDCLNT_E_DEVICE_IN_USE` | another app has it in exclusive mode | Waiting |
| `AUDCLNT_E_SERVICE_NOT_RUNNING`, `AUDCLNT_E_ENDPOINT_CREATE_FAILED`, `RPC_E_DISCONNECTED`, `RPC_S_SERVER_UNAVAILABLE` | Windows Audio restarting | rebuild from the enumerator up, Waiting |
| anything else (e.g. `AUDCLNT_E_UNSUPPORTED_FORMAT`, `E_ACCESSDENIED`) | a real bug or unsupported setup | clear error, exit 1; with `--wait` (autostart) logged and retried every 30 s instead, so a hidden mirror never quietly stops (exit review 1A) |

## Code layout (5A)
```
pcctl/src/
├── audio.rs            pub API, MirrorOpts::parse, match_device, classify, Error, events
├── audio/
│   ├── drift.rs        pure Pump: ring + drift controller + counters
│   ├── log.rs          console + rotating log file (exit review 6A)
│   ├── mirror.rs       the state machine above, generic over the AudioIo trait
│   └── wasapi.rs       the only unsafe code: COM, endpoints, streams, meter, mutex,
│                       stop event, HKCU registry values, working-set trim,
│                       Ctrl+C handler; implements AudioIo
└── main.rs             `audio list / mirror / stop / autostart` dispatch
```
`AudioIo` (9A) is the seam, like the mouse `Transport` (10A): `now`, `endpoints`,
`default_id`, `open`, `close`, `reset`, `wait`, `read_into(&mut Pump)`,
`write_from(&mut Pump)`, `peak`. The tests drive it with a scripted fake on a fake clock.

## Dependency
- **`windows` 0.101** (Microsoft, MIT OR Apache-2.0), Windows-only target dependency,
  features limited to what the code calls.
- Alternatives rejected: `cpal` (bigger API surface; loopback is a side feature),
  `wasapi` 0.28 (a layer over `windows`; we'd still need its types).
- `cargo deny check` after adding it (S4).
- It raises the workspace's minimum Rust version to 1.85 (the crate's own `rust-version`).
- Its imports would make every `pcctl` command load ole32, combase, oleaut32, propsys and
  avrt at startup. `pcctl/build.rs` delay-loads them, so lighting commands are unchanged
  (see Results).

## Testing
```
pcctl audio list ──► enumerate ──► print, default marked            HW test
pcctl audio mirror --to X [--from Y] [--verbose]
  │ MirrorOpts::parse                                                unit (11A)
  ├─ single-instance mutex                                           unit (12A)
  ├─ match_device: exact / substring / case / none / ambiguous       unit
  ├─ classify(HRESULT) table                                         unit (6A)
  ├─ state machine: every arrow in "States"                          fake AudioIo (9A)
  └─ Pump: SILENT, DISCONTINUITY, frames, priming, drift, overflow   unit (7A)
end to end: 1 kHz tone into the source arrives on the target         HW round trip (10A)
  └─ goes Idle; our session on the target no longer Active           HW round trip (exit 11A)
source held in exclusive mode → "exclusive mode" message             HW (exit 12A)
the real binary: Ctrl+Break → exit 0 + "stopped"                     HW CLI (exit 10A)
  hidden (conhost --headless) → 2nd copy refused → audio stop → log  HW CLI (exit 10A)
--wait: unexpected error retried after 30 s                          fake (exit 1A)
meter read ≤ 1 per 100 ms before Idle                                fake (exit 13A)
log: append, rotation, unwritable folder                             unit (exit 6A)
registry value set/get/remove (scratch key, never the Run key)       unit (exit 7A)
autostart args ⇄ parse; exe path read back from the command         unit (exit 2A)
```
Hardware tests take `PCCTL_AUDIO_SOURCE` (where the tone plays; default: the default
output) and `PCCTL_AUDIO_SPARE` (an output with nothing plugged in; default `Digital`), so
they can run while someone listens on the default output (exit review 9A).
- **Hardware (`#[ignore]` + `PCCTL_HW=1`):** the round trip plays a quiet 1 kHz tone on the
  default output while the mirror runs, records the target's own loopback, and checks the
  level and the zero-crossing rate (≈ 2000/s), plus 0 glitches. Target from
  `PCCTL_AUDIO_TARGET` (default `MAG`).
- **Manual checklist** (checked off below when done):
  1. Music on HyperX → audible on MAG headphones.
  2. Headset turned off and on mid-play → resumes by itself.
  3. Default output switched → follows it; switched to the MAG → pauses (1A).
  4. 1 h run → no audible clicks, glitch counter 0.
  5. Ctrl+C → exits cleanly, HyperX unaffected.
  6. Silent for 5 s → Idle; `powercfg /requests` shows no pcctl audio stream (13A).
- **Memory/CPU:** `scripts/measure-mem.ps1` now also prints average CPU (15A).

## Failure modes
| Path | Failure | Test | Handling | Visible |
|---|---|---|---|---|
| parse | `--to` missing, repeated flag | unit | error | message, exit 1 |
| resolve | name matches 0 or >1 devices | unit | lists candidates | message, exit 1 |
| instance | started twice | unit | mutex | "already running" |
| state | MAG becomes the default on wake | fake | Waiting (1A) | message |
| state | monitor standby stops events | fake | 2 s stall → Waiting (2A) | "waiting for …" |
| state | audio service restarts | unit + fake | rebuild, Waiting (6A) | message |
| state | game opens the MAG in exclusive mode | unit + fake | Waiting (6A) | message |
| state | game opens the HyperX in exclusive mode | fake + HW on a spare output (T13: the HyperX itself) | meter check → Waiting | message |
| pump | SILENT packet | unit | zeros | none needed |
| pump | clock drift over 1 h | unit | single-frame corrections | counters |
| idle | open streams block sleep | fake + HW session check (exit 11A) | Idle (13A) | none needed |
| end to end | MAG gets silence or garbage | HW round trip | n/a | test fails |
| hidden mirror | an error nobody anticipated | fake | `--wait`: retried every 30 s (exit 1A) | log line |
| autostart | pcctl.exe moved or deleted | unit (path readback) | `audio autostart` warns (exit 2A) | warning |
| sign-out | process ended mid-loop | none (needs a sign-out) | handler waits ≤ 2 s (exit 3A) | "stopped" logged |
| log | console closed, disk full | unit | best-effort writes (exit 6A) | none needed |

## Security
- Captures only audio already playing on the user's own output. No audio is written to
  disk or sent anywhere. Never runs elevated (S6). No drivers or services.
- Writes only when asked (T10): `audio autostart` sets one per-user `HKCU\…\Run` value
  (`--off` deletes it), and `--log` appends state changes (no audio) to
  `%LOCALAPPDATA%\pc-control\audio-mirror.log`, capped at ~512 KB with one rotation.
- `Local\pcctl-audio-mirror-stop` can be signalled by any process in the same session; the
  worst it can do is stop the mirror, which is the user's own program.

## Open questions (answer during the build)
1. Does loopback capture come before or after the HyperX volume slider? (TODOS T12)
   **Before** (see Results).
2. What are the real mix formats of the HyperX and the MAG?
3. Does the HyperX peak meter report a level while a game holds it in exclusive mode?

## Steps
1. Add the `windows` dependency; `cargo deny check`; record the binary size change.
2. `drift.rs` and its tests.
3. `audio.rs` (parse, match, classify) and tests.
4. `mirror.rs` state machine with the fake `AudioIo` and tests.
5. `wasapi.rs`, `pcctl audio list` / `mirror`; prove HyperX → MAG by ear.
6. Hardware round trip, memory/CPU measurement, manual checklist, clippy `-D warnings`.
7. Update PLAN.md (goals, layout, data flow, milestones) and `main.rs` usage (8A), commit.

## Results (2026-12-22)
Steps 1–6 done, except the parts that need the MAG awake or an admin terminal (marked below).

**Tests:** 13 unit (`audio.rs`) + 2 (`wasapi.rs`: HRESULT table vs the `windows` crate,
single-instance mutex) + 12 pump tests (including simulated hours at ±100 and ±1000 ppm,
8-channel frames, no buffer growth) + 15 state-machine tests on the fake `AudioIo` + 2
opt-in hardware tests. All pass; clippy `-D warnings` clean; `cargo deny check` ok.
Two deliberate breaks (removing the 1A guard; never going idle) were each caught by
the matching test.

**Hardware round trip (10A):** run against `Digital Output` (motherboard S/PDIF; loopback
works with nothing plugged in) because the MAG was asleep. A 1 kHz tone at amplitude 0.05
arrived at 0.0354 RMS (= 0.05/√2, bit-exact level) and 2000 zero crossings/s, with 0
glitches, 0 corrections, 0 underruns. Re-run against the MAG once it's awake:
`$env:PCCTL_HW = "1"; cargo test -p pcctl --test audio_hardware -- --ignored --test-threads=1`.

**Memory / CPU** (release build, `scripts/measure-mem.ps1`, mirroring to Digital Output):

| Run | Peak working set | Private | CPU (% of one core) |
|---|---|---|---|
| `pcctl audio mirror`, silent 60 s (Idle after 5 s) | 10.97 MB | 1.95 MB | 0.21% (includes startup) |
| `pcctl audio mirror`, playing 30 s | 10.92 MB | 1.86 MB | 0.62% |
| `pcctl audio list` | 10.81 MB | 1.48 MB | n/a |
| `pcctl profiles` (lighting) before this change | 5.53 MB | 0.86 MB | n/a |
| `pcctl profiles` after, with delay-loading | 5.53 MB | 0.86 MB | n/a |
| `pcctl profiles` after, without delay-loading | 8.07 MB | 1.32 MB | n/a |

Release `pcctl.exe`: 374 KB → 441 KB. For comparison, Voicemeeter is ~20–30 MB resident.

**Open questions:**
1. Volume (T12): answered. The HyperX endpoint was at 58% (−8.2 dB) during the round
   trip, and the tone still arrived unattenuated, so loopback is taken before the
   volume slider. T12 closed as not needed.
2. Formats: answered. HyperX, MAG 274QRFW, S22D390 and Digital Output all run
   48000 Hz, 2 ch, 32-bit float, so no conversion happens on this PC.
3. Exclusive mode: on Digital Output Windows refuses our loopback stream outright
   (`AUDCLNT_E_DEVICE_IN_USE` → "is in use by another app (exclusive mode)"), so it's
   detected. The meter path on the HyperX itself is TODOS T13.

**Manual checklist:**
1. Music on HyperX → on MAG headphones: **done**. 1 h soak (13:27–14:28) mirrored the
   user's real playback HyperX → MAG: 0 glitches, 0 drift corrections, 0 underruns;
   went Idle and resumed twice on its own; `pcctl audio stop` ended it with exit 0.
   Listening by ear is the user's to confirm.
2. Headset off/on mid-play → resumes: fake-tested only (the user was using the headset).
3. Default switched → follows; switched to MAG → pauses: fake-tested only (switching
   the default would have interrupted the user).
4. 1 h run → glitch counter 0: **done** (item 1).
5. Ctrl+C → clean exit: **done** as Ctrl+Break to the real binary (hardware test):
   exit 0 with "stopped. glitches 0 …".
6. Idle → no audio stream holding the PC awake: **done** without admin. The round
   trip checks that our session on the target is Active while playing and not Active
   once Idle (`IAudioSessionManager2`). `powercfg /requests` still needs an admin terminal.

## Exit review 2 (2026-12-22)
Review of the plan plus implementation; every recommended option taken (BIG CHANGE).
Fixes: 1A unexpected errors retried every 30 s under `--wait`; 2A `audio autostart`
starts the hidden mirror now and warns when its exe is gone; 3A close/sign-out waits
for cleanup; 4A diagrams updated; 5A one `activate` helper in `wasapi.rs`; 6A
`audio/log.rs` with tests and best-effort writes; 7A registry helpers take a key
(tests use a scratch key); 8A `idle_step`; 9A–12A hardware tests (below); 13A meter
read ≤ every 100 ms; 14A working set trimmed on Idle. New TODO: T13.

**Hardware tests** (`PCCTL_HW=1`, tone on Digital Output, target MAG; HyperX untouched):

| Test | Result |
|---|---|
| list devices | 4 outputs, all 48 kHz 2 ch float |
| tone round trip → MAG | 0.0354 RMS, 1999 crossings/s, 0 glitches; Idle; session not Active once idle |
| source in exclusive mode | "is in use by another app (exclusive mode)", never "mirroring" |
| Ctrl+Break to `pcctl.exe` | exit 0, "stopped. glitches 0" |
| hidden (conhost `--headless`) | 2nd copy refused, `audio stop` ends it, log has start + stop |

Found by the hidden test: `conhost --headless` whose stdout is an inherited pipe exits
at once (code 0) without running pcctl. Autostart (no stdio) and `start_hidden` (null
stdio, detached) are unaffected; the test now spawns exactly like `start_hidden`.

**Memory with the idle trim (14A)**, mirroring Digital Output → S22 (silent):
peak working set 10.89 MB, **2.11 MB after 30 s idle** (was ~11 MB), private 1.9 MB,
0.21% of one core.

## Audio TODOs (2026-12-22)
T10 (autostart without a window), T11 (`--delay-ms`) done; T12 (gain) closed as not needed;
T13 (exclusive-mode meter on the HyperX itself) open: needs ~5 min with the headset free.
Details and verification in [TODOS.md](TODOS.md). Added tests: 3 option tests
(`audio.rs`), 2 Windows tests (stop event, timestamp), 3 pump delay tests, 5
state-machine tests (`--wait`, delay wiring). Lighting `pcctl profiles` stays at
5.55 MB / 0.86 MB (advapi32 is delay-loaded too). Release `pcctl.exe`: 491 KB.
