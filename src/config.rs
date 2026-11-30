//! Configuration, read from ~/.treadmill.toml.
//! The file is re-read when its mtime changes, so edits apply live.
//!
//! State that the menu changes (the vest toggle) lives apart, in
//! ~/.treadmill.state, so the app never rewrites the user's file.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::Deserialize;

use crate::actor::{Belt, Snapshot};
use crate::calories::{Load, KG_PER_LB};
use crate::ftms;

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub title_running: String,
    pub title_paused: String,
    pub title_stopped: String,
    pub title_connecting: String,
    pub title_disabled: String,
    /// Disconnect after the belt has been stopped this many minutes.
    /// 0 keeps the connection open forever.
    pub idle_disconnect_mins: f64,
    /// Speed presets shown as a menu section, in mph.
    pub speeds: Vec<f64>,
    /// After an idle disconnect, watch advertisements and reconnect when
    /// the treadmill goes away and comes back.
    pub auto_reconnect: bool,
    /// Body weight in lb, for the calorie estimate.
    pub weight_lb: f64,
    /// Weighted vest in lb, added to the body weight while the vest menu
    /// item is checked. 0 disables the menu item.
    pub vest_lb: f64,
    /// Belt incline in percent, for the calorie estimate. The machine
    /// misreports its incline over BLE, so it is set by hand.
    pub incline_pct: f64,
    /// Appended to the menubar title while the vest is on. Empty hides it.
    pub vest_icon: String,
    /// Pause-timer presets shown in the "Pause In" submenu, in minutes.
    /// An empty list removes the submenu.
    pub pause_timers: Vec<f64>,
    /// Appended to the menubar title while a pause timer runs. `{left}` is
    /// the time left. Empty hides it.
    pub title_pause_timer: String,
}

impl Config {
    /// The load for the calorie estimate. Negative or non-finite values
    /// count as 0; the equations are not valid for a downhill grade.
    pub fn load(&self, vest_on: bool) -> Load {
        let pos = |x: f64| if x.is_finite() { x.max(0.0) } else { 0.0 };
        Load {
            body_kg: pos(self.weight_lb) * KG_PER_LB,
            vest_kg: if vest_on { pos(self.vest_lb) * KG_PER_LB } else { 0.0 },
            grade: pos(self.incline_pct) / 100.0,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            title_running: "🏃 {speed}".into(),
            title_paused: "🏃 ⏸".into(),
            title_stopped: "🏃".into(),
            title_connecting: "🏃 …".into(),
            title_disabled: "🏃 💤".into(),
            idle_disconnect_mins: 5.0,
            speeds: Vec::new(),
            auto_reconnect: true,
            weight_lb: 180.0,
            vest_lb: 0.0,
            incline_pct: 10.0,
            vest_icon: "🦺".into(),
            pause_timers: vec![3.0, 5.0, 10.0, 20.0, 30.0],
            title_pause_timer: "⏲ {left}".into(),
        }
    }
}

pub const DEFAULT_FILE: &str = r#"# Treadmill menubar app settings.
# The app re-reads this file when it changes; edits apply within a second.
#
# Placeholders:
#   {speed}   belt speed in mph        {kmh}    belt speed in km/h
#   {time}    elapsed time M:SS        {dist}   distance in meters
#   {mi}      distance in miles        {hr}     heart rate in bpm
#   {kcal}    machine calorie count    {target} target speed, e.g. →3.0
# A placeholder with no data renders as nothing.

title_running = "🏃 {speed}"
title_paused = "🏃 ⏸"
title_stopped = "🏃"
title_connecting = "🏃 …"
title_disabled = "🏃 💤"

# Disconnect when the belt has been stopped this many minutes, freeing the
# treadmill for the phone app. 0 keeps the connection open forever.
# Reconnect from the menubar or with 'treadmill connect on'.
idle_disconnect_mins = 5

# Speed presets shown as a menu section, in mph.
# Example: speeds = [2.0, 2.8, 3.5]
speeds = []

# After an idle disconnect, keep a passive watch on advertisements and
# reconnect when the treadmill goes away and comes back (it sleeps, then
# someone powers it up again). Manual 'connect off' always stays off.
auto_reconnect = true

# Calorie estimate (ACSM walking/running equations), used by the stats.
# Body weight in lb.
weight_lb = 180
# Weighted vest in lb. The "Weighted Vest" menu item adds it to the body
# weight while checked. 0 disables the menu item.
vest_lb = 0
# Belt incline in percent. The machine misreports its incline over BLE,
# so set it by hand (10% is about 6 degrees).
incline_pct = 10
# Appended to the menubar title while the vest is on. "" hides it.
vest_icon = "🦺"

