//! Menubar display configuration, read from ~/.treadmill.toml.
//! The file is re-read when its mtime changes, so edits apply live.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::Deserialize;

use crate::actor::{Belt, Snapshot};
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
        }
    }
}

pub const DEFAULT_FILE: &str = r#"# Treadmill menubar display.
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
