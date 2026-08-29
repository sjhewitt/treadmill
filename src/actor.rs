//! Owns the BLE connection. Receives commands from the UI, hotkeys, and the
//! IPC socket; pushes state updates back to the menubar.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::ble::Session;
use crate::ftms;

pub const MIN_MPH: f64 = 0.6;
pub const MAX_MPH: f64 = 6.0;
const SEND_DEBOUNCE: Duration = Duration::from_millis(300);
// This firmware sends no status events and its Training Status always reads
// "running", so belt state is inferred from the elapsed-time counter: it
// ticks once per second while running and freezes when paused or stopped.
const CLOCK_FROZEN_AFTER: Duration = Duration::from_millis(2500);
// A pending target is dropped once the belt speed stops moving without
// reaching it. The belt changes speed on roughly every report while ramping,
// so a few seconds of no movement means the machine settled somewhere else —
// a console keypress, typically — and the target no longer describes anything.
const TARGET_STALLED_AFTER: Duration = Duration::from_millis(5000);
// Reached-target tolerance, in mph. Speeds are compared after rounding to
// 0.1, so this only needs to absorb float noise.
const TARGET_EPSILON: f64 = 0.05;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Belt {
    #[default]
    Unknown,
    Running,
    Paused,
    Stopped,
}

impl Belt {
    pub fn label(self) -> &'static str {
        match self {
            Belt::Unknown => "unknown",
            Belt::Running => "running",
            Belt::Paused => "paused",
            Belt::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Debug)]
pub enum CmdKind {
    Start,
    Stop,
    Pause,
    SetSpeed(f64),
    Bump(f64),
    Status,
    Info,
    /// Enable or disable the treadmill connection. While disabled, the app
    /// holds no BLE connection and does not scan, so the treadmill is free
    /// for the phone app.
    SetEnabled(bool),
}

pub struct Cmd {
    pub kind: CmdKind,
    pub reply: Option<oneshot::Sender<String>>,
}

/// Last-known machine state, for display.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub kmh: f64,
    pub belt: Belt,
    pub secs: Option<u16>,
    pub dist_m: Option<u32>,
    pub hr: Option<u8>,
    pub machine_kcal: Option<u16>,
}

#[derive(Clone, Debug)]
pub enum Update {
    Connection { connected: bool, msg: String },
    Speed(Snapshot),
    Target(Option<f64>),
    Note(String),
    Enabled(bool),
}

pub type OnUpdate = Arc<dyn Fn(Update) + Send + Sync>;

