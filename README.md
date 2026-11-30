# Treadmill

Rust menubar app and CLI for a FitShow/FTMS treadmill (FS-846344).
It is a port of `treadmill.py`.

## Build

```sh
./make-app.sh                 # builds dist/Treadmill.app
cp -R dist/Treadmill.app /Applications/
ln -sf /Applications/Treadmill.app/Contents/MacOS/treadmill /usr/local/bin/treadmill
```

`cargo build --release` alone gives a plain binary at `target/release/treadmill`.

## Menubar app

Run `Treadmill.app`, or `treadmill` with no arguments.
The tray title shows the live belt state: `🏃 2.8` (mph) while running, `🏃 ⏸` when paused, `🏃 …` while connecting.
The app keeps one BLE connection open and reconnects when the treadmill drops it.

Global hotkeys (Carbon hotkeys; no Accessibility permission needed):

| Keys | Action |
| --- | --- |
| ⌃⌥⌘S | start |
| ⌃⌥⌘P | pause |
| ⌃⌥⌘X | stop |
| ⌃⌥⌘↑ / ⌃⌥⌘↓ | speed ±0.1 mph |
| ⌃⌥⌘→ / ⌃⌥⌘← | speed ±0.5 mph |

Speed bumps clamp to 0.6–6.0 mph and debounce for 300 ms, like the Python `watch` mode.

Uncheck "Connect to Treadmill" in the menu (or run `treadmill connect off`) to drop the BLE connection and stop scanning.
This frees the treadmill for the phone app.
The menubar shows `title_disabled` while off.
Re-check the item (or run `treadmill connect on`) to reconnect.

The app also disconnects on its own when the belt has been stopped for `idle_disconnect_mins` (default 5; set 0 to keep the connection open forever).

### Auto-reconnect

With `auto_reconnect = true` (the default), an idle disconnect keeps a passive advertisement watch running.
The treadmill advertises continuously while it is awake and free, and its advertisement payload is static, so presence is the only readable signal: once the machine has been silent for 30 seconds (it slept, or the phone app took it), the watcher arms, and the app reconnects the next time an advertisement appears.
No connection is held while watching, so the treadmill stays free.
A manual `connect off` always stays off; `treadmill connect watch` disconnects now and reconnects the same way.

While disconnected — for any reason — a start command (⌃⌥⌘S or `treadmill start`) reconnects and then starts the belt.
This machine never stops advertising (its power button is a soft standby), so one keypress is the practical way to resume.

### Menubar display

The tray title is a template in `~/.treadmill.toml`.
The app writes the file with defaults on first launch, and the "Menubar Display…" menu item opens it.
The app re-reads the file when it changes; edits apply within a second.

```toml
title_running = "🏃 {speed} {time}"   # e.g. "🏃 2.8 12:34"
title_paused = "🏃 ⏸"
title_stopped = "🏃"
title_connecting = "🏃 …"
title_disabled = "🏃 💤"
idle_disconnect_mins = 5              # auto-disconnect after 5 min stopped; 0 = never
speeds = [2.0, 2.8, 3.5]              # speed presets shown as a menu section, in mph
auto_reconnect = true                 # reconnect when the treadmill sleeps and returns
weight_lb = 180                       # body weight, for the calorie estimate
vest_lb = 20                          # weighted vest; 0 disables the menu item
incline_pct = 10                      # belt incline, for the calorie estimate
vest_icon = "🦺"                      # added to the title while the vest is on; "" hides it
pause_timers = [3, 5, 10, 20, 30]     # pause-timer presets in minutes; [] removes the submenu
title_pause_timer = "⏲ {left}"        # added to the title while a pause timer runs; "" hides it
```

`speeds` adds a menu section with one item per preset; click one to set that speed.
Presets stay clickable while disconnected or while the belt is not running: the app then reconnects if needed, starts the belt, and sets that speed.
Leave the list empty (the default) for no section.

Placeholders: `{speed}` mph, `{kmh}` km/h, `{time}` elapsed M:SS, `{dist}` meters, `{mi}` miles, `{hr}` bpm, `{kcal}` machine calorie count, `{target}` target speed (`→3.0`).
A placeholder with no data renders as nothing, and the leftover gap collapses.

### Pause timer

The "Pause In" submenu has one item per preset in `pause_timers` (default 3, 5, 10, 20, and 30 minutes).
Click one, and the app pauses the belt when that time is up.
While the timer runs, the submenu reads "Pausing in 4:32", and the app adds `title_pause_timer` (`⏲ 4:32` by default) to the end of the menubar title.
In `title_pause_timer`, `{left}` is the time left.
Click another preset to start the timer again with that time, or click "Cancel Pause Timer" to stop it.

