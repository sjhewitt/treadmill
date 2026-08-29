//! Unix-socket IPC. The menubar app owns the only BLE connection to the
//! treadmill, so terminal commands go through the app when it is running.
//! Protocol: one request line per connection, reply is UTF-8 until EOF.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::actor::{Cmd, CmdKind};

pub fn socket_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".treadmill.sock")
}

pub fn parse(line: &str) -> Result<CmdKind> {
    let mut it = line.split_whitespace();
    let value = |it: &mut dyn Iterator<Item = &str>, what: &str| -> Result<f64> {
        it.next()
            .with_context(|| format!("{what} needs a value"))?
            .parse::<f64>()
            .context("not a number")
    };
    Ok(match it.next() {
        Some("start") => CmdKind::Start,
        Some("stop") => CmdKind::Stop,
        Some("pause") => CmdKind::Pause,
        Some("status") => CmdKind::Status,
        Some("info") => CmdKind::Info,
        Some("connect") => match it.next() {
            Some("on") => CmdKind::SetEnabled(true),
            Some("off") => CmdKind::SetEnabled(false),
            Some("watch") => CmdKind::IdleDisable,
            other => bail!("connect needs on|off|watch, got {other:?}"),
        },
        Some("speed") => CmdKind::SetSpeed(value(&mut it, "speed")?),
        Some("bump") => CmdKind::Bump(value(&mut it, "bump")?),
        other => bail!("unknown command {other:?}"),
    })
}

pub async fn serve(tx: mpsc::UnboundedSender<Cmd>) -> Result<()> {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("bind {}", path.display()))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let tx = tx.clone();
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            if BufReader::new(r).read_line(&mut line).await.is_err() {
                return;
            }
            let reply = match parse(line.trim()) {
                Err(e) => format!("error: {e}"),
                Ok(kind) => {
                    let (rtx, rrx) = oneshot::channel();
                    if tx.send(Cmd { kind, reply: Some(rtx) }).is_err() {
                        "app is shutting down".into()
                    } else {
                        rrx.await.unwrap_or_else(|_| "no reply".into())
                    }
                }
            };
            let _ = w.write_all(reply.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
        });
    }
}

/// Send one command to a running menubar app.
/// Ok(None) means no app is listening; the caller should connect directly.
pub async fn request(line: &str) -> Result<Option<String>> {
    let mut stream = match UnixStream::connect(socket_path()).await {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    stream.write_all(line.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    Ok(Some(reply.trim_end().to_string()))
}
