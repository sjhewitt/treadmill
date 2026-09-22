//! The stats screen: a self-contained HTML page generated from the
//! database. The menubar app shows it in a window; `treadmill stats
//! --open` opens it in the default browser. The page carries all data
//! inline, so the period switching and heatmap rendering run client-side
//! with no server. Reopen the page for fresh data.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::stats;

const TEMPLATE: &str = include_str!("stats.html");
const DATA_MARK: &str = "/*__DATA__*/";

/// Generate the page from the database and return the HTML.
pub fn html() -> Result<String> {
    let conn = stats::open_db().context("open stats database")?;
    let hours = stats::hour_buckets(&conn)?;
    let sessions = stats::sessions(&conn)?;
    let generated: String =
        conn.query_row("SELECT datetime('now', 'localtime')", [], |r| r.get(0))?;

    let mut data = String::from("const HOURS=[");
    for (i, h) in hours.iter().enumerate() {
        if i > 0 {
            data.push(',');
        }
        data += &format!(
            "[\"{}\",{},{},{:.2}]",
            h.t, h.seconds, h.meters, h.max_kmh
        );
    }
    data += "];const SESSIONS=[";
    for (i, s) in sessions.iter().enumerate() {
        if i > 0 {
            data.push(',');
        }
        let kcal = s.kcal.map_or("null".to_string(), |k| k.to_string());
        data += &format!(
            "[{},{},{},{:.2},{}]",
            s.started_at, s.seconds, s.meters, s.max_kmh, kcal
        );
    }
    data += &format!("];const GENERATED=\"{generated}\";");

    Ok(TEMPLATE.replace(DATA_MARK, &data))
}

/// Generate the page from the database, write it out, and return its path.
pub fn write() -> Result<PathBuf> {
    let html = html()?;
    let path = std::env::temp_dir().join("treadmill-stats.html");
    std::fs::write(&path, html).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// Generate the page and open it in the default browser.
pub fn open() -> Result<()> {
    let path = write()?;
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(target_os = "macos"))]
    let opener = "xdg-open";
    std::process::Command::new(opener)
        .arg(&path)
        .spawn()
        .with_context(|| format!("{opener} {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_has_data_mark() {
        assert!(TEMPLATE.contains(DATA_MARK));
    }
}
