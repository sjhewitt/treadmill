//! Calorie estimate from belt speed, carried weight, and incline, via the
//! ACSM walking and running equations (the same model as treadmill.py).
//! The machine keeps its own count, but it cannot know about a weighted
//! vest, so the stats use this estimate instead.

use crate::ftms;

pub const KG_PER_LB: f64 = 0.453_592_37;

/// What the walker carries up the belt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Load {
    pub body_kg: f64,
    /// 0 when the vest is off.
    pub vest_kg: f64,
    /// Belt incline as a fraction: 0.10 is 10%.
    pub grade: f64,
}

/// Resting VO2 in ml O2/kg/min (1 MET).
const REST_VO2: f64 = 3.5;
/// About 5 kcal burn per litre of O2.
const KCAL_PER_ML_O2: f64 = 0.005;

impl Load {
    /// Estimated kcal for `secs` of belt movement at `kmh`.
    pub fn kcal(&self, kmh: f64, secs: f64) -> f64 {
        kcal_per_min(kmh, self.body_kg, self.vest_kg, self.grade) * secs / 60.0
    }
}

/// Resting kcal/min for `kg` of body mass.
pub fn rest_kcal_per_min(kg: f64) -> f64 {
    REST_VO2 * kg * KCAL_PER_ML_O2
}

/// Gross energy expenditure in kcal/min. The equations give VO2 per kg as
/// a resting part plus a movement part. The resting part scales with body
/// mass only, and the movement part with all the moved mass, so a vest
/// adds to the movement part only.
pub fn kcal_per_min(kmh: f64, body_kg: f64, vest_kg: f64, grade: f64) -> f64 {
    let m_min = kmh * 1000.0 / 60.0;
    let mph = kmh / ftms::KMH_PER_MPH;
    let walk = 0.1 * m_min + 1.8 * m_min * grade;
    let run = 0.2 * m_min + 0.9 * m_min * grade;
    let move_vo2 = if mph <= 3.7 {
        // The walking equation is valid up to about 3.7 mph.
        walk
    } else if mph >= 5.0 {
        // The running equation is valid from about 5 mph.
        run
    } else {
        // Blend across the walk/run transition.
        let f = (mph - 3.7) / (5.0 - 3.7);
        walk * (1.0 - f) + run * f
    };
    rest_kcal_per_min(body_kg) + move_vo2 * (body_kg + vest_kg) * KCAL_PER_ML_O2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_treadmill_py() {
        // 3.0 mph, 180 lb, 10% grade: python gives 10.63 kcal/min.
        let k = kcal_per_min(3.0 * ftms::KMH_PER_MPH, 180.0 * KG_PER_LB, 0.0, 0.10);
        assert!((k - 10.63).abs() < 0.01, "{k}");
    }

    #[test]
    fn vest_adds_to_movement_only() {
        let bare = Load { body_kg: 80.0, vest_kg: 0.0, grade: 0.1 };
        let vest = Load { vest_kg: 8.0, ..bare };
        let (a, b) = (bare.kcal(4.8, 60.0), vest.kcal(4.8, 60.0));
        // 4.8 km/h is 80 m/min: movement VO2 is 0.1*80 + 1.8*80*0.1 = 22.4
        // ml/kg/min, and 8 kg of vest adds 22.4 * 8 * 0.005 kcal/min.
        assert!((b - a - 0.896).abs() < 1e-9, "{}", b - a);
    }
}
