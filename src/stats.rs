//! Usage tracking in a SQLite database at ~/.treadmill.db.
//! The menubar app records; `treadmill stats` and the stats screen read.
//!
//! A session opens when the belt starts running. It closes when the belt
//! stops, when the machine's counters reset (a new workout was started on
//! the console), or when the connection drops. While a session is open,
//! deltas of the machine's elapsed-time and distance counters accumulate
//! and are written as an `intervals` row about once a minute. Hourly and
//! daily stats aggregate the interval rows, so time and distance land in
//! the hour they happened in even when one session spans several hours.
//!
//! Each interval also carries a calorie estimate. It integrates the
//! estimate over every second the belt moves, at the speed and load of
//! that second, so a vest put on mid-session counts only from then on.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, TransactionBehavior};

use crate::actor::{Belt, Snapshot};
use crate::calories::{self, Load};
use crate::config;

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

/// Schema version 1 adds the calorie estimate to intervals:
///   kcal    REAL  -- estimated kcal (see calories.rs)
///   vest_kg REAL  -- heaviest vest load worn during the interval
const MIGRATE_V1: &str = "
ALTER TABLE intervals ADD COLUMN kcal REAL NOT NULL DEFAULT 0;
ALTER TABLE intervals ADD COLUMN vest_kg REAL NOT NULL DEFAULT 0;
";

pub fn open_db() -> rusqlite::Result<Connection> {
    let mut conn = Connection::open(db_path())?;
    // WAL lets `treadmill stats` read while the app writes.
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    // Wait for the other process instead of failing when the app and the
    // CLI open the database at the same time.
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(SCHEMA)?;
    migrate(&mut conn, &config::Watcher::new().get().load(false))?;
    Ok(conn)
}

/// Bring the schema up to date. Intervals recorded before version 1 get
/// an estimate from their average speed and `backfill` (no vest).
fn migrate(conn: &mut Connection, backfill: &Load) -> rusqlite::Result<()> {
    // IMMEDIATE takes the write lock first, so two processes cannot both
    // see version 0 and both add the columns.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        tx.execute_batch(MIGRATE_V1)?;
        let rows: Vec<(i64, f64, i64)> = tx
            .prepare("SELECT id, avg_kmh, seconds FROM intervals")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut up = tx.prepare("UPDATE intervals SET kcal = ?1 WHERE id = ?2")?;
        for (id, kmh, secs) in rows {
            up.execute(params![backfill.kcal(kmh, secs as f64), id])?;
        }
        drop(up);
        tx.pragma_update(None, "user_version", 1)?;
    }
    if version < 2 {
        // Version 1 scaled the resting term by the vest too; take that part
        // out. vest_kg is the heaviest load in the interval, so an interval
        // where the vest went on or off loses a few seconds' worth too many.
        tx.execute(
            "UPDATE intervals SET kcal = kcal - ?1 * vest_kg * seconds / 60.0
             WHERE vest_kg > 0",
            params![calories::rest_kcal_per_min(1.0)],
        )?;
        tx.pragma_update(None, "user_version", 2)?;
    }
    tx.commit()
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
    let mut cfg = config::Watcher::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Event::Data(s)) => {
                // Re-read on each snapshot so config edits and the vest
                // toggle apply at once. Both reads are cheap.
                let load = cfg.get().load(config::vest_on());
                t.on_data(&conn, &s, &load);
            }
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
    ivl_kcal: f64,
    ivl_vest_kg: f64,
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
    fn on_data(&mut self, conn: &Connection, s: &Snapshot, load: &Load) {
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
                ivl_kcal: 0.0,
                ivl_vest_kg: 0.0,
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
            let dt = (cur as i64 - prev as i64).max(0);
            o.ivl_secs += dt;
            if dt > 0 {
                o.ivl_kcal += load.kcal(s.kmh, dt as f64);
                o.ivl_vest_kg = o.ivl_vest_kg.max(load.vest_kg);
            }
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
                     (session_id, started_at, ended_at, seconds, meters, avg_kmh, max_kmh,
                      kcal, vest_kg)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    o.id,
                    o.ivl_start,
                    now,
                    o.ivl_secs,
                    o.ivl_meters,
                    avg,
                    o.ivl_max_kmh,
                    o.ivl_kcal,
                    o.ivl_vest_kg
                ],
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
        o.ivl_kcal = 0.0;
        o.ivl_vest_kg = 0.0;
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
    pub kcal: f64,
}

