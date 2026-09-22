//! Usage tracking in a SQLite database at ~/.treadmill.db.
//! The menubar app records; `treadmill stats` (or a future stats screen)
//! reads.
//!
//! A session opens when the belt starts running. It closes when the belt
//! stops, when the machine's counters reset (a new workout was started on
//! the console), or when the connection drops. While a session is open,
//! deltas of the machine's elapsed-time and distance counters accumulate
//! and are written as an `intervals` row about once a minute. Hourly and
//! daily stats aggregate the interval rows, so time and distance land in
//! the hour they happened in even when one session spans several hours.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};

use crate::actor::{Belt, Snapshot};

/// How often an open session's accumulated time and distance flush to disk.
const FLUSH_EVERY: Duration = Duration::from_secs(60);

pub fn db_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".treadmill.db")
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id         INTEGER PRIMARY KEY,
    started_at INTEGER NOT NULL,            -- unix seconds
    ended_at   INTEGER,                     -- refreshed at every flush
    seconds    INTEGER NOT NULL DEFAULT 0,  -- belt-moving seconds
    meters     INTEGER NOT NULL DEFAULT 0,
    max_kmh    REAL    NOT NULL DEFAULT 0,
    kcal       INTEGER                      -- machine calorie count
);
CREATE TABLE IF NOT EXISTS intervals (
    id         INTEGER PRIMARY KEY,
    session_id INTEGER NOT NULL REFERENCES sessions(id),
    started_at INTEGER NOT NULL,            -- unix seconds
    ended_at   INTEGER NOT NULL,
    seconds    INTEGER NOT NULL,            -- belt-moving seconds
    meters     INTEGER NOT NULL,
    avg_kmh    REAL    NOT NULL,
    max_kmh    REAL    NOT NULL
);
CREATE INDEX IF NOT EXISTS intervals_started ON intervals(started_at);
";

pub fn open_db() -> rusqlite::Result<Connection> {
    let conn = Connection::open(db_path())?;
    // WAL lets `treadmill stats` read while the app writes.
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn log_err<T>(r: rusqlite::Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("stats: {e}");
            None
        }
    }
}

enum Event {
    Data(Snapshot),
    Disconnected,
}

/// Handle to the recording thread. DB errors are printed, never fatal:
/// the treadmill still works without stats.
#[derive(Clone)]
pub struct Recorder {
    tx: mpsc::Sender<Event>,
}

impl Recorder {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || run(rx));
        Recorder { tx }
    }

    pub fn data(&self, snap: Snapshot) {
        let _ = self.tx.send(Event::Data(snap));
    }

    /// The connection dropped or was disabled: close any open session.
    pub fn disconnected(&self) {
        let _ = self.tx.send(Event::Disconnected);
    }
}

fn run(rx: mpsc::Receiver<Event>) {
    let conn = match open_db() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("stats: open {}: {e}", db_path().display());
            return;
        }
    };
    let mut t = Tracker::default();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Event::Data(s)) => t.on_data(&conn, &s),
            Ok(Event::Disconnected) => t.close(&conn),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                t.close(&conn);
                return;
            }
        }
        if t.flush_due() {
            t.flush(&conn);
        }
    }
}

struct Open {
    id: i64,
    /// Machine counters as of the last snapshot; deltas accumulate below.
    last_secs: Option<u16>,
    last_dist: Option<u32>,
    /// The interval being accumulated, since `ivl_start`.
    ivl_start: i64,
    ivl_secs: i64,
    ivl_meters: i64,
    ivl_max_kmh: f64,
    /// Session totals across flushed intervals.
    tot_secs: i64,
    tot_meters: i64,
    tot_max_kmh: f64,
    kcal: Option<u16>,
    last_flush: Instant,
}

#[derive(Default)]
struct Tracker {
    open: Option<Open>,
}