# Pause-timer presets in minutes, shown in the "Pause In" submenu. Pick one
# and the app pauses the belt when that time is up. [] removes the submenu.
pause_timers = [3, 5, 10, 20, 30]
# Appended to the menubar title while a pause timer runs; {left} is the
# time left, e.g. 4:32. "" hides it.
title_pause_timer = "⏲ {left}"
"#;

pub fn path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".treadmill.toml")
}

pub fn write_default_if_missing() {
    let p = path();
    if !p.exists() {
        if let Err(e) = std::fs::write(&p, DEFAULT_FILE) {
            eprintln!("write {}: {e}", p.display());
        }
    }
}

fn state_path() -> PathBuf {
    path().with_extension("state")
}

#[derive(Default, Deserialize, serde::Serialize)]
#[serde(default)]
struct State {
    vest: bool,
}

fn read_state() -> State {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default()
}

/// Whether the weighted vest menu item is checked.
pub fn vest_on() -> bool {
    read_state().vest
}

pub fn set_vest_on(on: bool) {
    let mut st = read_state();
    st.vest = on;
    let p = state_path();
    let text = toml::to_string(&st).unwrap_or_default();
    if let Err(e) = std::fs::write(&p, text) {
        eprintln!("write {}: {e}", p.display());
    }
}

pub struct Watcher {
    config: Config,
    mtime: Option<SystemTime>,
}

impl Watcher {
    pub fn new() -> Self {
        let mut w = Watcher {
            config: Config::default(),
            mtime: None,
        };
        w.refresh(true);
        w
    }

    pub fn get(&mut self) -> &Config {
        self.refresh(false);
        &self.config
    }

    fn refresh(&mut self, force: bool) {
        let mtime = std::fs::metadata(path()).and_then(|m| m.modified()).ok();
        if !force && mtime == self.mtime {
            return;
        }
        self.mtime = mtime;
        self.config = std::fs::read_to_string(path())
            .ok()
            .and_then(|text| match toml::from_str(&text) {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("{}: {e}", path().display());
                    None
                }
            })
            .unwrap_or_default();
    }
}

pub fn render_title(cfg: &Config, s: &Snapshot, target: Option<f64>) -> String {
    let tpl = match s.belt {
        Belt::Running => &cfg.title_running,
        Belt::Paused => &cfg.title_paused,
        _ => &cfg.title_stopped,
    };
    expand(tpl, s, target)
}

/// Append the vest icon while the vest counts toward the calorie estimate:
/// the menu item is checked and `vest_lb` is above 0.
pub fn with_vest(cfg: &Config, title: &str, vest_on: bool) -> String {
    if cfg.load(vest_on).vest_kg <= 0.0 {
        return title.to_string();
    }
    append(title, &cfg.vest_icon)
}

/// Append the pause-timer countdown while a timer runs.
pub fn with_timer(cfg: &Config, title: &str, secs_left: Option<u64>) -> String {
    let Some(secs) = secs_left else {
        return title.to_string();
    };
    let left = crate::fmt_hms(secs as i64);
    append(title, &cfg.title_pause_timer.replace("{left}", &left))
}

/// Join with a space, and skip an empty part.
fn append(title: &str, suffix: &str) -> String {
    match (title.is_empty(), suffix.is_empty()) {
        (_, true) => title.to_string(),
        (true, false) => suffix.to_string(),
        (false, false) => format!("{title} {suffix}"),
    }
}

