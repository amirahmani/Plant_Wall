//! All saved settings, and how they turn into the payload bytes of a settings
//! record (record.rs) and back.
//!
//! Version 6 payload (54 bytes, 0xFF = not set):
//!   0..6    water target % per plant slot (6 slots)
//!   6..12   light hours per day per plant slot (0 = OFF)
//!   12..18  learned pot size per plant slot, mL per % (0xFF / 0 = not learned)
//!   18..20  daily watering time: hour, minute
//!   20..32  calibration LOW (dry) per sensor, u16 little-endian (6 sensors)
//!   32..44  calibration HI (wet) per sensor, u16 little-endian
//!   44..48  joystick center X, Y, u16 little-endian
//!   48..50  full flow, mL/min, u16 little-endian (0 / 0xFFFF = not learned)
//!   50..54  spare
//!
//! Version 5 was the same without the full flow, with 8 plant slots per block.
//! Older payloads (versions 2..4) were 16 plant cells followed by "extra" bytes
//! (water time, calibration for 8 sensors, joystick); `Settings::from_payload`
//! converts them all, so an update keeps everything the user had set.

use crate::joystick::{joy_center_ok, JOY_IDEAL_CENTER};
use crate::layout::{row_plant, MAX_PLANTS, PLANT_SLOTS, ROWS, SENSORS};
use crate::params::*;
use crate::plant::{PlantCfg, LIGHT_MAX_H, POT_UNLEARNED, WATER_MAX, WATER_STEP};
use crate::pump::{full_flow_lpm, FULL_FLOW_UNSET};
use crate::record::PAYLOAD;
use crate::sensors::{Cal, CAL_UNSET};

/// [row][plant]; only the first PLANTS_PER_ROW[row] entries are used
pub type Plants = [[PlantCfg; MAX_PLANTS]; ROWS];

/// Where each setting sits in a version 5 / 6 payload
struct Offsets {
    water: usize,
    light: usize,
    pot: usize,
    time: usize,
    dry: usize,
    wet: usize,
    joy: usize,
    flow: Option<usize>,
}

const V6: Offsets = Offsets { water: 0, light: 6, pot: 12, time: 18, dry: 20, wet: 32, joy: 44, flow: Some(48) };
const V5: Offsets = Offsets { water: 0, light: 8, pot: 16, time: 24, dry: 26, wet: 38, joy: 50, flow: None };
const _: () = assert!(PLANT_SLOTS <= 6, "settings record holds up to 6 plants");
const _: () = assert!(SENSORS <= 6, "settings record holds calibration for up to 6 sensors");
const _: () = assert!(48 + 2 <= PAYLOAD && V5.joy + 4 == PAYLOAD, "settings payload layout doesn't add up");

// Versions 2..4: 16 plant cells, then the extra bytes
const OLD_EXTRA_AT: usize = 16;
const OLD_DRY_AT: usize = OLD_EXTRA_AT + 2; // 8 sensors
const OLD_WET_AT: usize = OLD_EXTRA_AT + 18;
const OLD_JOY_AT: usize = OLD_EXTRA_AT + 34;
/// Hours of the old LOW / MED / HI light steps
const OLD_LIGHT_HOURS: [u8; 3] = [8, 12, 16];

pub const DEFAULT_WATER_TIME: (u8, u8) = (P_WATER_TIME_DEFAULT_H, P_WATER_TIME_DEFAULT_M);

/// Everything that is saved to flash
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
    pub plants: Plants,
    pub water_time: (u8, u8), // daily watering time (HH, MM)
    pub cal_dry: Cal,         // CALIBRATE menu values (CAL_UNSET = use params.dcm)
    pub cal_wet: Cal,
    pub joy_center: (u16, u16), // learned by RELEARN
    pub full_flow: u16,         // mL/min at full pump power (FULL_FLOW_UNSET = not learned yet)
}

impl Settings {
    pub const DEFAULT: Settings = Settings {
        plants: [[PlantCfg::DEFAULT; MAX_PLANTS]; ROWS],
        water_time: DEFAULT_WATER_TIME,
        cal_dry: [CAL_UNSET; SENSORS],
        cal_wet: [CAL_UNSET; SENSORS],
        joy_center: (JOY_IDEAL_CENTER, JOY_IDEAL_CENTER),
        full_flow: FULL_FLOW_UNSET,
    };

    /// Saved full flow, L/min
    pub fn full_flow_lpm(&self) -> Option<f32> {
        full_flow_lpm(self.full_flow)
    }

    pub fn plant(&self, idx: usize) -> &PlantCfg {
        let (r, p) = row_plant(idx);
        &self.plants[r][p]
    }

    pub fn plant_mut(&mut self, idx: usize) -> &mut PlantCfg {
        let (r, p) = row_plant(idx);
        &mut self.plants[r][p]
    }