impl Tracker {
    fn on_data(&mut self, conn: &Connection, s: &Snapshot) {
        // A counter that went backwards means a new workout was started on
        // the console; close the old session and let a new one open below.
        if let Some(o) = &self.open {
            let secs_reset = matches!((o.last_secs, s.secs), (Some(a), Some(b)) if b < a);
            let dist_reset = matches!((o.last_dist, s.dist_m), (Some(a), Some(b)) if b < a);
            if secs_reset || dist_reset {
                self.close(conn);
            }
        }
        if self.open.is_none() {
            if s.belt != Belt::Running {
                return;
            }
            let now = now_unix();
            if log_err(conn.execute(
                "INSERT INTO sessions (started_at) VALUES (?1)",
                params![now],
            ))
            .is_none()
            {
                return;
            }
            self.open = Some(Open {
                id: conn.last_insert_rowid(),
                last_secs: s.secs,
                last_dist: s.dist_m,
                ivl_start: now,
                ivl_secs: 0,
                ivl_meters: 0,
                ivl_max_kmh: 0.0,
                tot_secs: 0,
                tot_meters: 0,
                tot_max_kmh: 0.0,
                kcal: None,
                last_flush: Instant::now(),
            });
        }
        let o = self.open.as_mut().unwrap();
        // The elapsed-time counter only ticks while the belt moves, so its
        // delta is belt-moving time regardless of pauses.
        if let (Some(prev), Some(cur)) = (o.last_secs, s.secs) {
            o.ivl_secs += (cur as i64 - prev as i64).max(0);
        }
        if s.secs.is_some() {
            o.last_secs = s.secs;
        }
        if let (Some(prev), Some(cur)) = (o.last_dist, s.dist_m) {
            o.ivl_meters += (cur as i64 - prev as i64).max(0);
        }
        if s.dist_m.is_some() {
            o.last_dist = s.dist_m;
        }
        // The machine reports a stale speed while paused; only a running
        // belt's speed counts toward the max.
        if s.belt == Belt::Running && s.kmh > o.ivl_max_kmh {
            o.ivl_max_kmh = s.kmh;
        }
        if s.machine_kcal.is_some() {
            o.kcal = s.machine_kcal;
        }
        if s.belt == Belt::Stopped {
            self.close(conn);
        }
    }

    fn flush_due(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|o| o.last_flush.elapsed() >= FLUSH_EVERY)
    }

    fn flush(&mut self, conn: &Connection) {
        let Some(o) = self.open.as_mut() else { return };
        let now = now_unix();
        if o.ivl_secs > 0 || o.ivl_meters > 0 {
            let avg = if o.ivl_secs > 0 {
                o.ivl_meters as f64 / o.ivl_secs as f64 * 3.6
            } else {
                0.0
            };
            log_err(conn.execute(
                "INSERT INTO intervals
                     (session_id, started_at, ended_at, seconds, meters, avg_kmh, max_kmh)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![o.id, o.ivl_start, now, o.ivl_secs, o.ivl_meters, avg, o.ivl_max_kmh],
            ));
            o.tot_secs += o.ivl_secs;
            o.tot_meters += o.ivl_meters;
            o.tot_max_kmh = o.tot_max_kmh.max(o.ivl_max_kmh);
            // The session row carries running totals, so a crash costs at
            // most the unflushed tail of one interval.
            log_err(conn.execute(
                "UPDATE sessions
                 SET ended_at = ?1, seconds = ?2, meters = ?3, max_kmh = ?4, kcal = ?5
                 WHERE id = ?6",
                params![now, o.tot_secs, o.tot_meters, o.tot_max_kmh, o.kcal, o.id],
            ));
        }
        o.ivl_start = now;
        o.ivl_secs = 0;
        o.ivl_meters = 0;
        o.ivl_max_kmh = 0.0;
        o.last_flush = Instant::now();
    }

    fn close(&mut self, conn: &Connection) {
        self.flush(conn);
        let Some(o) = self.open.take() else { return };
        if o.tot_secs == 0 && o.tot_meters == 0 {
            // The belt never moved: drop the row instead of keeping an
            // empty session.
            log_err(conn.execute("DELETE FROM sessions WHERE id = ?1", params![o.id]));
        } else {
            log_err(conn.execute(
                "UPDATE sessions SET ended_at = ?1 WHERE id = ?2",
                params![now_unix(), o.id],
            ));
        }
    }
}

pub struct DayStat {
    pub day: String,
    pub seconds: i64,
    pub meters: i64,
    pub max_kmh: f64,
    pub sessions: i64,
}

pub fn daily(conn: &Connection, days: u32) -> rusqlite::Result<Vec<DayStat>> {
    let mut st = conn.prepare(
        "SELECT date(started_at, 'unixepoch', 'localtime') AS day,
                SUM(seconds), SUM(meters), MAX(max_kmh), COUNT(DISTINCT session_id)
         FROM intervals
         GROUP BY day
         ORDER BY day DESC
         LIMIT ?1",
    )?;
    let rows = st.query_map(params![days], |r| {
        Ok(DayStat {
            day: r.get(0)?,
            seconds: r.get(1)?,
            meters: r.get(2)?,
            max_kmh: r.get(3)?,
            sessions: r.get(4)?,
        })
    })?;
    rows.collect()
}

pub struct HourStat {
    pub hour: String,
    pub seconds: i64,
    pub meters: i64,
}