#[derive(Default)]
struct Shared {
    snap: Snapshot,
    last_secs: Option<u16>,
    secs_wall: Option<Instant>,
    /// The speed the app is currently driving the belt toward, in mph.
    /// **Pending only**: cleared when the belt reaches it, and when the belt
    /// settles somewhere else (a manual change on the console). While `None`,
    /// a bump bases on the live belt speed — which is what makes +0.1 after a
    /// console change mean "0.1 faster than the belt", not "0.1 faster than
    /// whatever the app last asked for".
    target: Option<f64>,
    /// When the reported speed last changed, or a target was last set. What
    /// the stall clock measures against.
    speed_wall: Option<Instant>,
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

enum ServeEnd {
    ChannelClosed,
    Disconnected,
    Disabled,
}

/// Connect, serve commands, reconnect on disconnect. Returns when the
/// command channel closes (app shutdown).
pub async fn run(mut rx: mpsc::UnboundedReceiver<Cmd>, on_update: OnUpdate) {
    let mut enabled = true;
    'outer: loop {
        if !enabled {
            on_update(Update::Connection {
                connected: false,
                msg: "Connection disabled".into(),
            });
            on_update(Update::Enabled(false));
            loop {
                let Some(Cmd { kind, reply }) = rx.recv().await else { return };
                let text = match kind {
                    CmdKind::SetEnabled(v) => {
                        enabled = v;
                        if v { "connecting…" } else { "already disabled" }.to_string()
                    }
                    CmdKind::Status => "connection disabled".to_string(),
                    _ => "connection disabled — enable it in the menubar \
                          or run 'treadmill connect on'"
                        .to_string(),
                };
                if let Some(r) = reply {
                    let _ = r.send(text);
                }
                if enabled {
                    on_update(Update::Enabled(true));
                    continue 'outer;
                }
            }
        }
        on_update(Update::Connection {
            connected: false,
            msg: format!("Connecting to {}…", ftms::NAME),
        });
        let shared = Arc::new(Mutex::new(Shared::default()));
        let data_cb = {
            let shared = shared.clone();
            let ou = on_update.clone();
            move |d: ftms::Data| on_data(&shared, &ou, d)
        };
        // Read commands while the scan runs, so a disable applies at once.
        // Other commands queue up and run when the connection lands.
        let mut queued: Vec<Cmd> = Vec::new();
        let outcome = {
            let connect = Session::connect(Duration::from_secs(20), data_cb);
            tokio::pin!(connect);
            loop {
                tokio::select! {
                    res = &mut connect => break Some(res),
                    cmd = rx.recv() => match cmd {
                        None => return,
                        Some(Cmd { kind: CmdKind::SetEnabled(v), reply }) => {
                            if let Some(r) = reply {
                                let _ = r.send(
                                    if v { "already enabled" } else { "disabled" }.to_string(),
                                );
                            }
                            if !v {
                                enabled = false;
                                break None; // drops the connect future, ending the scan
                            }
                        }
                        Some(c) => queued.push(c),
                    }
                }
            }
        };
        let Some(outcome) = outcome else {
            for c in queued {
                if let Some(r) = c.reply {
                    let _ = r.send("connection disabled".to_string());
                }
            }
            continue 'outer;
        };
        match outcome {
            Ok((session, disconnected)) => {
                on_update(Update::Connection {
                    connected: true,
                    msg: format!("Connected to {}", ftms::NAME),
                });
                let session = Arc::new(session);
                match serve(session.clone(), &mut rx, disconnected, &shared, &on_update, queued)
                    .await
                {
                    ServeEnd::ChannelClosed => return,
                    ServeEnd::Disabled => {
                        session.disconnect().await;
                        enabled = false;
                    }
                    ServeEnd::Disconnected => on_update(Update::Connection {
                        connected: false,
                        msg: "Disconnected — reconnecting…".into(),
                    }),
                }
            }
            Err(e) => {
                on_update(Update::Connection {
                    connected: false,
                    msg: format!("Not connected: {e}"),
                });
                for c in queued {
                    if let Some(r) = c.reply {
                        let _ = r.send(format!("not connected: {e}"));
                    }
                }
                // Answer commands with an error until the next scan attempt.
                let retry = tokio::time::sleep(Duration::from_secs(5));
                tokio::pin!(retry);
                loop {
                    tokio::select! {
                        _ = &mut retry => break,
                        cmd = rx.recv() => match cmd {
                            None => return,
                            Some(c) => {
                                let text = if let CmdKind::SetEnabled(v) = c.kind {
                                    enabled = v;
                                    if v { "already enabled" } else { "disabled" }.to_string()
                                } else {
                                    format!("not connected: {e}")
                                };
                                if let Some(r) = c.reply {
                                    let _ = r.send(text);
                                }
                                if !enabled {
                                    continue 'outer;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn on_data(shared: &Mutex<Shared>, on_update: &OnUpdate, d: ftms::Data) {
    let (snap, target_cleared) = {
        let mut s = shared.lock().unwrap();
        let now = Instant::now();
        if let Some(secs) = d.secs {
            if s.last_secs != Some(secs) {
                if s.last_secs.is_some() {
                    s.snap.belt = Belt::Running; // counter advanced: belt moving
                }
                s.last_secs = Some(secs);
                s.secs_wall = Some(now);
            } else if s
                .secs_wall
                .is_some_and(|w| now.duration_since(w) > CLOCK_FROZEN_AFTER)
            {
                // Counter frozen; the machine keeps reporting the old speed
                // while paused, so use the speed to pick a label.
                s.snap.belt = if s.snap.kmh > 0.0 { Belt::Paused } else { Belt::Stopped };
            }
            s.snap.secs = Some(secs);
        }
        if let Some(kmh) = d.kmh {
            if s.snap.kmh != kmh {
                s.speed_wall = Some(now);
            }
            s.snap.kmh = kmh;
        }
        if d.dist_m.is_some() {
            s.snap.dist_m = d.dist_m;
        }
        if d.hr.is_some() {
            s.snap.hr = d.hr;
        }
        if d.machine_kcal.is_some() {
            s.snap.machine_kcal = d.machine_kcal;
        }

        // A target is pending, not remembered: once the belt reaches it there
        // is nothing left to drive toward, and once the belt settles somewhere
        // *else* — a speed change on the console — the target describes a state
        // nobody asked for any more. Either way it goes, so the next bump
        // bases on the belt.
        let mut cleared = false;
        if let Some(t) = s.target {
            let mph = round1(s.snap.kmh / ftms::KMH_PER_MPH);
            let reached = (mph - t).abs() < TARGET_EPSILON;
            let stalled = s
                .speed_wall
                .is_some_and(|w| now.duration_since(w) > TARGET_STALLED_AFTER);
            if reached || stalled {
                s.target = None;
                cleared = true;
            }
        }
        (s.snap.clone(), cleared)
    };
    if target_cleared {
        on_update(Update::Target(None));
    }
    on_update(Update::Speed(snap));
}

fn set_belt(shared: &Mutex<Shared>, on_update: &OnUpdate, belt: Belt) {
    // Give the clock heuristic a grace period so it doesn't immediately
    // override an explicit state change.
    let snap = {
        let mut s = shared.lock().unwrap();
        s.snap.belt = belt;
        s.secs_wall = Some(Instant::now());
        s.snap.clone()
    };
    on_update(Update::Speed(snap));
}

/// Serve commands until disconnect, disable, or channel close. Commands in
/// `queued` arrived while the connection was being made and run first.
async fn serve(
    session: Arc<Session>,
    rx: &mut mpsc::UnboundedReceiver<Cmd>,
    mut disconnected: oneshot::Receiver<()>,
    shared: &Arc<Mutex<Shared>>,
    on_update: &OnUpdate,
    queued: Vec<Cmd>,
) -> ServeEnd {
    let mut pending: Option<JoinHandle<()>> = None;
    let mut queued = std::collections::VecDeque::from(queued);
    loop {
        let cmd = match queued.pop_front() {
            Some(c) => c,
            None => tokio::select! {
                _ = &mut disconnected => return ServeEnd::Disconnected,
                cmd = rx.recv() => match cmd {
                    None => return ServeEnd::ChannelClosed,
                    Some(c) => c,
                },
            },
        };
        let Cmd { kind, reply } = cmd;
        if let CmdKind::SetEnabled(v) = kind {
            if let Some(r) = reply {
                let _ = r.send(
                    if v { "already connected" } else { "disconnecting" }.to_string(),
                );
            }
            if !v {
                if let Some(p) = pending.take() {
                    p.abort();
                }
                set_target(shared, on_update, None);
                return ServeEnd::Disabled;
            }
            continue;
        }
        let text = handle(&session, shared, on_update, &mut pending, kind).await;
        on_update(Update::Note(text.clone()));
        if let Some(r) = reply {
            let _ = r.send(text);
        }
    }
}

/// Record a new pending target. The stall clock restarts with it, so a belt
/// that has been sitting still for a while is not judged "stalled" the moment
/// the ramp is asked for.
fn set_target(shared: &Mutex<Shared>, on_update: &OnUpdate, target: Option<f64>) {
    let mut s = shared.lock().unwrap();
    s.target = target;
    s.speed_wall = Some(Instant::now());
    drop(s);
    on_update(Update::Target(target));
}

async fn handle(
    session: &Arc<Session>,
    shared: &Arc<Mutex<Shared>>,
    on_update: &OnUpdate,
    pending: &mut Option<JoinHandle<()>>,
    kind: CmdKind,
) -> String {
    match kind {
        CmdKind::Start => {
            let r = run_op(session, ftms::OP_START, &[]).await;
            if r == "SUCCESS" {
                set_belt(shared, on_update, Belt::Running);
            }
            format!("start: {r}")
        }
        CmdKind::Pause => {
            let r = run_op(session, ftms::OP_STOP_PAUSE, &[ftms::PARAM_PAUSE]).await;
            if r == "SUCCESS" {
                set_belt(shared, on_update, Belt::Paused);
            }
            format!("pause: {r}")
        }
        CmdKind::Stop => {
            if let Some(p) = pending.take() {
                p.abort();
            }
            set_target(shared, on_update, None);
            let r = run_op(session, ftms::OP_STOP_PAUSE, &[ftms::PARAM_STOP]).await;
            if r == "SUCCESS" {
                set_belt(shared, on_update, Belt::Stopped);
            }
            format!("stop: {r}")
        }
        CmdKind::SetSpeed(mph) => {
            if let Some(p) = pending.take() {
                p.abort();
            }
            set_target(shared, on_update, Some(mph));
            // Firmware quirk: the target-speed field is consumed as 0.01 mph,
            // matching the console display, not 0.01 km/h as FTMS specifies.
            let raw = (mph * 100.0).round() as u16;
            let r = run_op(session, ftms::OP_SET_SPEED, &raw.to_le_bytes()).await;
            format!("speed {mph:.1} mph ({:.1} km/h): {r}", mph * ftms::KMH_PER_MPH)
        }
        CmdKind::Bump(delta) => {
            // A pending target is the base while the belt is still ramping
            // toward it, so rapid presses stack. With none pending — including
            // after a speed change made on the treadmill's own console — the
            // base is the belt itself.
            let base = {
                let s = shared.lock().unwrap();
                s.target
                    .unwrap_or_else(|| round1(s.snap.kmh / ftms::KMH_PER_MPH))
            };
            let t = round1(base + delta).clamp(MIN_MPH, MAX_MPH);
            set_target(shared, on_update, Some(t));
            if let Some(p) = pending.take() {
                p.abort();
            }
            // Debounce rapid key presses; only the last target is sent.
            let s = session.clone();
            let ou = on_update.clone();
            *pending = Some(tokio::spawn(async move {
                tokio::time::sleep(SEND_DEBOUNCE).await;
                let raw = (t * 100.0).round() as u16;
                let r = match s.command(ftms::OP_SET_SPEED, &raw.to_le_bytes()).await {
                    Ok(r) => r,
                    Err(e) => format!("error: {e}"),
                };
                ou(Update::Note(format!("set {t:.1} mph: {r}")));
            }));
            format!("target {t:.1} mph")
        }
        CmdKind::Status => {
            let (s, target) = {
                let s = shared.lock().unwrap();
                (s.snap.clone(), s.target)
            };
            // The machine reports a stale speed while paused; show 0.
            let show = if s.belt == Belt::Running { s.kmh } else { 0.0 };
            let mut text = format!(
                "{} — {:.2} mph ({:.2} km/h)",
                s.belt.label(),
                show / ftms::KMH_PER_MPH,
                show
            );
            if let Some(t) = target {
                text += &format!(", target {t:.1} mph");
            }
            if let Some(secs) = s.secs {
                text += &format!(", time {}:{:02}", secs / 60, secs % 60);
            }
            if let Some(m) = s.dist_m {
                text += &format!(", dist {m} m");
            }
            text
        }
        CmdKind::Info => match session.info().await {
            Ok(t) => t,
            Err(e) => format!("info error: {e}"),
        },
        // Intercepted by serve() and the disabled/retry loops in run().
        CmdKind::SetEnabled(_) => unreachable!("handled before dispatch"),
    }
}

async fn run_op(session: &Session, op: u8, params: &[u8]) -> String {
    session
        .command(op, params)
        .await
        .unwrap_or_else(|e| format!("error: {e}"))
}