    pub fn to_payload(&self) -> [u8; PAYLOAD] {
        let o = &V6;
        let mut b = [0xFF; PAYLOAD];
        for i in 0..PLANT_SLOTS {
            let cfg = self.plant(i);
            b[o.water + i] = cfg.water;
            b[o.light + i] = cfg.light_h;
            b[o.pot + i] = cfg.ml_per_pct;
        }
        b[o.time] = self.water_time.0;
        b[o.time + 1] = self.water_time.1;
        for i in 0..SENSORS {
            put_u16(&mut b, o.dry + 2 * i, self.cal_dry[i]);
            put_u16(&mut b, o.wet + 2 * i, self.cal_wet[i]);
        }
        put_u16(&mut b, o.joy, self.joy_center.0);
        put_u16(&mut b, o.joy + 2, self.joy_center.1);
        if let Some(at) = o.flow {
            put_u16(&mut b, at, self.full_flow);
        }
        b
    }

    /// Settings from a saved payload. Anything not set, or out of range, keeps its default.
    pub fn from_payload(b: &[u8; PAYLOAD], version: u8) -> Settings {
        let mut s = Settings::DEFAULT;
        if version >= 5 {
            let o = if version >= 6 { &V6 } else { &V5 };
            for i in 0..PLANT_SLOTS {
                let cfg = s.plant_mut(i);
                if b[o.water + i] <= WATER_MAX && b[o.water + i] % WATER_STEP == 0 {
                    cfg.water = b[o.water + i];
                }
                if b[o.light + i] <= LIGHT_MAX_H {
                    cfg.light_h = b[o.light + i];
                }
                if b[o.pot + i] != 0xFF {
                    cfg.ml_per_pct = b[o.pot + i];
                }
            }
            s.water_time = time_or_default(b[o.time], b[o.time + 1]);
            for i in 0..SENSORS {
                s.cal_dry[i] = get_u16(b, o.dry + 2 * i);
                s.cal_wet[i] = get_u16(b, o.wet + 2 * i);
            }
            s.joy_center = joy_or_default(get_u16(b, o.joy), get_u16(b, o.joy + 2));
            if let Some(at) = o.flow {
                let flow = get_u16(b, at);
                s.full_flow = if full_flow_lpm(flow).is_some() { flow } else { FULL_FLOW_UNSET };
            }
        } else {
            for i in 0..PLANT_SLOTS {
                if let Some((water, light_h)) = old_cell(b[i], version) {
                    *s.plant_mut(i) = PlantCfg { water, light_h, ml_per_pct: POT_UNLEARNED };
                }
            }
            s.water_time = time_or_default(b[OLD_EXTRA_AT], b[OLD_EXTRA_AT + 1]);
            for i in 0..SENSORS {
                s.cal_dry[i] = get_u16(b, OLD_DRY_AT + 2 * i);
                s.cal_wet[i] = get_u16(b, OLD_WET_AT + 2 * i);
            }
            s.joy_center = joy_or_default(get_u16(b, OLD_JOY_AT), get_u16(b, OLD_JOY_AT + 2));
        }
        s
    }
}

fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn get_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn time_or_default(hh: u8, mm: u8) -> (u8, u8) {
    if hh < 24 && mm < 60 {
        (hh, mm)
    } else {
        DEFAULT_WATER_TIME // 0xFF = never set
    }
}

fn joy_or_default(x: u16, y: u16) -> (u16, u16) {
    if joy_center_ok(x) && joy_center_ok(y) {
        (x, y)
    } else {
        (JOY_IDEAL_CENTER, JOY_IDEAL_CENTER) // 0xFFFF = never learned
    }
}

