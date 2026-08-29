//! Probe: dump BLE advertisement events from the treadmill without
//! connecting, deduplicated per channel so changes stand out. Every changed
//! value prints with the byte positions that differ from the previous one.
//!
//!   cargo run --example advwatch [seconds]
//!
//! Run it and press start/stop on the machine or remote; any state the
//! advertisements carry shows up as a changed line.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use btleplug::api::{Central, CentralEvent, Manager as _, Peripheral as _, ScanFilter};
use btleplug::platform::Manager;
use futures::StreamExt;

const NAME: &str = "FS-846344";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

/// Which space-separated hex bytes differ between two renderings.
fn diff_note(old: &str, new: &str) -> String {
    let o: Vec<&str> = old.split(' ').collect();
    let n: Vec<&str> = new.split(' ').collect();
    if o.len() != n.len() {
        return format!("  [length {} → {}]", o.len(), n.len());
    }
    let changed: Vec<String> = o
        .iter()
        .zip(&n)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, _)| i.to_string())
        .collect();
    if changed.is_empty() {
        String::new()
    } else {
        format!("  [byte {} changed]", changed.join(","))
    }
}

/// Print `chan: val` only when the value changes; count repeats so the
/// previous value and how long it held are shown next to the change.
fn emit(last: &mut HashMap<String, (String, u64)>, t0: Instant, chan: &str, val: String) {
    let stamp = format!("{:6.1}s", t0.elapsed().as_secs_f64());
    match last.get_mut(chan) {
        Some((v, n)) if *v == val => *n += 1,
        Some((v, n)) => {
            println!("{stamp}  {chan}: {val}{}  (was ×{n}: {v})", diff_note(v, &val));
            *v = val;
            *n = 1;
        }
        None => {
            println!("{stamp}  {chan}: {val}");
            last.insert(chan.to_string(), (val, 1));
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let manager = Manager::new().await?;
    let adapter = manager.adapters().await?.into_iter().next().expect("no adapter");
    let mut events = adapter.events().await?;
    adapter.start_scan(ScanFilter::default()).await?;
    println!("watching {NAME} for {secs}s — press start/stop on the machine now…");
    println!("(a line prints only when its channel's value changes)");

    let t0 = Instant::now();
    let mut ours: Option<btleplug::platform::PeripheralId> = None;
    let mut last: HashMap<String, (String, u64)> = HashMap::new();
    let mut tick_events = 0u64;
    let mut last_rssi: Option<i16> = None;
    let deadline = tokio::time::sleep(Duration::from_secs(secs));
    tokio::pin!(deadline);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
    heartbeat.tick().await; // discard the immediate first tick

    loop {
        let ev = tokio::select! {
            _ = &mut deadline => break,
            _ = heartbeat.tick() => {
                if ours.is_some() {
                    println!(
                        "{:6.1}s  · {tick_events} adv events in last 5s, rssi {}",
                        t0.elapsed().as_secs_f64(),
                        last_rssi.map_or("?".into(), |r| r.to_string()),
                    );
                    tick_events = 0;
                }
                continue;
            }
            ev = events.next() => match ev { Some(e) => e, None => break },
        };
        let id = match &ev {
            CentralEvent::DeviceDiscovered(id)
            | CentralEvent::DeviceUpdated(id)
            | CentralEvent::DeviceConnected(id)
            | CentralEvent::DeviceDisconnected(id)
            | CentralEvent::ManufacturerDataAdvertisement { id, .. }
            | CentralEvent::ServiceDataAdvertisement { id, .. }
            | CentralEvent::ServicesAdvertisement { id, .. } => id.clone(),
            other => {
                println!("{:6.1}s  ?? {other:?}", t0.elapsed().as_secs_f64());
                continue;
            }
        };
        if ours.is_none() {
            if let Ok(p) = adapter.peripheral(&id).await {
                if let Ok(Some(props)) = p.properties().await {
                    if props.local_name.as_deref() == Some(NAME) {
                        ours = Some(id.clone());
                        println!("{:6.1}s  found {NAME}", t0.elapsed().as_secs_f64());
                    }
                }
            }
        }
        if ours.as_ref() != Some(&id) {
            continue;
        }
        tick_events += 1;

        // Payloads carried by the event itself.
        match &ev {
            CentralEvent::ManufacturerDataAdvertisement { manufacturer_data, .. } => {
                for (k, v) in manufacturer_data {
                    emit(&mut last, t0, &format!("event mfg {k:04x}"), hex(v));
                }
            }
            CentralEvent::ServiceDataAdvertisement { service_data, .. } => {
                for (k, v) in service_data {
                    emit(&mut last, t0, &format!("event svc {k}"), hex(v));
                }
            }
            CentralEvent::ServicesAdvertisement { services, .. } => {
                emit(&mut last, t0, "event services", format!("{services:?}"));
            }
            CentralEvent::DeviceConnected(_) => {
                println!("{:6.1}s  ** CONNECTED", t0.elapsed().as_secs_f64());
            }
            CentralEvent::DeviceDisconnected(_) => {
                println!("{:6.1}s  ** DISCONNECTED", t0.elapsed().as_secs_f64());
            }
            _ => {}
        }

        // The OS-cached view of the same device; sometimes carries fields
        // the individual events do not.
        if let Ok(p) = adapter.peripheral(&id).await {
            if let Ok(Some(props)) = p.properties().await {
                last_rssi = props.rssi;
                emit(
                    &mut last,
                    t0,
                    "name",
                    props.local_name.unwrap_or_else(|| "?".into()),
                );
                if let Some(tx) = props.tx_power_level {
                    emit(&mut last, t0, "tx_power", tx.to_string());
                }
                for (k, v) in &props.manufacturer_data {
                    emit(&mut last, t0, &format!("props mfg {k:04x}"), hex(v));
                }
                for (k, v) in &props.service_data {
                    emit(&mut last, t0, &format!("props svc {k}"), hex(v));
                }
                emit(&mut last, t0, "props services", format!("{:?}", props.services));
            }
        }
    }
    adapter.stop_scan().await.ok();
    if ours.is_none() {
        println!("not seen — machine off, asleep, or connected to another central");
    }
    Ok(())
}
