//! FTMS protocol constants and parsing for the FS-846344.

use uuid::Uuid;

pub const NAME: &str = "FS-846344";
pub const KMH_PER_MPH: f64 = 1.60934;

pub const TREADMILL_DATA: Uuid = Uuid::from_u128(0x00002acd_0000_1000_8000_00805f9b34fb);
pub const CONTROL_POINT: Uuid = Uuid::from_u128(0x00002ad9_0000_1000_8000_00805f9b34fb);
pub const SPEED_RANGE: Uuid = Uuid::from_u128(0x00002ad4_0000_1000_8000_00805f9b34fb);
pub const MANUFACTURER: Uuid = Uuid::from_u128(0x00002a29_0000_1000_8000_00805f9b34fb);
pub const MODEL: Uuid = Uuid::from_u128(0x00002a24_0000_1000_8000_00805f9b34fb);
pub const SERIAL: Uuid = Uuid::from_u128(0x00002a25_0000_1000_8000_00805f9b34fb);

pub const OP_REQUEST_CONTROL: u8 = 0x00;
pub const OP_SET_SPEED: u8 = 0x02;
pub const OP_START: u8 = 0x07;
pub const OP_STOP_PAUSE: u8 = 0x08;
pub const PARAM_STOP: u8 = 0x01;
pub const PARAM_PAUSE: u8 = 0x02;

pub fn result_name(code: u8) -> String {
    match code {
        1 => "SUCCESS".into(),
        2 => "OP CODE NOT SUPPORTED".into(),
        3 => "INVALID PARAMETER".into(),
        4 => "OPERATION FAILED".into(),
        5 => "CONTROL NOT PERMITTED".into(),
        _ => format!("code {code}"),
    }
}

/// Fields decoded from a Treadmill Data (0x2ACD) notification.
#[derive(Clone, Debug, Default)]
pub struct Data {
    pub kmh: Option<f64>,
    pub dist_m: Option<u32>,
    pub machine_kcal: Option<u16>,
    pub hr: Option<u8>,
    pub secs: Option<u16>,
}

fn r_u8(d: &[u8], o: &mut usize) -> Option<u8> {
    let v = *d.get(*o)?;
    *o += 1;
    Some(v)
}

fn r_u16(d: &[u8], o: &mut usize) -> Option<u16> {
    let v = d.get(*o..*o + 2)?;
    *o += 2;
    Some(u16::from_le_bytes([v[0], v[1]]))
}

fn r_u24(d: &[u8], o: &mut usize) -> Option<u32> {
    let v = d.get(*o..*o + 3)?;
    *o += 3;
    Some(u32::from_le_bytes([v[0], v[1], v[2], 0]))
}

fn skip(d: &[u8], o: &mut usize, n: usize) -> Option<()> {
    if *o + n <= d.len() {
        *o += n;
        Some(())
    } else {
        None
    }
}

pub fn parse_treadmill_data(d: &[u8]) -> Data {
    let mut out = Data::default();
    let mut o = 0usize;
    // A truncated packet stops the parse; fields decoded so far are kept.
    let _ = (|| -> Option<()> {
        let flags = r_u16(d, &mut o)?;
        if flags & 0x0001 == 0 {
            // instantaneous speed present (0.01 km/h per the FTMS spec)
            out.kmh = Some(r_u16(d, &mut o)? as f64 / 100.0);
        }
        if flags & 0x0002 != 0 {
            skip(d, &mut o, 2)?; // average speed
        }
        if flags & 0x0004 != 0 {
            out.dist_m = Some(r_u24(d, &mut o)?); // total distance
        }
        if flags & 0x0008 != 0 {
            skip(d, &mut o, 4)?; // inclination + ramp (this machine always reports 0)
        }
        if flags & 0x0010 != 0 {
            skip(d, &mut o, 4)?; // elevation gain
        }
        if flags & 0x0020 != 0 {
            skip(d, &mut o, 1)?; // instantaneous pace
        }
        if flags & 0x0040 != 0 {
            skip(d, &mut o, 1)?; // average pace
        }
        if flags & 0x0080 != 0 {
            // expended energy: total kcal, per-hour, per-minute
            let kcal = r_u16(d, &mut o)?;
            skip(d, &mut o, 3)?;
            if kcal != 0xFFFF {
                out.machine_kcal = Some(kcal);
            }
        }
        if flags & 0x0100 != 0 {
            let hr = r_u8(d, &mut o)?;
            if hr != 0 {
                out.hr = Some(hr);
            }
        }
        if flags & 0x0200 != 0 {
            skip(d, &mut o, 1)?; // metabolic equivalent
        }
        if flags & 0x0400 != 0 {
            out.secs = Some(r_u16(d, &mut o)?); // elapsed time, seconds
        }
        Some(())
    })();
    out
}