pub fn hourly_today(conn: &Connection) -> rusqlite::Result<Vec<HourStat>> {
    let mut st = conn.prepare(
        "SELECT strftime('%H:00', started_at, 'unixepoch', 'localtime') AS hour,
                SUM(seconds), SUM(meters)
         FROM intervals
         WHERE date(started_at, 'unixepoch', 'localtime') = date('now', 'localtime')
         GROUP BY hour
         ORDER BY hour",
    )?;
    let rows = st.query_map([], |r| {
        Ok(HourStat {
            hour: r.get(0)?,
            seconds: r.get(1)?,
            meters: r.get(2)?,
        })
    })?;
    rows.collect()
}

/// One local-time hour bucket, for the stats page. `t` is
/// "YYYY-MM-DDTHH", zero-padded so string order is time order.
pub struct HourBucket {
    pub t: String,
    pub seconds: i64,
    pub meters: i64,
    pub max_kmh: f64,
}

pub fn hour_buckets(conn: &Connection) -> rusqlite::Result<Vec<HourBucket>> {
    let mut st = conn.prepare(
        "SELECT strftime('%Y-%m-%dT%H', started_at, 'unixepoch', 'localtime') AS t,
                SUM(seconds), SUM(meters), MAX(max_kmh)
         FROM intervals
         GROUP BY t
         ORDER BY t",
    )?;
    let rows = st.query_map([], |r| {
        Ok(HourBucket {
            t: r.get(0)?,
            seconds: r.get(1)?,
            meters: r.get(2)?,
            max_kmh: r.get(3)?,
        })
    })?;
    rows.collect()
}

pub struct SessionStat {
    pub started_at: i64,
    pub seconds: i64,
    pub meters: i64,
    pub max_kmh: f64,
    pub kcal: Option<i64>,
}

pub fn sessions(conn: &Connection) -> rusqlite::Result<Vec<SessionStat>> {
    let mut st = conn.prepare(
        "SELECT started_at, seconds, meters, max_kmh, kcal
         FROM sessions
         ORDER BY started_at",
    )?;
    let rows = st.query_map([], |r| {
        Ok(SessionStat {
            started_at: r.get(0)?,
            seconds: r.get(1)?,
            meters: r.get(2)?,
            max_kmh: r.get(3)?,
            kcal: r.get(4)?,
        })
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c
    }

    fn snap(belt: Belt, secs: u16, dist: u32, kmh: f64) -> Snapshot {
        Snapshot {
            kmh,
            belt,
            secs: Some(secs),
            dist_m: Some(dist),
            hr: None,
            machine_kcal: None,
        }
    }

    #[test]
    fn records_a_session() {
        let c = mem();
        let mut t = Tracker::default();
        t.on_data(&c, &snap(Belt::Running, 10, 5, 3.2));
        for i in 1..=5 {
            t.on_data(&c, &snap(Belt::Running, 10 + i, 5 + i as u32, 3.2));
        }
        t.on_data(&c, &snap(Belt::Stopped, 15, 10, 0.0));
        let (secs, meters, max): (i64, i64, f64) = c
            .query_row("SELECT seconds, meters, max_kmh FROM sessions", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(secs, 5);
        assert_eq!(meters, 5);
        assert_eq!(max, 3.2);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM intervals", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn pause_does_not_accumulate() {
        let c = mem();
        let mut t = Tracker::default();
        t.on_data(&c, &snap(Belt::Running, 0, 0, 3.2));
        t.on_data(&c, &snap(Belt::Running, 2, 3, 3.2));
        // Paused: counters freeze, speed reads stale.
        for _ in 0..5 {
            t.on_data(&c, &snap(Belt::Paused, 2, 3, 3.2));
        }
        t.on_data(&c, &snap(Belt::Running, 3, 4, 3.2));
        t.close(&c);
        let (secs, meters): (i64, i64) = c
            .query_row("SELECT seconds, meters FROM sessions", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(secs, 3);
        assert_eq!(meters, 4);
    }

    #[test]
    fn counter_reset_starts_new_session() {
        let c = mem();
        let mut t = Tracker::default();
        t.on_data(&c, &snap(Belt::Running, 10, 20, 3.2));
        t.on_data(&c, &snap(Belt::Running, 12, 22, 3.2));
        // New workout started on the console: counters restart from zero.
        t.on_data(&c, &snap(Belt::Running, 0, 0, 2.0));
        t.on_data(&c, &snap(Belt::Running, 1, 1, 2.0));
        t.close(&c);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn empty_session_is_dropped() {
        let c = mem();
        let mut t = Tracker::default();
        t.on_data(&c, &snap(Belt::Running, 10, 5, 0.0));
        t.on_data(&c, &snap(Belt::Stopped, 10, 5, 0.0));
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }
}
