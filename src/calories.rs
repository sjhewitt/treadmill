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

impl Load {
    /// Estimated kcal for `secs` of belt movement at `kmh`.
    pub fn kcal(&self, kmh: f64, secs: f64) -> f64 {
        kcal_per_min(kmh, self.body_kg + self.vest_kg, self.grade) * secs / 60.0
    }
}

/// Gross energy expenditure in kcal/min. The equations give VO2 per kg of
/// moved mass, so a vest counts the same as body weight.
pub fn kcal_per_min(kmh: f64, kg: f64, grade: f64) -> f64 {
    let m_min = kmh * 1000.0 / 60.0;
    let mph = kmh / ftms::KMH_PER_MPH;
    let walk = 3.5 + 0.1 * m_min + 1.8 * m_min * grade;
    let run = 3.5 + 0.2 * m_min + 0.9 * m_min * grade;
    let vo2 = if mph <= 3.7 {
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
    // VO2 is ml O2/kg/min; about 5 kcal burn per litre of O2.
    vo2 * kg / 1000.0 * 5.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_treadmill_py() {
        // 3.0 mph, 180 lb, 10% grade: python gives 10.63 kcal/min.
        let k = kcal_per_min(3.0 * ftms::KMH_PER_MPH, 180.0 * KG_PER_LB, 0.10);
        assert!((k - 10.63).abs() < 0.01, "{k}");
    }

    #[test]
    fn vest_adds_proportionally() {
        let bare = Load { body_kg: 80.0, vest_kg: 0.0, grade: 0.1 };
        let vest = Load { vest_kg: 8.0, ..bare };
        let (a, b) = (bare.kcal(4.8, 60.0), vest.kcal(4.8, 60.0));
        assert!((b / a - 1.1).abs() < 1e-9);
    }
}
