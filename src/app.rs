//! macOS menubar app: tray icon with live speed, menu, and global hotkeys.
//! Hotkeys use Carbon RegisterEventHotKey, so no Accessibility permission
//! is needed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopWindowTarget};
use tao::platform::macos::{
    ActivationPolicy, EventLoopExtMacOS, EventLoopWindowTargetExtMacOS,
};
use tao::window::{Window, WindowBuilder};
use tokio::sync::mpsc;
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{TrayIcon, TrayIconBuilder};

use crate::actor::{self, Belt, Cmd, CmdKind, Snapshot, Update};
use crate::{config, ftms, ipc};

enum UiEvent {
    Update(Update),
    Menu(MenuEvent),
    Hotkey(GlobalHotKeyEvent),
}

/// The stats screen: a window with a WKWebView showing the generated page.
/// Dropping it closes the window.
struct StatsWindow {
    window: Window,
    webview: wry::WebView,
}

impl StatsWindow {
    /// Create the window, or refresh and focus an existing one.
    /// The app runs with the Accessory activation policy (no Dock icon), so
    /// the window would open behind other apps; switch to Regular while a
    /// window is open and activate it explicitly.
    fn open(existing: &mut Option<StatsWindow>, target: &EventLoopWindowTarget<UiEvent>) {
        let html = match crate::page::html() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("stats page: {e}");
                return;
            }
        };
        target.set_activation_policy_at_runtime(ActivationPolicy::Regular);
        if let Some(sw) = existing {
            if sw.webview.load_html(&html).is_ok() {
                sw.window.set_focus();
                return;
            }
            // Reload failed; fall through and rebuild the window.
        }
        let window = match WindowBuilder::new()
            .with_title("Treadmill Stats")
            .with_inner_size(LogicalSize::new(980.0, 760.0))
            .build(target)
        {
            Ok(w) => w,
            Err(e) => {
                eprintln!("stats window: {e}");
                return;
            }
        };
        match wry::WebViewBuilder::new().with_html(html).build(&window) {
            Ok(webview) => {
                window.set_focus();
                *existing = Some(StatsWindow { window, webview });
            }
            Err(e) => eprintln!("stats webview: {e}"),
        }
    }

    fn close(existing: &mut Option<StatsWindow>, target: &EventLoopWindowTarget<UiEvent>) {
        *existing = None;
        target.set_activation_policy_at_runtime(ActivationPolicy::Accessory);
    }
}

/// Keep the vest item's label in step with the configured weight. With no
/// weight set, the item is disabled and says which setting to add.
fn sync_vest_item(item: &CheckMenuItem, vest_lb: f64, built: &mut Option<f64>) {
    if *built == Some(vest_lb) {
        return;
    }
    let usable = vest_lb.is_finite() && vest_lb > 0.0;
    item.set_text(if usable {
        format!("Weighted Vest ({vest_lb} lb)")
    } else {
        "Weighted Vest (set vest_lb)".to_string()
    });
    item.set_enabled(usable);
    *built = Some(vest_lb);
}

/// Rebuild the preset-speed section (its own separator plus one item per
/// speed, inserted after `anchor_id`) when the configured list changes.
/// Presets stay enabled while disconnected: clicking one then reconnects,
/// starts the belt, and sets that speed.
fn sync_speed_menu(
    menu: &Menu,
    anchor_id: &MenuId,
    configured: &[f64],
    items: &mut Vec<MenuItem>,
    sep: &mut Option<PredefinedMenuItem>,
    built: &mut Vec<f64>,
) {
    let speeds: Vec<f64> = configured
        .iter()
        .copied()
        .filter(|s| s.is_finite() && *s > 0.0)
        .collect();
    if *built == speeds {
        return;
    }
    for it in items.drain(..) {
        let _ = menu.remove(&it);
    }
    if let Some(s) = sep.take() {
        let _ = menu.remove(&s);
    }
    let anchor = menu.items().iter().position(|i| i.id() == anchor_id);
    let Some(mut pos) = anchor.map(|p| p + 1) else {
        return;
    };
    if !speeds.is_empty() {
        let s = PredefinedMenuItem::separator();
        let _ = menu.insert(&s, pos);
        *sep = Some(s);
        pos += 1;
        for &mph in &speeds {
            let it = MenuItem::new(format!("{mph} mph"), true, None);
            let _ = menu.insert(&it, pos);
            items.push(it);
            pos += 1;
        }
    }
    *built = speeds;
}

