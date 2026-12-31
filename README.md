<div align="center">

<img src="assets/logo-256.png" width="96" alt="LumiBar logo">

# LumiBar

**A frosted-glass dock with a dynamic island for Windows 11.**

It replaces the taskbar with a glass dock, and puts calls, meetings, music, messages and reminders in one small island. One exe, no account, no telemetry.

[Download](https://github.com/GalacticVraj/lumibar/releases/latest) · [Set up](docs/SETUP.md) · [Privacy](PRIVACY.md)

<img src="docs/media/settings.png" width="720" alt="LumiBar settings: themes, accent colors and a live preview of the dock">

<img src="docs/media/files.png" width="720" alt="Lumi Files, LumiBar's file manager">

</div>

## Install

Needs Windows 11, 64-bit. No admin rights.

**Quickest:** open PowerShell and paste

```powershell
irm https://raw.githubusercontent.com/GalacticVraj/lumibar/main/install.ps1 | iex
```

**Or by hand:** download `LumiBar.exe` from the [latest release](https://github.com/GalacticVraj/lumibar/releases/latest) and double-click it. The exe isn't code-signed, so Windows may say "Windows protected your PC": choose *More info > Run anyway*.

A guide opens on the first start. The steps for your calendar, Google Meet, campus Wi-Fi and fingerprint login are in **[docs/SETUP.md](docs/SETUP.md)**.

**Update:** run the same command again, or double-click the newer exe. **Uninstall:** *Windows Settings > Apps > LumiBar*. The taskbar, File Explorer and Alt+Tab go back to Windows' own.

## What it does

- **Dock and island:** magnifying dock, window previews, media, downloads, notifications, battery and privacy indicators.
- **Search (Win + Space):** apps, files, maths, currency, commands, and `add lunch tomorrow 1pm`.
- **Calls:** double-tap Shift to mute, private notes hidden from screen share, a clean desktop while you present.
- **Lumi Files:** a file manager with tabs that stay, columns, gallery, undo and redo, and Windows' own right-click commands. Space previews PDF, Word, Excel, PowerPoint, ZIP and text files, without Office. Drag files out and it minimizes, so you can drop them on what's behind. ZIP files open like folders.
- **Orbit and Obsidot included:** select files and press Alt + Q for [Orbit](https://github.com/GalacticVraj/orbit)'s ring of actions (compress, convert, merge, rename). Turn on [Obsidot](https://github.com/GalacticVraj/obsidot), a dot-matrix desktop clock with a focus timer, in LumiBar settings > Obsidot.
- **Wellbeing:** eye breaks, water, wind-down, screen time, battery limit reminders.
- **Phone:** send files, control slides or the whole PC from your phone's browser.
- **Tune-up:** turn off Windows ads and suggestions, with exact restore.

## Using it

| Action | How |
|---|---|
| Launch / focus / minimize / restore an app | Click its dock icon (click the focused app to fly it into the dock; click again to unfold it) |
| Cycle an app's windows | Click its icon repeatedly |
| Pin / unpin, new window, close | Right-click an icon |
| Search apps, files, folders | **Win + Space** |
| Switch apps | **Alt + Tab** (tap = instant switch; hold = curved card switcher; W closes a card) |
| Task View | **Win + Tab**, or **three-finger swipe up** |
| Spatial app switching | **Three-finger swipe left / right** |
| Media, downloads, clipboard, camera/mic, battery… | The island in the center of the dock (click to expand) |
| Wi-Fi, Bluetooth, volume, calendar, quick toggles | Click the tray cluster at the right of the dock; scroll over it for volume |
| Theme engine | Right-click empty dock space, or the Settings tile in the tray |
| Quit | Tray → Quit LumiBar, or `LumiBar.exe --quit` |

Every shortcut and setting is in the guide: **Win + Space**, then `guide`.

## Make it yours

- **Your details and logins:** *LumiBar settings > Customize*, or `my name Priya`, `my birthday 21 july` and `my greeting Namaste` in search.
- **Modules:** turn whole features off in *LumiBar settings > Customize > Modules*.
- **Your lists:** type `customize` in search to change the news sources, study words, distracting sites and screen-share lines.

Details are in [docs/SETUP.md](docs/SETUP.md#8-make-it-yours).

## Build it yourself

Needs the Rust **GNU** toolchain (`rustup default stable-x86_64-pc-windows-gnu`). No Visual Studio.

```powershell
.\build.ps1            # release build -> target\release\LumiBar.exe
.\build.ps1 companions # Orbit and Obsidot, from ..\..\Orbit Ring and ..\..\Obsidot (needed below)
.\build.ps1 install    # build, install for this user and start
.\build.ps1 store      # package for the Microsoft Store (docs/STORE.md)
.\build.ps1 test       # unit tests
.\build.ps1 package    # files for a release, in dist\
```

Settings are in `%APPDATA%\LumiBar\settings.json`. Set `LUMIBAR_DEBUG=1` to write `debug.log` there. Crashes are logged to `lumibar.log`.

## Architecture

```
src/
  main.rs      message loop; single UI thread, event-driven, zero work when idle
  motion.rs    Motion Engine: analytic spring solver, motion tokens, easing, vsync clock thread
  gfx.rs       Windows.UI.Composition (DirectComposition) + Direct2D/DirectWrite surfaces, shadows
  ui.rs        widget kit: Glass material (host-backdrop acrylic + tint + rim + shadow), Label, Button, Slider, View trait
  custom.rs    the user's own lists (custom.json): news, study words, distractions, share lines
  theme.rs     settings, 5 presets, wallpaper-aware palette
  dock.rs      the dock: magnification physics, item lifecycle, tooltip, click-through regions
  island.rs    Dynamic Island host (activity priorities, morph transitions, built-in clock)
  sheet.rs     the only "popup": a glass surface that morphs out of its source
  ghost.rs     window lifecycle flights (DWM live thumbnails, snapshots, cloaking)
  shell.rs     WinEvent-hook window tracker (Alt+Tab-eligible windows, MRU)
  apps.rs      pins (seeded from your taskbar), shortcut resolution, 256px shell icons, launching
  input.rs     low-level keyboard/mouse hooks on their own thread (Win+Space, Win+Tab, Alt+Tab, Alt+F4)
  install.rs   self-install / uninstall, migration from Nexus OS
  system.rs    taskbar hiding, work-area reservation, native animation toggle — always restored
  plugins/     media, notify, tray, search, multitask, gestures, settings_ui (the Plugin trait)
```

**Rendering.** Every surface is a `WS_EX_NOREDIRECTIONBITMAP` window hosting a composition visual tree (per-pixel transparency, GPU composited, no GDI). Glass uses the host backdrop brush (real blur of what's behind), clipped by anti-aliased rounded-rect geometry that can morph every frame. Text and images are drawn once with Direct2D into composition surfaces; animation only changes visual properties.

**Motion.** Springs are solved in closed form, so motion is identical at 60/120/144/240 Hz and fully interruptible (retargeting preserves velocity). The frame clock waits on the compositor clock and only runs while something moves; decorative loops (equalizer, caret) are compositor keyframe animations that cost the app no CPU.

**Measured** (release build, 2560×1600 @ 200%): ~0.02% CPU idle, ~68 MB private memory, 9 MB executable.

### Adding a module

Each feature is one file in `src/plugins/` that implements the `Plugin` trait (`init`, `event`, `tick`, `shutdown`).

1. Write `src/plugins/yours.rs` with a `create()` function. `charge.rs` is a short example.
2. Add `pub mod yours;` and `yours::create()` in `src/plugins/mod.rs`.
3. If nothing else depends on it, add its name to `OPTIONAL` there and a `Ctl::Module` row in `settings_ui.rs`. A test checks that the two match.

## Known limitations

- Windows of other apps can't be transformed directly; flights animate a live DWM thumbnail or a snapshot stand-in. Close animations play for windows closed via their close button, Alt+F4, the dock or the switchers.
- Launch animations hide the arriving window with DWM cloaking while the stand-in lands; if Windows refuses the cloak the card simply fades over the window.
- The dock lives on the primary monitor; overlays use the primary monitor's DPI on mixed-DPI setups.
- The legacy notification-area icons of third-party apps are hidden along with the taskbar (turn off *Hide Windows taskbar* in the theme engine to keep them).
- Win + Space opens LumiBar's search, so it no longer switches keyboard layouts. Use Alt + Shift.
- Screen-share safe mode and call features recognise English Chrome and Edge window titles.

## Contributing

Bug reports and pull requests are welcome. Run `.\build.ps1 test` first, and describe how to reproduce the bug.

## Credits and licence

[MIT](LICENSE). Lumi Files uses [hairline](https://github.com/lucasmarkes/hairline) (MIT, © Lucas Marques). Google and Claude are trademarks of their owners; LumiBar isn't affiliated with them.