pub fn daily(conn: &Connection, days: u32) -> rusqlite::Result<Vec<DayStat>> {
    let mut st = conn.prepare(
        "SELECT date(started_at, 'unixepoch', 'localtime') AS day,
                SUM(seconds), SUM(meters), MAX(max_kmh), COUNT(DISTINCT session_id),
                TOTAL(kcal)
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
            kcal: r.get(5)?,
        })
    })?;
    rows.collect()
}

pub struct HourStat {
    pub hour: String,
    pub seconds: i64,
    pub meters: i64,
    pub kcal: f64,
}

pub fn hourly_today(conn: &Connection) -> rusqlite::Result<Vec<HourStat>> {
    let mut st = conn.prepare(
        "SELECT strftime('%H:00', started_at, 'unixepoch', 'localtime') AS hour,
                SUM(seconds), SUM(meters), TOTAL(kcal)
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
            kcal: r.get(3)?,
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
    pub kcal: f64,
}

pub fn hour_buckets(conn: &Connection) -> rusqlite::Result<Vec<HourBucket>> {
    let mut st = conn.prepare(
        "SELECT strftime('%Y-%m-%dT%H', started_at, 'unixepoch', 'localtime') AS t,
                SUM(seconds), SUM(meters), MAX(max_kmh), TOTAL(kcal)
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
            kcal: r.get(4)?,
        })
    })?;
    rows.collect()
}

pub struct SessionStat {
    pub started_at: i64,
    pub seconds: i64,
    pub meters: i64,
    pub max_kmh: f64,
    /// Estimated, summed from the intervals.
    pub kcal: f64,
    /// Heaviest vest load worn during the session; 0 for none.
    pub vest_kg: f64,
}

