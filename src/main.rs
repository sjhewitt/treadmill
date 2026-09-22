//! Control a FitShow/FTMS treadmill (FS-846344).
//!
//! With no arguments, runs the macOS menubar app. With a subcommand, sends
//! the command to a running menubar app over a Unix socket, or connects to
//! the treadmill directly when no app is running.

mod actor;
#[cfg(target_os = "macos")]
mod app;
mod ble;
mod calories;
// The stats recorder reads the calorie settings on every platform; the
// display settings are only used by the macOS menubar app.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod config;
mod ftms;
mod ipc;
mod page;
mod stats;

use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::actor::{MAX_MPH, MIN_MPH};

#[derive(Parser)]
#[command(
    name = "treadmill",
    about = "Control a FitShow/FTMS treadmill (FS-846344).",
    after_help = "With no command, runs the menubar app."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone)]
enum Command {
    /// Run the menubar app (default with no arguments)
    Menubar,
    /// Start the belt
    Start,
    /// Stop the belt
    Stop,
    /// Pause the belt
    Pause,
    /// Set target speed in mph (as shown on the console)
    Speed { mph: f64 },
    /// Adjust target speed by a delta in mph (e.g. 0.1 or -0.5)
    #[command(allow_negative_numbers = true)]
    Bump { delta: f64 },
    /// Enable or disable the menubar app's treadmill connection.
    /// 'watch' disconnects now and reconnects when the treadmill goes
    /// away and comes back.
    Connect {
        #[arg(value_parser = ["on", "off", "watch"])]
        state: String,
    },
    /// Show belt state and speed
    Status,
    /// Show recorded usage: daily totals and today's hourly breakdown
    Stats {
        /// Days of daily history to show
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// Open the stats page in the browser instead
        #[arg(long)]
        open: bool,
        /// Write the stats page and print its path, without opening it
        #[arg(long)]
        html: bool,
    },
    /// Show device info and the supported speed range
    Info,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None | Some(Command::Menubar) => {
            #[cfg(target_os = "macos")]
            app::run();
            #[cfg(not(target_os = "macos"))]
            anyhow::bail!("the menubar app is macOS-only; use a subcommand");
        }
        // Stats reads the database directly; no app or treadmill needed.
        Some(Command::Stats { open: true, .. }) => page::open(),
        Some(Command::Stats { html: true, .. }) => {
            println!("{}", page::write()?.display());
            Ok(())
        }
        Some(Command::Stats { days, .. }) => print_stats(days),
        Some(cmd) => tokio::runtime::Runtime::new()?.block_on(cli_main(cmd)),
    }
}