The timer counts clock time, not belt time.
When it ends, it pauses the belt only if the belt is running and the app is connected; otherwise it does nothing.
Set `pause_timers = []` to remove the submenu.

### Calories and the weighted vest

The stats use a calorie estimate from the ACSM walking and running equations (the same model as `treadmill.py watch`), not the machine's count.
The estimate uses belt speed, `weight_lb`, and `incline_pct`.
The machine misreports its incline over BLE, so set `incline_pct` by hand (10% is about 6 degrees).

Set `vest_lb` to the weight of your vest.
The "Weighted Vest (20 lb)" menu item then adds that weight to your body weight while it is checked.
The vest adds to the cost of moving only: the resting part of the estimate (1 MET) uses body weight alone.
The app keeps the check state in `~/.treadmill.state`, so it survives a restart.
While the vest is on, the app adds `vest_icon` (🦺 by default) to the end of the menubar title, in every state.
The recorder applies the load second by second, so putting the vest on mid-session counts only from then on.
Changes to the weights apply to new data only; recorded calories do not change.

## CLI

```sh
treadmill start
treadmill stop
treadmill pause
treadmill speed 2.8      # mph, as shown on the console
treadmill bump -0.5      # adjust target by a delta
treadmill connect off    # menubar app: disconnect and stop scanning
treadmill connect on     # menubar app: reconnect
treadmill connect watch  # menubar app: disconnect, reconnect when the treadmill returns
treadmill status
treadmill stats          # daily totals and today's hourly breakdown
treadmill stats --open   # open the stats page in the browser
treadmill info
```

The treadmill accepts one BLE central at a time.
When the menubar app is running, the CLI sends the command to it over a Unix socket (`~/.treadmill.sock`).
When the app is not running, the CLI connects to the treadmill directly.

## Usage tracking

The menubar app records belt use to a SQLite database at `~/.treadmill.db`.
A session opens when the belt starts and closes when it stops, when a new workout starts on the console, or when the connection drops.
While a session is open, the app writes an interval row about once a minute with the belt-moving seconds, distance, average and maximum speed, and estimated calories for that minute.
Hourly and daily stats aggregate the interval rows, so time and distance land in the hour they happened in even when one session spans several hours.

`treadmill stats` prints daily totals (time, distance, calories, speeds) for the last 7 days (`--days N` for more) and today's hourly breakdown.
It reads the database directly, so it works while the app runs and does not touch the treadmill.

### Stats screen

The "Stats…" menu item opens the stats screen in an app window (a WKWebView, via `wry`).
Clicking the item again refreshes the data and brings the window to the front.
The screen is a self-contained HTML page generated from the database, so it needs no server.
`treadmill stats --open` opens the same page in the default browser instead, and `treadmill stats --html` writes the page and prints its path without opening it.

At the top, a control selects the time period: today, this week, this month, this year, or all time.
Below it, summary tiles show total time, distance, average and maximum speed, sessions, calories, and active days for the selected period.
An activity heatmap follows, in the style of the GitHub contribution graph: today and this week show a box per hour; longer periods show a box per day, arranged in weekday rows and week columns.
Color intensity encodes belt-moving time in that hour or day; hover a box for the exact numbers.
A sessions table lists the sessions in the period, with the vest weight for sessions where the vest was on.
The page follows the system light or dark appearance.

Tables:

- `sessions` — one row per belt run: `started_at`, `ended_at`, `seconds` (belt-moving), `meters`, `max_kmh`, `kcal` (machine count).
- `intervals` — the per-minute rows: `session_id`, `started_at`, `ended_at`, `seconds`, `meters`, `avg_kmh`, `max_kmh`, `kcal` (estimate), `vest_kg` (heaviest vest load during the interval; 0 for none).

Timestamps are unix seconds.
The first open after an upgrade adds the `kcal` and `vest_kg` columns and backfills an estimate for older intervals from their average speed, with no vest.

## Permissions

macOS asks for Bluetooth access on first use.
For the app bundle, the grant attaches to `Treadmill.app` (the ad-hoc code signature in `make-app.sh` keeps it stable across rebuilds).
For direct terminal use, the grant attaches to your terminal app.

## Notes

- This firmware takes Set Target Speed in 0.01 mph (matching the console display) but reports Treadmill Data in 0.01 km/h per the FTMS spec.
- The firmware sends no machine status events, so belt state (running/paused/stopped) is inferred from the elapsed-time counter: it ticks once per second while running and freezes otherwise.
- The Python versions of `watch` (terminal dashboard with calorie estimate) and `events` (raw FTMS logging) were not ported; the menubar shows live speed instead. `treadmill.py` still works for those.
