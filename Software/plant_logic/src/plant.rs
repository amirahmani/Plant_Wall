//! Per-plant user settings (set in MENU > PROFILE): water target, light hours,
//! and the pot size learned in MENU > RELEARN. Plus the daily grow light schedule.
//!
//! Grow lights: each pod's light hours start at the WATER TIME every day, so the
//! lights come on together with the watering run. Whether a light is on is worked
//! out from the time alone (no timer that has to be started), so after a power
//! loss or any restart a light whose hours are still running comes straight back on.

use crate::params::*;

pub const SECONDS_PER_DAY: u32 = 86_400;

// Water setting = target soil moisture %, set in steps of 10%.
// 0% = OFF (that pod is never watered automatically).
// 90% is the max: 100% is the "fully wet" calibration point and can't be reached reliably.
pub const WATER_STEP: u8 = 10;
pub const WATER_MAX: u8 = 90;
pub const WATER_DEFAULT: u8 = 50;

// Light setting = hours of grow light per day, 0 (OFF) to 24, in 1 h steps.
pub const LIGHT_MAX_H: u8 = 24;

/// Pot size: mL of water that raise the soil reading by 1 %.
/// 0 = never learned: P_POT_ML_PER_PCT is used.
pub const POT_UNLEARNED: u8 = 0;

/// Everything the user sets for one plant.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PlantCfg {
    pub water: u8,      // target moisture %, 0 = OFF
    pub light_h: u8,    // grow light hours per day, 0 = OFF
    pub ml_per_pct: u8, // learned pot size, POT_UNLEARNED = use the default
}

impl PlantCfg {
    pub const DEFAULT: PlantCfg = PlantCfg { water: WATER_DEFAULT, light_h: P_LIGHT_DEFAULT_H, ml_per_pct: POT_UNLEARNED };

    /// Pot size used for dosing: learned, or the default for a large pot
    pub fn pot_ml_per_pct(&self) -> u8 {
        if self.ml_per_pct == POT_UNLEARNED {
            P_POT_ML_PER_PCT
        } else {
            self.ml_per_pct
        }
    }
}

/// Target one step up, stops at WATER_MAX
pub fn water_up(target: u8) -> u8 {
    (target + WATER_STEP).min(WATER_MAX)
}

/// Target one step down, stops at 0 (OFF)
pub fn water_down(target: u8) -> u8 {
    target.saturating_sub(WATER_STEP)
}

/// Light one hour more, stops at 24 h
pub fn light_up(hours: u8) -> u8 {
    (hours + 1).min(LIGHT_MAX_H)
}

/// Light one hour less, stops at 0 (OFF)
pub fn light_down(hours: u8) -> u8 {
    hours.saturating_sub(1)
}

/// Is `now` (seconds into the day) inside the daily window that starts at
/// `start` and lasts `len` seconds? Handles windows that cross midnight.
pub fn in_daily_window(now: u32, start: u32, len: u32) -> bool {
    (now + SECONDS_PER_DAY - start) % SECONDS_PER_DAY < len
}

/// The clock the grow lights run on: (now, start of the light hours), both in
/// seconds of the day.
/// - Clock set (`tod` = Some): the light hours start at the WATER TIME.
/// - Clock not set (lost on power loss): there is no time of day, so the light
///   hours start at power-up, which is also when the fallback watering run starts.
pub fn light_clock(tod: Option<u32>, uptime_s: u32, water_time: (u8, u8)) -> (u32, u32) {
    match tod {
        Some(t) => (t % SECONDS_PER_DAY, water_time.0 as u32 * 3600 + water_time.1 as u32 * 60),
        None => (uptime_s % SECONDS_PER_DAY, 0),
    }
}

/// A grow light right now (for the switch and the main screen)
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Light {
    NoPod,          // pod not installed: light stays off
    Off,            // light hours set to OFF in PROFILE
    AllDay,         // 24 h: always on
    On { left_s: u32 },   // on, this many seconds of light left today
    Wait { in_s: u32 },   // off, comes on in this many seconds
}

impl Light {
    pub fn is_on(self) -> bool {
        matches!(self, Light::AllDay | Light::On { .. })
    }
}

