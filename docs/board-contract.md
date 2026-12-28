# Board contract

The new Settings **board** replaces the old Settings window. It holds every LumiBar setting plus a daily hub. Four parts are built in parallel against this contract. Change it only through the integrator.

The page is `assets/board/index.html`. It draws the same day and the same controls in six designs (`STYLES`): Sky, Analog, Digital, Swiss, Maximalism and Minimalism. The Style button on the page picks one and saves it as `board_style`; `board_motion` (`full` or `calm`) turns the moving parts on or off. `assets/board/design-reference.dc.html` is the mockup of the first version, kept for history. The page also reads `theme` (`{dark, accent}`), `recent_files` (`[{path, icon}]`, icon a data URL) and, on events, `all_day`, `id`, `task` and `done`.

## Parts and file ownership

Edit only files you own. Read anything.

| Part | Owns | Must not touch |
|---|---|---|
| **API** (backend) | `src/plugins/board/api.rs` (+ new files under `src/plugins/board/` except `host.rs`); may add small `pub(crate)` read/act helpers in `tray.rs`, `tune.rs`, `screentime.rs`, `calendar.rs`, `cleanup.rs`, `portal.rs`, `focus.rs`, `remote.rs` | `host.rs`, `assets/board/*`, the feature files owned by Features |
| **Page** (frontend) | `assets/board/index.html` (single file; any library vendored inline, **no network at runtime**), `assets/board/mock-state.json`, test tooling under `assets/board/dev/` | any `.rs` file |
| **Host** (window) | `src/plugins/board/host.rs`, `island.rs` (click to open), entry points in `settings_ui.rs`/`dock.rs`/`tray.rs` that open Settings, `Cargo.toml` (only if adding a webview crate) | `api.rs`, `assets/board/*` |
| **Features** (behaviour) | `eyecare.rs`, `charge.rs`, `battery.rs`, `notify.rs`, `corners.rs`, `claude.rs`, `selection.rs`, `drain.rs`, `snippets.rs`, `media.rs`; and wherever "lower music on calls" lives (find it) | `theme.rs` (fields already added), `board/*`, `assets/board/*` |

`theme.rs` is done. These new `Settings` fields exist with defaults that keep today's behaviour:

| Field | Default | Meaning |
|---|---|---|
| `eye_interval_min` | 20 | minutes between eye breaks |
| `eye_break_secs` | 20 | length of an eye break |
| `eye_gray` | true | grayscale the screen during an eye break |
| `battery_limit` | 80 | unplug reminder at this % |
| `duck_level` | 30 | music level % while mic is live |
| `claude_ask` | `"pause"` | `"pause"` (chime + pause media), `"chime"` or `"silent"`. Keep `claude_pause_media == (claude_ask == "pause")` |
| `notify_hold` | `"busy"` | `"busy"` or `"never"` |
| `quiet` | false | hold every notification until switched off |
| `corners_delay_ms` | 300 | |
| `corners_skip_fullscreen` | true | |
| `guard_threshold_gb` | 2.0 | |
| `selection_mode` | `"all"` | `"all"` (Search, Define, Copy, Phone) or `"min"` (Search, Copy) |

Settings are read with `theme::settings()` and changed with `theme::update(|s| …)`. That function saves the file and notifies the app; check `theme.rs` for the exact names.

## Transport

- HTTP on `127.0.0.1` only, on an ephemeral port. **Never bind 0.0.0.0** (remote.rs binds the LAN for the phone; this server must not).
- A random 128-bit token is required on every request as `?t=<hex>`. Any other request gets 403.
- Reject requests whose `Host` header isn't `127.0.0.1:<port>`. This blocks DNS rebinding.
- No CORS headers.
- `board::api::url()` returns `http://127.0.0.1:<port>/board?t=<token>` once listening. `board::api::start()` is idempotent.

| Route | Returns |
|---|---|
| `GET /board?t=` | `assets/board/index.html` (embedded with `include_str!`, so it rebuilds when the file changes) |
| `GET /api/state?t=` | `State` JSON |
| `POST /api/set?t=` | Body `{"key": string, "value": any}` → `{"ok": bool, "error"?: string, "state": State}` |
| `POST /api/act?t=` | Body `{"name": string, "args"?: object}` → `{"ok": bool, "error"?: string, "result"?: any, "state": State}` |

### Testing hooks

- **Dry run.** A request carrying the header `X-Dry-Run: 1` validates `/api/set` and `/api/act` fully, then returns `{"ok": true, "dry_run": true, "would": "<what it would do>"}` **without doing it**. Testers use this for every action with side effects.
- **URL file.** Once listening, the API writes the full URL to `%APPDATA%\LumiBar\board.url`. The file is user-only, and the server rewrites it on each start. Testers and the host read it.

The page polls `/api/state` every 1 s while visible, and every 5 s when hidden. Server work must never block the UI thread. Anything touching the UI or composition must go through `event::run_on_ui`. Never use blocking WinRT `.get()`; use `plugins::notify::wait` with deadlines. Every probe needs a hard timeout.