pub fn expand(tpl: &str, s: &Snapshot, target: Option<f64>) -> String {
    // The machine reports a stale speed while paused; show 0.
    let kmh = if s.belt == Belt::Running { s.kmh } else { 0.0 };
    let opt = |v: Option<String>| v.unwrap_or_default();
    let out = tpl
        .replace("{speed}", &format!("{:.1}", kmh / ftms::KMH_PER_MPH))
        .replace("{kmh}", &format!("{kmh:.1}"))
        .replace(
            "{time}",
            &opt(s.secs.map(|t| format!("{}:{:02}", t / 60, t % 60))),
        )
        .replace("{dist}", &opt(s.dist_m.map(|m| format!("{m}m"))))
        .replace(
            "{mi}",
            &opt(s.dist_m.map(|m| format!("{:.2}", m as f64 / 1609.344))),
        )
        .replace("{hr}", &opt(s.hr.map(|h| h.to_string())))
        .replace("{kcal}", &opt(s.machine_kcal.map(|k| k.to_string())))
        .replace("{target}", &opt(target.map(|t| format!("→{t:.1}"))));
    // Collapse gaps left by empty placeholders.
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> Snapshot {
        Snapshot {
            kmh: 4.51,
            belt: Belt::Running,
            secs: Some(754),
            dist_m: Some(1930),
            hr: None,
            machine_kcal: Some(88),
        }
    }

    #[test]
    fn expands_placeholders() {
        let s = snap();
        assert_eq!(expand("🏃 {speed} {time}", &s, None), "🏃 2.8 12:34");
        assert_eq!(expand("{mi}mi {kcal}kcal", &s, None), "1.20mi 88kcal");
        assert_eq!(expand("{speed} {target}", &s, Some(3.0)), "2.8 →3.0");
    }

    #[test]
    fn missing_data_collapses() {
        let s = snap();
        // No heart rate and no target: the gaps disappear.
        assert_eq!(expand("🏃 {speed} {hr} {target}", &s, None), "🏃 2.8");
    }

    #[test]
    fn paused_masks_stale_speed() {
        let mut s = snap();
        s.belt = Belt::Paused;
        assert_eq!(expand("{speed} {time}", &s, None), "0.0 12:34");
    }

    #[test]
    fn default_file_parses_to_default_config() {
        let c: Config = toml::from_str(DEFAULT_FILE).unwrap();
        let d = Config::default();
        assert_eq!(c.title_running, d.title_running);
        assert_eq!(c.title_paused, d.title_paused);
        assert_eq!(c.title_stopped, d.title_stopped);
        assert_eq!(c.title_connecting, d.title_connecting);
        assert_eq!(c.title_disabled, d.title_disabled);
        assert_eq!(c.idle_disconnect_mins, d.idle_disconnect_mins);
        assert_eq!(c.speeds, d.speeds);
        assert_eq!(c.auto_reconnect, d.auto_reconnect);
        assert_eq!(c.weight_lb, d.weight_lb);
        assert_eq!(c.vest_lb, d.vest_lb);
        assert_eq!(c.incline_pct, d.incline_pct);
        assert_eq!(c.vest_icon, d.vest_icon);
        assert_eq!(c.pause_timers, d.pause_timers);
        assert_eq!(c.title_pause_timer, d.title_pause_timer);
    }

    #[test]
    fn timer_countdown_shows_only_while_running() {
        let mut c = Config::default();
        assert_eq!(with_timer(&c, "🏃 2.8", Some(272)), "🏃 2.8 ⏲ 4:32");
        assert_eq!(with_timer(&c, "🏃 2.8", Some(3900)), "🏃 2.8 ⏲ 1:05:00");
        assert_eq!(with_timer(&c, "🏃 2.8", None), "🏃 2.8");
        assert_eq!(with_timer(&c, "", Some(5)), "⏲ 0:05");
        c.title_pause_timer = String::new();
        assert_eq!(with_timer(&c, "🏃 2.8", Some(272)), "🏃 2.8");
    }

    #[test]
    fn vest_icon_shows_only_when_vest_counts() {
        let mut c: Config = toml::from_str("vest_lb = 20").unwrap();
        assert_eq!(with_vest(&c, "🏃 2.8", true), "🏃 2.8 🦺");
        assert_eq!(with_vest(&c, "🏃 2.8", false), "🏃 2.8");
        c.vest_lb = 0.0;
        assert_eq!(with_vest(&c, "🏃 2.8", true), "🏃 2.8");
        c.vest_lb = 20.0;
        c.vest_icon = String::new();
        assert_eq!(with_vest(&c, "🏃 2.8", true), "🏃 2.8");
    }

    #[test]
    fn load_adds_vest_only_when_on() {
        let c: Config = toml::from_str("weight_lb = 100\nvest_lb = 20\nincline_pct = 5").unwrap();
        let off = c.load(false);
        assert!((off.body_kg - 45.359237).abs() < 1e-9);
        assert_eq!(off.vest_kg, 0.0);
        assert_eq!(off.grade, 0.05);
        assert!((c.load(true).vest_kg - 9.0718474).abs() < 1e-9);
    }

    #[test]
    fn speeds_accept_integers_and_floats() {
        let c: Config = toml::from_str("speeds = [2, 2.8, 3.5]").unwrap();
        assert_eq!(c.speeds, vec![2.0, 2.8, 3.5]);
    }

    #[test]
    fn idle_minutes_accepts_integer_and_float() {
        let c: Config = toml::from_str("idle_disconnect_mins = 5").unwrap();
        assert_eq!(c.idle_disconnect_mins, 5.0);
        let c: Config = toml::from_str("idle_disconnect_mins = 0.5").unwrap();
        assert_eq!(c.idle_disconnect_mins, 0.5);
    }
}