pub fn sessions(conn: &Connection) -> rusqlite::Result<Vec<SessionStat>> {
    let mut st = conn.prepare(
        "SELECT s.started_at, s.seconds, s.meters, s.max_kmh,
                TOTAL(i.kcal), COALESCE(MAX(i.vest_kg), 0.0)
         FROM sessions s
         LEFT JOIN intervals i ON i.session_id = s.id
         GROUP BY s.id
         ORDER BY s.started_at",
    )?;
    let rows = st.query_map([], |r| {
        Ok(SessionStat {
            started_at: r.get(0)?,
            seconds: r.get(1)?,
            meters: r.get(2)?,
            max_kmh: r.get(3)?,
            kcal: r.get(4)?,
            vest_kg: r.get(5)?,
        })
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOAD: Load = Load {
        body_kg: 80.0,
        vest_kg: 0.0,
        grade: 0.1,
    };

    fn mem() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        migrate(&mut c, &LOAD).unwrap();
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
        t.on_data(&c, &snap(Belt::Running, 10, 5, 3.2), &LOAD);
        for i in 1..=5 {
            t.on_data(&c, &snap(Belt::Running, 10 + i, 5 + i as u32, 3.2), &LOAD);
        }
        t.on_data(&c, &snap(Belt::Stopped, 15, 10, 0.0), &LOAD);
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
        t.on_data(&c, &snap(Belt::Running, 0, 0, 3.2), &LOAD);
        t.on_data(&c, &snap(Belt::Running, 2, 3, 3.2), &LOAD);
        // Paused: counters freeze, speed reads stale.
        for _ in 0..5 {
            t.on_data(&c, &snap(Belt::Paused, 2, 3, 3.2), &LOAD);
        }
        t.on_data(&c, &snap(Belt::Running, 3, 4, 3.2), &LOAD);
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
        t.on_data(&c, &snap(Belt::Running, 10, 20, 3.2), &LOAD);
        t.on_data(&c, &snap(Belt::Running, 12, 22, 3.2), &LOAD);
        // New workout started on the console: counters restart from zero.
        t.on_data(&c, &snap(Belt::Running, 0, 0, 2.0), &LOAD);
        t.on_data(&c, &snap(Belt::Running, 1, 1, 2.0), &LOAD);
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
        t.on_data(&c, &snap(Belt::Running, 10, 5, 0.0), &LOAD);
        t.on_data(&c, &snap(Belt::Stopped, 10, 5, 0.0), &LOAD);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn estimates_calories_with_vest() {
        let c = mem();
        let vest = Load { vest_kg: 8.0, ..LOAD };
        let mut t = Tracker::default();
        t.on_data(&c, &snap(Belt::Running, 0, 0, 4.8), &LOAD);
        for i in 1..=60 {
            t.on_data(&c, &snap(Belt::Running, i, i as u32, 4.8), &LOAD);
        }
        // The vest goes on mid-session: only the later seconds carry it.
        for i in 61..=120 {
            t.on_data(&c, &snap(Belt::Running, i, i as u32, 4.8), &vest);
        }
        t.close(&c);
        let s = &sessions(&c).unwrap()[0];
        let want = LOAD.kcal(4.8, 60.0) + vest.kcal(4.8, 60.0);
        assert!((s.kcal - want).abs() < 1e-9, "{} vs {want}", s.kcal);
        assert_eq!(s.vest_kg, 8.0);
    }

    #[test]
    fn migration_backfills_old_intervals() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO sessions (id, started_at, seconds, meters) VALUES (1, 0, 600, 800);
             INSERT INTO intervals
                 (session_id, started_at, ended_at, seconds, meters, avg_kmh, max_kmh)
             VALUES (1, 0, 600, 600, 800, 4.8, 5.0);",
        )
        .unwrap();
        migrate(&mut c, &LOAD).unwrap();
        // A second open finds version 1 and leaves the rows alone.
        migrate(&mut c, &Load { body_kg: 1.0, ..LOAD }).unwrap();
        let s = &sessions(&c).unwrap()[0];
        assert!((s.kcal - LOAD.kcal(4.8, 600.0)).abs() < 1e-9);
        assert_eq!(s.vest_kg, 0.0);
    }

    #[test]
    fn migration_removes_vest_from_resting_term() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(MIGRATE_V1).unwrap();
        c.pragma_update(None, "user_version", 1).unwrap();
        let vest = Load { vest_kg: 8.0, ..LOAD };
        // Version 1 counted the vest in the resting term: 10 minutes of
        // 3.5 ml/kg/min * 8 kg * 0.005 kcal/ml = 1.4 kcal too many.
        let old = vest.kcal(4.8, 600.0) + 1.4;
        c.execute(
            "INSERT INTO sessions (id, started_at, seconds, meters) VALUES (1, 0, 600, 800),
                                                                          (2, 1000, 600, 800)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO intervals
                 (session_id, started_at, ended_at, seconds, meters, avg_kmh, max_kmh,
                  kcal, vest_kg)
             VALUES (1, 0, 600, 600, 800, 4.8, 5.0, ?1, 8.0),
                    (2, 1000, 1600, 600, 800, 4.8, 5.0, ?2, 0.0)",
            params![old, LOAD.kcal(4.8, 600.0)],
        )
        .unwrap();
        migrate(&mut c, &LOAD).unwrap();
        // A second open finds version 2 and leaves the rows alone.
        migrate(&mut c, &LOAD).unwrap();
        let ss = sessions(&c).unwrap();
        let kcal = |t| ss.iter().find(|s| s.started_at == t).unwrap().kcal;
        assert!((kcal(0) - vest.kcal(4.8, 600.0)).abs() < 1e-9, "{}", kcal(0));
        assert!((kcal(1000) - LOAD.kcal(4.8, 600.0)).abs() < 1e-9, "{}", kcal(1000));
    }
}
