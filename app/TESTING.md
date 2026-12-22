# GUI checklist

Automated: `cargo test -p pc-control` covers the lighting queue (against a fake
OpenRGB server), color math, saved settings and the mirror's state words.

`pc-control.exe --demo [--page home|light|audio|set] [--flyout]` shows sample data and
never touches a device. Use it for the visual checks:

- [ ] Home, Lighting, Audio, Settings and the flyout: nothing cut off, columns even
- [ ] Windows light and dark mode, and a different accent color
- [ ] 100%, 150% and 200% display scaling
- [ ] Tab reaches every control with a visible ring; Enter/Space presses it; Esc closes the flyout
- [ ] Effect list opens, scrolls, picks, and closes on an outside click

With the real devices:

- [ ] Preset tile: lights change, each device says "ok", and the tile learns its colors
- [ ] Dragging on the wheel: lights follow, and the last color stays
- [ ] An effect without colors hides the wheel
- [ ] OpenRGB service stopped: red message with the command; works again after starting it
- [ ] Mirror on/off, other output, delay; the state follows within 2 s
- [ ] Start at sign-in: the entry appears and disappears in Windows Settings > Apps > Startup
- [ ] Settings > Tray icon: the icon appears and goes; "pc-control tray" follows in Startup apps
- [ ] Tray: click opens the flyout, a second click closes it; right-click menu; tooltip shows mirror and battery
- [ ] Hotkeys work with the window closed; holding Alt shows them on the home page; a changed one works at once
- [ ] Mouse: turning it on changes nothing yet; DPI and report rate follow; off goes back to the mouse's own profile
- [ ] Mouse switched off and on, with the tray running: its settings are back within about a second
- [ ] Save as preset: the tile appears with its colors, and applying it later brings them back
- [ ] Headset: battery matches `pcctl headset`; sidetone and auto-off change; headset off is explained

Memory (PLAN.md, 15A): `scripts\measure-mem.ps1 -Exe target\release\pc-control.exe -IdleSeconds 10 -BudgetMB 25`