/// One plant cell of a version 2..4 record -> (water %, light hours), None if not set.
///   version 4:    bits 0-3 water / 10,       bits 4-5 light LOW/MED/HI
///   version 2, 3: bits 0-1 water LOW/MED/HI, bits 2-3 light LOW/MED/HI
fn old_cell(c: u8, version: u8) -> Option<(u8, u8)> {
    let (water, light) = if version >= 4 {
        let water = (c & 0x0F) * WATER_STEP;
        if water > WATER_MAX {
            return None;
        }
        (water, (c >> 4) & 0b11)
    } else {
        let level = (c & 0b11) as usize;
        if level > 2 {
            return None;
        }
        // LOW/MED/HI -> its P_TARGET_MOISTURE, rounded to the nearest 10 %
        let water = ((P_TARGET_MOISTURE[level] + WATER_STEP / 2) / WATER_STEP * WATER_STEP).min(WATER_MAX);
        (water, (c >> 2) & 0b11)
    };
    let light_h = *OLD_LIGHT_HOURS.get(light as usize)?;
    Some((water, light_h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::VERSION;

    fn varied() -> Settings {
        let mut s = Settings::DEFAULT;
        for i in 0..PLANT_SLOTS {
            *s.plant_mut(i) = PlantCfg {
                water: ((i * 20) % 100) as u8 / WATER_STEP * WATER_STEP,
                light_h: (i * 5) as u8 % 25,
                ml_per_pct: if i % 2 == 0 { POT_UNLEARNED } else { 3 + i as u8 },
            };
        }
        s.water_time = (7, 30);
        for i in 0..SENSORS {
            s.cal_dry[i] = 3000 + i as u16;
            s.cal_wet[i] = 1200 + i as u16;
        }
        s.joy_center = (2000, 2100);
        s.full_flow = 1834;
        s
    }

    #[test]
    fn settings_survive_a_save() {
        let s = varied();
        assert_eq!(Settings::from_payload(&s.to_payload(), VERSION), s);
    }

    #[test]
    fn version_5_settings_convert() {
        // A version 5 payload written by the previous firmware
        let s = varied();
        let mut b = [0xFF; PAYLOAD];
        for i in 0..PLANT_SLOTS {
            b[V5.water + i] = s.plant(i).water;
            b[V5.light + i] = s.plant(i).light_h;
            b[V5.pot + i] = s.plant(i).ml_per_pct;
        }
        b[V5.time] = 7;
        b[V5.time + 1] = 30;
        for i in 0..SENSORS {
            put_u16(&mut b, V5.dry + 2 * i, s.cal_dry[i]);
            put_u16(&mut b, V5.wet + 2 * i, s.cal_wet[i]);
        }
        put_u16(&mut b, V5.joy, 2000);
        put_u16(&mut b, V5.joy + 2, 2100);
        // everything carries over; the full flow wasn't saved then
        assert_eq!(Settings::from_payload(&b, 5), Settings { full_flow: FULL_FLOW_UNSET, ..s });
    }

    #[test]
    fn full_flow_not_learned_survives_a_save() {
        let s = Settings::DEFAULT;
        assert_eq!(s.full_flow_lpm(), None);
        let back = Settings::from_payload(&s.to_payload(), VERSION);
        assert_eq!(back.full_flow_lpm(), None);
    }

    #[test]
    fn every_water_and_light_setting_survives_a_save() {
        for water in (0..=WATER_MAX).step_by(WATER_STEP as usize) {
            for light_h in 0..=LIGHT_MAX_H {
                let mut s = Settings::DEFAULT;
                *s.plant_mut(PLANT_SLOTS - 1) = PlantCfg { water, light_h, ml_per_pct: 12 };
                assert_eq!(Settings::from_payload(&s.to_payload(), VERSION), s, "water {water} light {light_h}");
            }
        }
    }

    #[test]
    fn nothing_saved_gives_the_defaults() {
        for version in [2, 3, 4, 5, 6] {
            assert_eq!(Settings::from_payload(&[0xFF; PAYLOAD], version), Settings::DEFAULT, "v{version}");
        }
    }

    #[test]
    fn default_water_time_is_9am() {
        assert_eq!(Settings::DEFAULT.water_time, (9, 0));
    }

    #[test]
    fn version_4_settings_convert() {
        let mut b = [0xFF; PAYLOAD];
        b[0] = 6 | (2 << 4); // 60 %, light HI
        b[1] = 0 | (0 << 4); // OFF, light LOW
        b[OLD_EXTRA_AT] = 7; // 07:15
        b[OLD_EXTRA_AT + 1] = 15;
        b[OLD_DRY_AT..OLD_DRY_AT + 2].copy_from_slice(&2900u16.to_le_bytes());
        b[OLD_JOY_AT..OLD_JOY_AT + 4].copy_from_slice(&[0xD0, 0x07, 0xD0, 0x07]); // 2000, 2000
        let s = Settings::from_payload(&b, 4);
        assert_eq!(*s.plant(0), PlantCfg { water: 60, light_h: 16, ml_per_pct: POT_UNLEARNED });
        assert_eq!(*s.plant(1), PlantCfg { water: 0, light_h: 8, ml_per_pct: POT_UNLEARNED });
        assert_eq!(*s.plant(2), PlantCfg::DEFAULT); // never set
        assert_eq!(s.water_time, (7, 15));
        assert_eq!(s.cal_dry[0], 2900);
        assert_eq!(s.cal_dry[1], CAL_UNSET);
        assert_eq!(s.joy_center, (2000, 2000));
    }

    #[test]
    fn version_3_settings_convert_to_valid_targets() {
        for level in 0..3u8 {
            let mut b = [0xFF; PAYLOAD];
            b[0] = level | (2 << 2); // water level, light HI
            let cfg = *Settings::from_payload(&b, 3).plant(0);
            assert_eq!(cfg.light_h, 16);
            assert_eq!(cfg.water % WATER_STEP, 0, "{} is not a 10 % step", cfg.water);
            assert!(cfg.water <= WATER_MAX);
            let wanted = P_TARGET_MOISTURE[level as usize];
            assert!(cfg.water.abs_diff(wanted.min(WATER_MAX)) <= WATER_STEP / 2, "{wanted} -> {}", cfg.water);
        }
    }

    #[test]
    fn bad_values_keep_the_defaults() {
        let mut b = Settings::DEFAULT.to_payload();
        b[V6.water] = 95; // not a 10 % step
        b[V6.light] = 25; // more than a day
        b[V6.time] = 24; // no such hour
        b[V6.joy..V6.joy + 2].copy_from_slice(&60_000u16.to_le_bytes()); // not a joystick reading
        assert_eq!(Settings::from_payload(&b, VERSION), Settings::DEFAULT);
    }
}
