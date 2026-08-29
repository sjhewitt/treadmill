//! BLE session: scan, connect, and talk to the FTMS control point.

use std::time::Duration;

use std::pin::Pin;

use anyhow::{bail, Context, Result};
use btleplug::api::{
    Central, CentralEvent, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use futures::{Stream, StreamExt};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::ftms;

pub struct Session {
    peripheral: Peripheral,
    chars: Vec<Characteristic>,
    control: Characteristic,
    // Control-point indications arrive here; command() holds the lock so
    // commands serialize and each response pairs with its own write.
    resp_rx: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

impl Session {
    /// Scan for the treadmill, connect, subscribe, and request control.
    /// `on_data` runs for every Treadmill Data notification. The returned
    /// receiver fires when the notification stream ends (disconnect).
    pub async fn connect(
        scan_timeout: Duration,
        mut on_data: impl FnMut(ftms::Data) + Send + 'static,
    ) -> Result<(Self, oneshot::Receiver<()>)> {
        let manager = Manager::new().await?;
        let adapter = manager
            .adapters()
            .await?
            .into_iter()
            .next()
            .context("no Bluetooth adapter")?;
        adapter.start_scan(ScanFilter::default()).await?;
        let peripheral = find_by_name(&adapter, scan_timeout).await;
        adapter.stop_scan().await.ok();
        let peripheral = peripheral?;

        peripheral.connect().await?;
        peripheral.discover_services().await?;
        let chars: Vec<Characteristic> = peripheral.characteristics().into_iter().collect();
        let control = chars
            .iter()
            .find(|c| c.uuid == ftms::CONTROL_POINT)
            .context("no FTMS control point — not an FTMS device?")?
            .clone();
        let data_char = chars.iter().find(|c| c.uuid == ftms::TREADMILL_DATA).cloned();

        peripheral.subscribe(&control).await?;
        if let Some(dc) = &data_char {
            peripheral.subscribe(dc).await?;
        }

        let mut notifications = peripheral.notifications().await?;
        let (resp_tx, resp_rx) = mpsc::unbounded_channel();
        let (disc_tx, disc_rx) = oneshot::channel();
        tokio::spawn(async move {
            while let Some(n) = notifications.next().await {
                if n.uuid == ftms::CONTROL_POINT {
                    let _ = resp_tx.send(n.value);
                } else if n.uuid == ftms::TREADMILL_DATA {
                    on_data(ftms::parse_treadmill_data(&n.value));
                }
            }
            let _ = disc_tx.send(());
        });

        let session = Session {
            peripheral,
            chars,
            control,
            resp_rx: Mutex::new(resp_rx),
        };
        let granted = session.command(ftms::OP_REQUEST_CONTROL, &[]).await?;
        if granted != "SUCCESS" {
            eprintln!("request control: {granted}");
        }
        Ok((session, disc_rx))
    }

    /// Drop the BLE connection so another central can take the treadmill.
    pub async fn disconnect(&self) {
        let _ = self.peripheral.disconnect().await;
    }

    /// Write an opcode to the control point and wait for its indication.
    pub async fn command(&self, opcode: u8, params: &[u8]) -> Result<String> {
        let mut rx = self.resp_rx.lock().await;
        while rx.try_recv().is_ok() {} // drop stale responses
        let mut buf = vec![opcode];
        buf.extend_from_slice(params);
        self.peripheral
            .write(&self.control, &buf, WriteType::WithResponse)
            .await?;
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Err(_) => Ok("NO RESPONSE".into()),
            Ok(None) => bail!("disconnected"),
            Ok(Some(data)) => {
                if data.len() >= 3 && data[0] == 0x80 && data[1] == opcode {
                    Ok(ftms::result_name(data[2]))
                } else {
                    Ok(format!("unexpected: {data:02x?}"))
                }
            }
        }
    }

    /// Device info plus the supported speed range.
    pub async fn info(&self) -> Result<String> {
        let mut out = String::new();
        for (label, uuid) in [
            ("Manufacturer", ftms::MANUFACTURER),
            ("Model", ftms::MODEL),
            ("Serial", ftms::SERIAL),
        ] {
            if let Some(c) = self.chars.iter().find(|c| c.uuid == uuid) {
                if let Ok(v) = self.peripheral.read(c).await {
                    out += &format!("{label}: {}\n", String::from_utf8_lossy(&v));
                }
            }
        }
        if let Some(c) = self.chars.iter().find(|c| c.uuid == ftms::SPEED_RANGE) {
            let raw = self.peripheral.read(c).await?;
            if raw.len() >= 6 {
                let f = |i: usize| u16::from_le_bytes([raw[i], raw[i + 1]]) as f64 / 100.0;
                // Range is reported in the same mph-mislabeled units as Set Target Speed.
                out += &format!(
                    "Speed range: {:.1}–{:.1} mph, step {:.2}",
                    f(0),
                    f(2),
                    f(4)
                );
            }
        }
        Ok(out.trim_end().to_string())
    }
}

/// Passive advertisement watch. The treadmill advertises continuously while
/// it is powered on and no central holds it, and its advertisement payload is
/// static, so the only signal here is presence — but that is enough to notice
/// it waking up. No connection is made, so the machine stays free.
pub struct Watch {
    adapter: Adapter,
    events: Pin<Box<dyn Stream<Item = CentralEvent> + Send>>,
    our_id: Option<PeripheralId>,
}

impl Watch {
    pub async fn start() -> Result<Self> {
        let manager = Manager::new().await?;
        let adapter = manager
            .adapters()
            .await?
            .into_iter()
            .next()
            .context("no Bluetooth adapter")?;
        let events = adapter.events().await?;
        adapter.start_scan(ScanFilter::default()).await?;
        Ok(Watch {
            adapter,
            events,
            our_id: None,
        })
    }

    /// Wait for the next advertisement from the treadmill.
    /// None means the event stream ended.
    pub async fn next_sighting(&mut self) -> Option<()> {
        loop {
            let ev = self.events.next().await?;
            let id = match ev {
                CentralEvent::DeviceDiscovered(id)
                | CentralEvent::DeviceUpdated(id)
                | CentralEvent::ManufacturerDataAdvertisement { id, .. }
                | CentralEvent::ServiceDataAdvertisement { id, .. }
                | CentralEvent::ServicesAdvertisement { id, .. } => id,
                _ => continue,
            };
            if let Some(ours) = &self.our_id {
                if *ours == id {
                    return Some(());
                }
                continue;
            }
            let Ok(p) = self.adapter.peripheral(&id).await else {
                continue;
            };
            if let Ok(Some(props)) = p.properties().await {
                if props.local_name.as_deref() == Some(ftms::NAME) {
                    self.our_id = Some(id);
                    return Some(());
                }
            }
        }
    }

    pub async fn stop(&mut self) {
        let _ = self.adapter.stop_scan().await;
    }
}

async fn find_by_name(
    adapter: &btleplug::platform::Adapter,
    timeout: Duration,
) -> Result<Peripheral> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        for p in adapter.peripherals().await? {
            if let Ok(Some(props)) = p.properties().await {
                if props.local_name.as_deref() == Some(ftms::NAME) {
                    return Ok(p);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    bail!("'{}' not found — is it on and disconnected from the phone app?", ftms::NAME)
}