/// Grow light state from the light clock (`light_clock`) and the pod's light hours
pub fn light_state(installed: bool, now: u32, start: u32, light_h: u8) -> Light {
    let len = light_h as u32 * 3600;
    let into = (now + SECONDS_PER_DAY - start) % SECONDS_PER_DAY; // time since the light hours started
    if !installed {
        Light::NoPod
    } else if light_h == 0 {
        Light::Off
    } else if len >= SECONDS_PER_DAY {
        Light::AllDay
    } else if into < len {
        Light::On { left_s: len - into }
    } else {
        Light::Wait { in_s: SECONDS_PER_DAY - into }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u32 = 3600;

    #[test]
    fn water_up_stops_at_max() {
        assert_eq!(water_up(80), 90);
        assert_eq!(water_up(WATER_MAX), WATER_MAX);
    }

    #[test]
    fn water_down_stops_at_off() {
        assert_eq!(water_down(10), 0);
        assert_eq!(water_down(0), 0);
    }

    #[test]
    fn light_steps_one_hour_between_off_and_24() {
        assert_eq!(light_up(12), 13);
        assert_eq!(light_up(LIGHT_MAX_H), LIGHT_MAX_H);
        assert_eq!(light_down(1), 0); // OFF
        assert_eq!(light_down(0), 0);
    }

    #[test]
    fn new_plant_starts_at_12_h_light_and_the_default_pot() {
        assert_eq!(PlantCfg::DEFAULT.light_h, 12);
        assert_eq!(PlantCfg::DEFAULT.pot_ml_per_pct(), P_POT_ML_PER_PCT);
    }

    #[test]
    fn learned_pot_size_replaces_the_default() {
        let cfg = PlantCfg { ml_per_pct: 7, ..PlantCfg::DEFAULT };
        assert_eq!(cfg.pot_ml_per_pct(), 7);
    }

    #[test]
    fn window_simple() {
        assert!(in_daily_window(8 * H, 7 * H, 10 * H));
        assert!(in_daily_window(7 * H, 7 * H, 10 * H)); // start is inclusive
        assert!(!in_daily_window(6 * H, 7 * H, 10 * H));
        assert!(!in_daily_window(17 * H, 7 * H, 10 * H)); // end is exclusive
    }

    #[test]
    fn window_crossing_midnight() {
        // lights on at 20:00 for 6 h -> off at 02:00
        assert!(in_daily_window(23 * H, 20 * H, 6 * H));
        assert!(in_daily_window(H, 20 * H, 6 * H));
        assert!(!in_daily_window(3 * H, 20 * H, 6 * H));
    }

    #[test]
    fn zero_hour_window_is_always_off() {
        for h in 0..24 {
            assert!(!in_daily_window(h * H, 7 * H, 0));
        }
    }

    #[test]
    fn full_day_window_is_always_on() {
        for h in 0..24 {
            assert!(in_daily_window(h * H, 7 * H, 24 * H));
        }
    }

    // ---- grow light schedule ----
    const M: u32 = 60;

    /// Light state with the clock set: water time `wt`, now `now`
    fn at(now: u32, wt: (u8, u8), light_h: u8) -> Light {
        let (n, s) = light_clock(Some(now), 0, wt);
        light_state(true, n, s, light_h)
    }

    #[test]
    fn lights_start_at_the_water_time() {
        assert_eq!(at(9 * H - 1, (9, 0), 12), Light::Wait { in_s: 1 });
        assert_eq!(at(9 * H, (9, 0), 12), Light::On { left_s: 12 * H });
        assert_eq!(at(21 * H - 1, (9, 0), 12), Light::On { left_s: 1 });
        assert_eq!(at(21 * H, (9, 0), 12), Light::Wait { in_s: 12 * H });
    }

    #[test]
    fn lights_follow_minutes_of_the_water_time() {
        assert!(!at(18 * H + 29 * M, (18, 30), 2).is_on());
        assert!(at(18 * H + 30 * M, (18, 30), 2).is_on());
        assert!(at(20 * H + 29 * M, (18, 30), 2).is_on());
        assert!(!at(20 * H + 30 * M, (18, 30), 2).is_on());
    }

    #[test]
    fn lights_on_while_soaking_after_an_evening_watering() {
        // Water time 20:00 (lights used to start at a fixed 06:00 and stayed off here)
        assert_eq!(at(20 * H + 5 * M, (20, 0), 12), Light::On { left_s: 12 * H - 5 * M });
    }

    #[test]
    fn light_hours_can_run_past_midnight() {
        assert!(at(23 * H, (20, 0), 8).is_on());
        assert_eq!(at(3 * H, (20, 0), 8), Light::On { left_s: H });
        assert_eq!(at(4 * H, (20, 0), 8), Light::Wait { in_s: 16 * H });
    }

    #[test]
    fn restart_inside_the_light_hours_turns_the_light_straight_back_on() {
        // Nothing is remembered: the same time always gives the same answer,
        // whether the board has been running all day or just restarted.
        for now in [9 * H, 10 * H, 15 * H + 17 * M, 20 * H + 59 * M] {
            assert!(at(now, (9, 0), 12).is_on(), "{now}");
        }
    }

    #[test]
    fn clock_lost_lights_start_at_power_up() {
        // Clock lost in a power loss: light hours count from power-up
        let light = |uptime: u32| {
            let (n, s) = light_clock(None, uptime, (9, 0));
            light_state(true, n, s, 12)
        };
        assert_eq!(light(0), Light::On { left_s: 12 * H });
        assert!(light(12 * H - 1).is_on());
        assert_eq!(light(12 * H), Light::Wait { in_s: 12 * H });
        assert!(light(24 * H).is_on()); // and again the next day
    }

    #[test]
    fn light_off_all_day_and_no_pod() {
        assert_eq!(at(10 * H, (9, 0), 0), Light::Off);
        assert_eq!(at(3 * H, (9, 0), 24), Light::AllDay);
        assert!(Light::AllDay.is_on());
        assert!(!Light::Off.is_on());
        let (n, s) = light_clock(Some(10 * H), 0, (9, 0));
        assert_eq!(light_state(false, n, s, 12), Light::NoPod);
        assert!(!Light::NoPod.is_on());
    }

    #[test]
    fn light_countdown_always_adds_up_to_a_day() {
        for light_h in 1..24u8 {
            for now in (0..SECONDS_PER_DAY).step_by(397) {
                match at(now, (7, 45), light_h) {
                    Light::On { left_s } => assert!(left_s > 0 && left_s <= light_h as u32 * H),
                    Light::Wait { in_s } => assert!(in_s > 0 && in_s <= (24 - light_h as u32) * H),
                    other => panic!("{other:?} at {now} s, {light_h} h"),
                }
            }
        }
    }
}