## State JSON

The page must tolerate any field missing or null. Show `—` and keep going.

```jsonc
{
  "version": "1.0.0",
  "now": 1763550000,                // unix seconds (local clock)
  "settings": {
    // every theme::Settings field, same names, EXCEPT:
    // "calendars": [{"index": 0, "label": "College timetable", "kind": "google|outlook|ics", "status": "synced 2 min ago"}]  (never the URL)
    // colours (fill, text, …) may be omitted
  },
  "presets": ["Vision Glass", "Apple Frost", "Fluent Pro", "Pure Dark", "Pure Light"],
  "battery": {"pct": 62, "charging": false, "secs_left": 11400, "health_pct": null},
  "wifi": {"on": true, "ssid": "CAMPUS-WIFI", "online": true, "portal": false, "saved_signin": true, "ping_ms": 42},
  "bluetooth": {"on": true},
  "buds": [{"name": "realme Buds T310", "pct": 100}],
  "memory": {"load": 0.77, "used_gb": 12.3, "total_gb": 16.0},
  "cpu": {"load": 0.34},
  "disk": {"free_gb": 9.0, "total_gb": 256.0, "junk_gb": 1.2},
  "claude": {
    "sessions": [{"project": "nexus", "dir": "C:\\Projects\\nexus", "state": "working|waiting|idle", "since": 1763549200, "detail": "Editing dot.rs"}],
    "today_secs": 15000, "prompts_today": 38,
    "recent_projects": [{"name": "nexus", "dir": "…"}]
  },
  "calendar": {"events": [{"title": "CN Exam", "start": 1763560800, "end": 1763564400, "location": "Room 204", "link": ""}]},
  "screentime": {"total_ms": 22800000, "yesterday_ms": 25200000, "top": [{"app": "Terminal", "ms": 11100000}], "hours": [0,0,0,0,0,0,0,0,0,1200000]},
  "heavy": [{"name": "chrome", "label": "Chrome", "mem_mb": 2150, "cpu_pct": 18}],
  "ignored_apps": ["steam"],
  "notifications": {"today": 23, "held": 1, "by_app": [{"app": "WhatsApp", "count": 12}]},
  "focus": {"running": false, "left_secs": 0, "default_min": 25, "sessions_today": 2},
  "snippets": [{"code": ";sig", "text": "Regards, …"}],
  "corners": ["Show desktop", "Lock", "Search", "Palette"],
  "corner_actions": ["Show desktop", "Lock", "Search", "Palette", "Task View", "Off"],
  "tune": {
    "tweaks": [{"id": "start_suggestions", "name": "Hide Start menu suggestions", "note": "…", "group": "ads|snappy|admin", "applied": true}],
    "startup": [{"id": "Spotify", "name": "Spotify", "enabled": true, "impact": "high|medium|low|unknown"}],
    "cleansed": 12
  },
  "lumibar": {"uptime_secs": 12345, "hooks_connected": true}
}
```

Use real data where LumiBar has it. Where it doesn't (`health_pct`, `ping_ms`, `yesterday_ms`, per-app notification counts…), send `null` or leave the field out. **Never invent numbers.**

## Set keys

`/api/set` accepts:

- **Any `Settings` field name.** Validate the type and clamp ranges:

  | Key | Range / values |
  |---|---|
  | `icon_size` | 32–64 |
  | `magnification` | 1.0–2.0 |
  | `spacing` | 0–16 |
  | `radius` | 4–30 |
  | `blur` | 0–1 |
  | `transparency` | 0–1 |
  | `shadows` | 0–1 |
  | `animation_speed` | 0.5–2 |
  | `eye_interval_min` | 10–60 |
  | `eye_break_secs` | 10–60 |
  | `battery_limit` | 60–100 |
  | `duck_level` | 0–60 |
  | `reminder_minutes` | 5 / 10 / 15 / 30 |
  | `corners_delay_ms` | 100–1000 |
  | `guard_threshold_gb` | 0.5–8 |

  `calendars`, `workspaces`, `pinned`, `first_run_done` and the colour fields are **not** settable.
- **`preset`.** Must be one of the presets; call `apply_preset`.
- **`accent`.** `"system"` or `#RRGGBB`.
- **`corners`.** An array of 4 strings, each from `corner_actions`.
- **`snippets`.** A full array of `{code, text}`. Use Features' `snippets::set_all`.
- **`ignored_apps`.** A full array of names.
- **`tune:<id>`.** A bool; apply or undo that tweak.
- **`startup:<id>`.** A bool.

## Actions

`/api/act` names:

| Action | Does |
|---|---|
| `wifi_sign_in` | The captive-portal sign-in: saved creds, else open the page (logic exists in `tray.rs`) |
| `wifi_forget` | Forget the saved sign-in (`portal::forget`) |
| `clean_up` | The clean-up action (`cleanup.rs`) |
| `close_app {name}` | Close an app |
| `ignore_app {name}` / `unignore_app {name}` | Add or remove an ignored app |
| `quick_add {text}` | Add an event or task from words ("lunch tomorrow 1pm"). A dry run answers with what it understood |
| `task_done {id}` | Tick or untick a task |
| `open_file {path}` | Open a file from `recent_files` (no other path) |
| `calendar_paste_link` | Same as the old Act::PasteFeed. Result: its note text |
| `calendar_remove {index}` | Remove a linked calendar |
| `calendar_connect_google` | Same as the old Act::OpenGoogle |
| `tune_cleanse` / `tune_restore` / `tune_admin_all` / `restart_explorer` | The Tune-up buttons |
| `restart_lumibar` / `quit_lumibar` | Restart or quit LumiBar |
| `focus_start {minutes}` / `focus_stop` | `focus::command` |
| `claude_open {project}` | Bring that session's terminal forward; if none, open a terminal in its dir |
| `claude_new {project}` | Open a new terminal in that project dir running `claude` |
| `open_old_settings` | The old Settings window (kept until the board is trusted) |
| `workspaces_open` | Hide the board and open Focus & workspaces (save / restore window sets) |
| `screentime_open` | Hide the board and open the Screen time sheet (every app and site, last 7 days) |
| `open_url {url}` | Only `https:` or `ms-settings:` |

## Features: functions the API calls

Add these with exactly these names, `pub(crate)`. Each must have a unit test where the logic allows.

| Function | Notes |
|---|---|
| `claude::sessions() -> Vec<ClaudeSession>` | Track **several** sessions keyed by `session_id` from the hook payload, or cwd if absent. `ClaudeSession { project: String, dir: String, state: &'static str, since: i64, detail: String }`. Also `claude::today() -> (u64 secs, u32 prompts)` and `claude::open(project: &str)` / `claude::new_session(project: &str)` |
| `drain::heavy() -> Vec<HeavyApp>` | `HeavyApp { name, label, mem_mb: u64, cpu_pct: f32 }`. Also `drain::close(name: &str) -> bool`, `drain::ignored() -> Vec<String>`, `drain::set_ignored(Vec<String>)` |
| `snippets::list() -> Vec<(String, String)>` | Also `snippets::set_all(Vec<(String, String)>)` |
| `notify::stats() -> (u32 today, u32 held, Vec<(String, u32)> by_app)` | Count what you already see. `by_app` may be empty |
| Behaviour wiring | Use every new Settings field listed above in the place it belongs: the eye-break timer and length, the battery reminder %, the duck level, the claude ask mode, notify hold and quiet, the corners delay and fullscreen skip, the guard threshold, the selection pill set |

## Page requirements

- Port the design to a **standalone** page. No DC runtime: any small view library vendored inline, or plain DOM.
- Keep the five tabs: Today, Laptop, Abilities (with the six zoom pages), Look & feel and System.
- Keep the look, the physical controls, the hover trays and the animations. Read the `token` from `location.search`.
- **Every control reads from `State` and writes through `/api/set` or `/api/act`.** Show optimistic UI, then reconcile with the returned `state`.
- **Hide** controls whose data or action doesn't exist. In particular there is no YouTube limit: on the Laptop tab, show screen-time top apps without a limit fader.
- Theme cartridges are the real `presets`.
- Esc closes the window: call `window.close()`. The host also handles it.
- Pass the mock-data checks: render `mock-state.json` through a tiny dev server with no errors. Screenshot with headless Edge (`msedge --headless --screenshot`). **Never** open visible windows on the user's screen.

## Host requirements

- **Opens on island click.** A click on the island's resting state opens the board. Clicks on notification or Claude pills keep their current behaviour.
- **Replaces old Settings.** Every existing "Settings" entry point (dock menu, tray, OpenSettings action, preview pokes stay) opens the board. The old window remains reachable through `act open_old_settings`.
- **The window.**
  - Preferred: a frameless, rounded, 1100×740 window (scaled by DPI), centred under the island, hosting WebView2 via a crate compatible with `windows 0.58` **on the GNU toolchain**. Timebox this to about 45 minutes of trying.
  - Fallback: `msedge --app=<url> --window-size=1100,740` placed under the island.
  - In both cases: one instance only; Esc and click-away close it; reopening is fast (keep it warm).
- **Focus.** It takes focus only when you open it yourself. It never opens by itself.

## Rules for everyone

- **No synthetic clicks or typing** on the user's PC.
- **No visible windows** popping over the user's work during testing. Use headless or offscreen, or API calls.
- **Builds.** Only the integrator runs `build.ps1 install`, and only when the foreground app isn't a game or a LumiBar window.
- **Credentials.** College Wi-Fi credentials stay in Windows Credential Manager. Never log, print or store them.
- **No blocking `.get()`** on WinRT.
- **Tests.** `cargo check` and `cargo test` must pass for your files. Errors in files you don't own are expected mid-build; say which ones you saw.