/// Rebuild the pause-timer presets (one item per duration, at the top of
/// `sub`) when the configured list changes. The submenu sits after
/// `anchor_id` while the list has items, and leaves the menu when it is empty.
fn sync_pause_menu(
    menu: &Menu,
    anchor_id: &MenuId,
    sub: &Submenu,
    configured: &[f64],
    items: &mut Vec<MenuItem>,
    built: &mut Vec<f64>,
) {
    let mins: Vec<f64> = configured
        .iter()
        .copied()
        .filter(|m| m.is_finite() && *m > 0.0)
        .collect();
    if *built == mins {
        return;
    }
    for it in items.drain(..) {
        let _ = sub.remove(&it);
    }
    if !built.is_empty() {
        let _ = menu.remove(sub);
    }
    built.clear();
    if mins.is_empty() {
        return;
    }
    let anchor = menu.items().iter().position(|i| i.id() == anchor_id);
    let Some(pos) = anchor.map(|p| p + 1) else {
        return;
    };
    for (i, &m) in mins.iter().enumerate() {
        let it = MenuItem::new(format!("{m} min"), true, None);
        let _ = sub.insert(&it, i);
        items.push(it);
    }
    let _ = menu.insert(sub, pos);
    *built = mins;
}

/// Whole seconds until `deadline`, rounded up: a 3-minute timer reads 3:00
/// at the start and ends when it reaches 0.
fn secs_left(deadline: Instant, now: Instant) -> u64 {
    let d = deadline.saturating_duration_since(now);
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

pub fn run() -> ! {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();

    let mut event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    event_loop.set_activation_policy(ActivationPolicy::Accessory); // no Dock icon
    let proxy = event_loop.create_proxy();

    // BLE actor and IPC server run on a background tokio runtime.
    {
        let proxy = proxy.clone();
        let ipc_tx = cmd_tx.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                tokio::spawn(async move {
                    if let Err(e) = ipc::serve(ipc_tx).await {
                        eprintln!("ipc server: {e}");
                    }
                });
                let on_update: actor::OnUpdate = Arc::new(move |u| {
                    let _ = proxy.send_event(UiEvent::Update(u));
                });
                actor::run(cmd_rx, on_update).await;
            });
        });
    }

    let menu = Menu::new();
    let conn_item = MenuItem::new("Connecting…", false, None);
    let speed_item = MenuItem::new("Speed: —", false, None);
    let note_item = MenuItem::new("Ready", false, None);
    // Control items start disabled; they enable once the treadmill connects.
    let start_item = MenuItem::new("Start\t⌃⌥⌘S", false, None);
    let pause_item = MenuItem::new("Pause\t⌃⌥⌘P", false, None);
    let stop_item = MenuItem::new("Stop\t⌃⌥⌘X", false, None);
    // The pause-timer presets go in at the top of this submenu.
    let pause_in = Submenu::new("Pause In", true);
    let cancel_pause_item = MenuItem::new("Cancel Pause Timer", false, None);
    pause_in
        .append_items(&[&PredefinedMenuItem::separator(), &cancel_pause_item])
        .expect("build pause submenu");
    let up1_item = MenuItem::new("Faster +0.1\t⌃⌥⌘↑", false, None);
    let dn1_item = MenuItem::new("Slower −0.1\t⌃⌥⌘↓", false, None);
    let up5_item = MenuItem::new("Faster +0.5\t⌃⌥⌘→", false, None);
    let dn5_item = MenuItem::new("Slower −0.5\t⌃⌥⌘←", false, None);
    let connect_item = CheckMenuItem::new("Connect to Treadmill", true, true, None);
    // The recorder reads the vest state from disk on every snapshot, so the
    // toggle only has to write it.
    let vest_item = CheckMenuItem::new("Weighted Vest", false, config::vest_on(), None);
    let stats_item = MenuItem::new("Stats…", true, None);
    let settings_item = MenuItem::new("Menubar Display…", true, None);
    let quit_item = MenuItem::new("Quit Treadmill", true, None);
    menu.append_items(&[
        &conn_item,
        &speed_item,
        &note_item,
        &PredefinedMenuItem::separator(),
        &start_item,
        &pause_item,
        &stop_item,
        &PredefinedMenuItem::separator(),
        &up1_item,
        &dn1_item,
        &up5_item,
        &dn5_item,
        &PredefinedMenuItem::separator(),
        &connect_item,
        &vest_item,
        &stats_item,
        &settings_item,
        &quit_item,
    ])
    .expect("build menu");

    config::write_default_if_missing();
    let mut cfg = config::Watcher::new();

    let hotkeys = GlobalHotKeyManager::new().expect("hotkey manager");
    let mods = Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER;
    let mut bindings: Vec<(u32, CmdKind)> = Vec::new();
    for (code, kind) in [
        (Code::KeyS, CmdKind::Start),
        (Code::KeyP, CmdKind::Pause),
        (Code::KeyX, CmdKind::Stop),
        (Code::ArrowUp, CmdKind::Bump(0.1)),
        (Code::ArrowDown, CmdKind::Bump(-0.1)),
        (Code::ArrowRight, CmdKind::Bump(0.5)),
        (Code::ArrowLeft, CmdKind::Bump(-0.5)),
    ] {
        let hk = HotKey::new(Some(mods), code);
        match hotkeys.register(hk) {
            Ok(()) => bindings.push((hk.id(), kind)),
            Err(e) => eprintln!("register hotkey {code:?}: {e}"),
        }
    }

    {
        let proxy = proxy.clone();
        MenuEvent::set_event_handler(Some(move |e| {
            let _ = proxy.send_event(UiEvent::Menu(e));
        }));
    }
    {
        let proxy = proxy.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |e| {
            let _ = proxy.send_event(UiEvent::Hotkey(e));
        }));
    }

    let mut tray: Option<TrayIcon> = None;
    let mut connected = false;
    let mut snap = Snapshot::default();
    let mut target: Option<f64> = None;
    // When the belt entered the stopped state, for the idle disconnect.
    let mut stopped_since: Option<Instant> = None;
    // The preset-speed menu section, rebuilt when the config changes.
    let mut speed_presets: Vec<MenuItem> = Vec::new();
    let mut speed_sep: Option<PredefinedMenuItem> = None;
    let mut built_speeds: Vec<f64> = Vec::new();
    let mut built_vest: Option<f64> = None;
    // The "Pause In" presets, and when the running pause timer ends.
    let mut pause_presets: Vec<MenuItem> = Vec::new();
    let mut built_pauses: Vec<f64> = Vec::new();
    let mut pause_at: Option<Instant> = None;
    let mut shown_pause_label = String::new();
    // The title from the templates, and the title on screen (with the vest
    // icon). Handlers set `base_title`; the end of each loop pass shows it.
    let mut base_title = String::new();
    let mut shown_title: Option<String> = None;
    let mut stats_win: Option<StatsWindow> = None;
    let mut quitting = false;

    event_loop.run(move |event, elwt, control_flow| {
        // Wake once a second so config edits apply even while idle.
        // Never overwrite a pending exit.
        *control_flow = if quitting {
            ControlFlow::Exit
        } else {
            ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(1))
        };
        let _ = &hotkeys; // keep registrations alive for the app lifetime
        let speeds = cfg.get().speeds.clone();
        sync_speed_menu(
            &menu,
            dn5_item.id(),
            &speeds,
            &mut speed_presets,
            &mut speed_sep,
            &mut built_speeds,
        );
        sync_vest_item(&vest_item, cfg.get().vest_lb, &mut built_vest);
        let pause_timers = cfg.get().pause_timers.clone();
        sync_pause_menu(
            &menu,
            stop_item.id(),
            &pause_in,
            &pause_timers,
            &mut pause_presets,
            &mut built_pauses,
        );
        if built_pauses.is_empty() {
            // No submenu, so no way to cancel: drop any running timer.
            pause_at = None;
        }
        let send = |kind: CmdKind| {
            let _ = cmd_tx.send(Cmd { kind, reply: None });
        };
        match event {
            // The tray icon must be created after the event loop starts.
            Event::NewEvents(StartCause::Init) => {
                base_title = config::expand(&cfg.get().title_connecting, &snap, None);
                tray = Some(
                    TrayIconBuilder::new()
                        .with_menu(Box::new(menu.clone()))
                        .with_tooltip("Treadmill")
                        .build()
                        .expect("tray icon"),
                );
            }
            Event::UserEvent(UiEvent::Update(u)) => {
                match u {
                    Update::Connection { connected: c, msg } => {
                        connected = c;
                        conn_item.set_text(&msg);
                        for item in [
                            &start_item, &pause_item, &stop_item,
                            &up1_item, &dn1_item, &up5_item, &dn5_item,
                        ] {
                            item.set_enabled(c);
                        }
                        if !c {
                            stopped_since = None;
                            snap = Snapshot::default();
                            base_title =
                                config::expand(&cfg.get().title_connecting, &snap, None);
                        }
                    }
                    Update::Speed(s) => {
                        snap = s;
                        let (mins, auto) = {
                            let c = cfg.get();
                            (c.idle_disconnect_mins, c.auto_reconnect)
                        };
                        if mins > 0.0 && snap.belt == Belt::Stopped {
                            let since = *stopped_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= Duration::from_secs_f64(mins * 60.0) {
                                stopped_since = None;
                                note_item.set_text(format!(
                                    "idle for {mins} min — disconnected"
                                ));
                                send(if auto {
                                    CmdKind::IdleDisable
                                } else {
                                    CmdKind::SetEnabled(false)
                                });
                            }
                        } else {
                            stopped_since = None;
                        }
                    }
                    Update::Target(t) => target = t,
                    Update::Note(msg) => note_item.set_text(&msg),
                    Update::Enabled(v) => {
                        connect_item.set_checked(v);
                        if !v {
                            base_title = config::expand(&cfg.get().title_disabled, &snap, None);
                        }
                    }
                }
                if connected {
                    // The machine reports a stale speed while paused; show 0.
                    let show = if snap.belt == Belt::Running { snap.kmh } else { 0.0 };
                    let mph = show / ftms::KMH_PER_MPH;
                    let mut text =
                        format!("{}: {mph:.2} mph ({show:.2} km/h)", snap.belt.label());
                    if let Some(t) = target {
                        text += &format!(" → {t:.1}");
                    }
                    speed_item.set_text(&text);
                    base_title = config::render_title(cfg.get(), &snap, target);
                }
            }
            Event::UserEvent(UiEvent::Menu(e)) => {
                let id = e.id();
                if id == quit_item.id() {
                    let _ = std::fs::remove_file(ipc::socket_path());
                    quitting = true;
                    *control_flow = ControlFlow::Exit;
                } else if id == start_item.id() {
                    send(CmdKind::Start);
                } else if id == pause_item.id() {
                    send(CmdKind::Pause);
                } else if id == stop_item.id() {
                    send(CmdKind::Stop);
                } else if id == up1_item.id() {
                    send(CmdKind::Bump(0.1));
                } else if id == dn1_item.id() {
                    send(CmdKind::Bump(-0.1));
                } else if id == up5_item.id() {
                    send(CmdKind::Bump(0.5));
                } else if id == dn5_item.id() {
                    send(CmdKind::Bump(-0.5));
                } else if let Some(pos) =
                    speed_presets.iter().position(|it| it.id() == id)
                {
                    // With the belt running, a preset is just a speed change;
                    // otherwise it (re)connects if needed and starts first.
                    send(if connected && snap.belt == Belt::Running {
                        CmdKind::SetSpeed(built_speeds[pos])
                    } else {
                        CmdKind::StartAt(built_speeds[pos])
                    });
                } else if let Some(pos) =
                    pause_presets.iter().position(|it| it.id() == id)
                {
                    // A new preset replaces a running timer.
                    let mins = built_pauses[pos];
                    pause_at = Duration::try_from_secs_f64(mins * 60.0)
                        .ok()
                        .and_then(|d| Instant::now().checked_add(d));
                    note_item.set_text(if pause_at.is_some() {
                        format!("pausing the belt in {mins} min")
                    } else {
                        format!("{mins} min is too long for a pause timer")
                    });
                } else if id == cancel_pause_item.id() {
                    pause_at = None;
                    note_item.set_text("pause timer cancelled");
                } else if id == connect_item.id() {
                    // The check item toggles itself on click; mirror its state.
                    send(CmdKind::SetEnabled(connect_item.is_checked()));
                } else if id == vest_item.id() {
                    config::set_vest_on(vest_item.is_checked());
                } else if id == stats_item.id() {
                    StatsWindow::open(&mut stats_win, elwt);
                } else if id == settings_item.id() {
                    config::write_default_if_missing();
                    let _ = std::process::Command::new("open")
                        .arg("-t")
                        .arg(config::path())
                        .spawn();
                }
            }
            Event::UserEvent(UiEvent::Hotkey(e)) if e.state == HotKeyState::Pressed => {
                if let Some((_, kind)) = bindings.iter().find(|(id, _)| *id == e.id) {
                    send(kind.clone());
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } if stats_win.as_ref().is_some_and(|s| s.window.id() == window_id) => {
                StatsWindow::close(&mut stats_win, elwt);
            }
            _ => {}
        }
        // The pause timer ends here, not in a handler: this runs every pass.
        // It pauses a running belt only; it does not reconnect to do so.
        let now = Instant::now();
        if pause_at.is_some_and(|d| now >= d) {
            pause_at = None;
            if !connected {
                note_item.set_text("pause timer ended — not connected");
            } else if snap.belt != Belt::Running {
                note_item.set_text("pause timer ended — the belt was not running");
            } else {
                send(CmdKind::Pause);
                note_item.set_text("pause timer ended — pausing the belt");
            }
        }
        let left = pause_at.map(|d| secs_left(d, now));
        let pause_label = match left {
            Some(s) => format!("Pausing in {}", crate::fmt_hms(s as i64)),
            None => "Pause In".to_string(),
        };
        if pause_label != shown_pause_label {
            pause_in.set_text(&pause_label);
            cancel_pause_item.set_enabled(left.is_some());
            shown_pause_label = pause_label;
        }
        // Wake when the countdown next changes. That is at most 1 s away,
        // so it replaces the 1 s wake set above.
        if let (Some(d), Some(s), false) = (pause_at, left, quitting) {
            *control_flow = ControlFlow::WaitUntil(d - Duration::from_secs(s - 1));
        }
        // Runs every pass, so a vest toggle or config edit shows at once.
        if let Some(t) = &tray {
            let title = config::with_vest(cfg.get(), &base_title, vest_item.is_checked());
            let title = config::with_timer(cfg.get(), &title, left);
            if shown_title.as_ref() != Some(&title) {
                t.set_title(Some(&title));
                shown_title = Some(title);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secs_left_rounds_up() {
        let now = Instant::now();
        assert_eq!(secs_left(now + Duration::from_secs(180), now), 180);
        assert_eq!(secs_left(now + Duration::from_millis(179_001), now), 180);
        assert_eq!(secs_left(now + Duration::from_millis(1), now), 1);
        assert_eq!(secs_left(now, now), 0);
        assert_eq!(secs_left(now, now + Duration::from_secs(1)), 0);
    }
}