fn fmt_hms(secs: i64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

fn print_stats(days: u32) -> Result<()> {
    let path = stats::db_path();
    if !path.exists() {
        println!(
            "No stats yet — the menubar app records usage to {}.",
            path.display()
        );
        return Ok(());
    }
    let conn = stats::open_db()?;
    let daily = stats::daily(&conn, days)?;
    if daily.is_empty() {
        println!("No sessions recorded yet.");
        return Ok(());
    }
    println!("Daily (last {days} days):");
    for d in &daily {
        let mi = d.meters as f64 / 1609.344;
        let avg_mph = if d.seconds > 0 {
            d.meters as f64 / d.seconds as f64 * 3600.0 / 1609.344
        } else {
            0.0
        };
        println!(
            "  {}  {:>8}  {:>5.2} mi  {:>5.0} kcal  avg {:.1} mph  max {:.1} mph  {} session{}",
            d.day,
            fmt_hms(d.seconds),
            mi,
            d.kcal,
            avg_mph,
            d.max_kmh / ftms::KMH_PER_MPH,
            d.sessions,
            if d.sessions == 1 { "" } else { "s" },
        );
    }
    let hours = stats::hourly_today(&conn)?;
    if !hours.is_empty() {
        println!("Today by hour:");
        for h in &hours {
            println!(
                "  {}  {:>8}  {:>5.2} mi  {:>5.0} kcal",
                h.hour,
                fmt_hms(h.seconds),
                h.meters as f64 / 1609.344,
                h.kcal
            );
        }
    }
    Ok(())
}

async fn cli_main(cmd: Command) -> Result<()> {
    let line = match &cmd {
        Command::Menubar | Command::Stats { .. } => unreachable!(),
        Command::Start => "start".to_string(),
        Command::Stop => "stop".to_string(),
        Command::Pause => "pause".to_string(),
        Command::Speed { mph } => format!("speed {mph}"),
        Command::Bump { delta } => format!("bump {delta}"),
        Command::Connect { state } => format!("connect {state}"),
        Command::Status => "status".to_string(),
        Command::Info => "info".to_string(),
    };
    if let Some(reply) = ipc::request(&line).await? {
        println!("{reply}");
        return Ok(());
    }
    if matches!(cmd, Command::Connect { .. }) {
        anyhow::bail!("the menubar app is not running — nothing to enable or disable");
    }
    direct(cmd).await
}

/// One-shot BLE connection for when the menubar app is not running.
async fn direct(cmd: Command) -> Result<()> {
    eprintln!("Menubar app not running — connecting to {} directly…", ftms::NAME);
    let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel::<ftms::Data>();
    let (session, _disconnected) = ble::Session::connect(Duration::from_secs(20), move |d| {
        let _ = data_tx.send(d);
    })
    .await?;

    match cmd {
        Command::Menubar | Command::Connect { .. } | Command::Stats { .. } => unreachable!(),
        Command::Start => println!("start: {}", session.command(ftms::OP_START, &[]).await?),
        Command::Stop => println!(
            "stop: {}",
            session
                .command(ftms::OP_STOP_PAUSE, &[ftms::PARAM_STOP])
                .await?
        ),
        Command::Pause => println!(
            "pause: {}",
            session
                .command(ftms::OP_STOP_PAUSE, &[ftms::PARAM_PAUSE])
                .await?
        ),
        Command::Speed { mph } => println!("{}", set_speed(&session, mph).await?),
        Command::Bump { delta } => {
            let d = recv_data(&mut data_rx, Duration::from_secs(5)).await?;
            let base = (d.kmh.unwrap_or(0.0) / ftms::KMH_PER_MPH * 10.0).round() / 10.0;
            let mph = ((base + delta) * 10.0).round() / 10.0;
            println!("{}", set_speed(&session, mph.clamp(MIN_MPH, MAX_MPH)).await?);
        }
        Command::Status => {
            // The elapsed-time counter ticks once per second while running
            // and freezes when paused or stopped; watch it briefly.
            let first = recv_data(&mut data_rx, Duration::from_secs(5)).await?;
            tokio::time::sleep(Duration::from_millis(2800)).await;
            let mut last = first.clone();
            while let Ok(d) = data_rx.try_recv() {
                last = d;
            }
            let running = match (first.secs, last.secs) {
                (Some(a), Some(b)) => a != b,
                _ => last.kmh.unwrap_or(0.0) > 0.0,
            };
            let kmh = last.kmh.unwrap_or(0.0);
            let state = if running {
                "running"
            } else if kmh > 0.0 {
                "paused"
            } else {
                "stopped"
            };
            let show = if running { kmh } else { 0.0 };
            println!(
                "{state} — {:.2} mph ({show:.2} km/h)",
                show / ftms::KMH_PER_MPH
            );
            if let Some(secs) = last.secs {
                println!("time: {}:{:02}", secs / 60, secs % 60);
            }
            if let Some(m) = last.dist_m {
                println!("dist: {m} m");
            }
        }
        Command::Info => println!("{}", session.info().await?),
    }
    Ok(())
}

async fn set_speed(session: &ble::Session, mph: f64) -> Result<String> {
    let raw = (mph * 100.0).round() as u16;
    let r = session
        .command(ftms::OP_SET_SPEED, &raw.to_le_bytes())
        .await?;
    Ok(format!(
        "speed {mph:.1} mph ({:.1} km/h): {r}",
        mph * ftms::KMH_PER_MPH
    ))
}

async fn recv_data(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ftms::Data>,
    timeout: Duration,
) -> Result<ftms::Data> {
    tokio::time::timeout(timeout, rx.recv())
        .await
        .context("no treadmill data received")?
        .context("disconnected")
}
