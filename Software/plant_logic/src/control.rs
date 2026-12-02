//! Control loop for each plant: state machine + PID dosing.
//!
//! Once a day at the WATER TIME (or every P_WATER_INTERVAL_S while the clock
//! isn't set), every installed pod joins a watering run. There is one pump, so
//! only one pod gets water at a time, but while a pod soaks in the pump moves
//! on to the others instead of waiting.
//!
//! The pump (`Water`):
//!
//! ```text
//!   STANDBY      no run, waiting for the next watering time
//!      |  run due: every installed pod -> READY (MENU > WATER NOW starts one too;
//!      |  a PROFILE change starts one for just that pod if it is below target)
//!      v
//!   EVALUATE     (one 100 ms step) next READY pod, round robin after the last one:
//!      |         PID: target vs current moisture -> dose in mL
//!      |  dose needed                  | at target / OFF -> pod leaves the run
//!      v                               | max cycles used -> NOT WET fault, leaves the run
//!   ACTIVE
//!     PRE-CONTROL  pump at full power, valve closed, P_PRECONTROL_MS (1 s) to build pressure
//!     FLOW ACTIVE  valve open until the flow meter counts the dose
//!                  (also stops on P_PUMP_MAX_S, no flow -> NO FLOW fault, or pod unplugged).
//!                  Pump: 0.5 s full power, then PWM while the flow holds up (pump.rs)
//!      v
//!   SLOWDOWN     valve closes, P_SLOWDOWN_MS later the pump stops; the pod SOAKS
//!      v
//!   EVALUATE the next READY pod, or WAIT while every pod left is soaking,
//!   or STANDBY once no pod is left in the run
//! ```
//!
//! Each pod in the run (`PodRun`):
//!
//! ```text
//!   READY  waiting for its turn at the pump
//!   SOAK   watered; moisture is read every P_HOLD_SAMPLE_S while any pod soaks.
//!          Steady = changes <= P_HOLD_STEADY_PCT for P_HOLD_STEADY_COUNT readings
//!          in a row. Steady, or P_HOLD_MAX_S passed -> READY for the next dose
//!   OUT    not in the run, or finished (at target, NOT WET, NO FLOW, unplugged)
//! ```
//!
//! PID (evaluated once per cycle, output = dose in mL):
//!
//! ```text
//!   error = target % - moisture %
//!   P = P_PID_KP * error
//!   I = sum of P_PID_KI * error over this pod's cycles, kept in 0..=P_PID_I_MAX (anti-windup)
//!   D = -P_PID_KD * (moisture change since the last cycle)   (on measurement: no kick)
//!   dose = (P + I + D) * pot / P_ML_PER_PCT, clamped to P_DOSE_MIN_ML..=P_DOSE_MAX_ML
//! ```
//!
//! `pot` = that pod's mL per % (learned in RELEARN, else P_POT_ML_PER_PCT):
//! the gains are tuned for a P_ML_PER_PCT pot, and a pot twice that size gets
//! twice the water for the same error.
//!
//! The pod counts as done once error <= P_DEADBAND_PCT. Water can only be added,
//! so the integral never goes negative. Each pod has its own PID, reset at the
//! start of every run.
//!
//! The state machine is stepped every 100 ms (in the firmware), so the display,
//! joystick and flow meter keep running the whole time.

use crate::layout::{flow_check_slots, sensor_valve, PLANT_SLOTS, SENSORS};
use crate::params::*;

/// ACTIVE substates
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ActiveSub {
    PreControl, // pump on, valve closed: building pressure
    FlowActive, // valve open: delivering the dose
}

/// Why a pump run ended (decides what happens after SLOWDOWN)
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum RunEnd {
    Done,    // dose delivered, or timed out: the pod SOAKS
    NoFlow,  // pump ran but the flow meter saw nothing: fault, next pod
    Removed, // pod unplugged mid-run: next pod
}

/// What the pump is doing. `idx` = plant slot getting water.
/// (Each pod's own progress through the run is in `Run`.)
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Water {
    Standby,
    Evaluate { idx: usize },
    Active { idx: usize, sub: ActiveSub, start_n: u32, start_s: u32, start_pulses: u32, goal: u32 },
    Slowdown { idx: usize, start_n: u32, end: RunEnd },
    Wait, // pump idle: every pod left in the run is soaking
}

impl Water {
    /// Code for the trace: 0 standby, 1 evaluate, 2 pre-control, 3 flow active, 4 slowdown, 5 wait
    pub fn code(&self) -> u8 {
        match self {
            Water::Standby => 0,
            Water::Evaluate { .. } => 1,
            Water::Active { sub: ActiveSub::PreControl, .. } => 2,
            Water::Active { sub: ActiveSub::FlowActive, .. } => 3,
            Water::Slowdown { .. } => 4,
            Water::Wait => 5,
        }
    }

    /// Plant slot at the pump, if any
    pub fn pod(&self) -> Option<usize> {
        match *self {
            Water::Standby | Water::Wait => None,
            Water::Evaluate { idx }
            | Water::Active { idx, .. }
            | Water::Slowdown { idx, .. } => Some(idx),
        }
    }
}

/// A pod soaking in after a dose: waits for its reading to settle
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Soak {
    start_s: u32,      // when the dose ended
    reads: u32,        // moisture reading count last seen
    last: Option<u8>,  // previous reading, %
    steady: u8,        // readings in a row that barely changed
}

impl Soak {
    pub fn new(now_s: u32, reads: u32) -> Self {
        Soak { start_s: now_s, reads, last: None, steady: 0 }
    }

    /// Feed the latest moisture (`pct` = None: pod has no sensor).
    /// `reads` is the reading count, so each reading is only counted once.
    /// Returns true once settled (or waited P_HOLD_MAX_S): ready for the next dose.
    pub fn step(&mut self, now_s: u32, reads: u32, pct: Option<u8>) -> bool {
        if reads != self.reads {
            self.reads = reads;
            if let Some(now) = pct {
                self.steady = match self.last {
                    Some(prev) if now.abs_diff(prev) <= P_HOLD_STEADY_PCT => self.steady.saturating_add(1),
                    _ => 0,
                };
                self.last = Some(now);
            }
        }
        pct.is_none() || self.steady >= P_HOLD_STEADY_COUNT || now_s.wrapping_sub(self.start_s) >= P_HOLD_MAX_S
    }
}

/// Where one pod is in the current watering run
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PodRun {
    Out,        // not in this run, or finished with it
    Ready,      // waiting for its turn at the pump
    Soak(Soak), // watered, soaking in
}

/// Every pod's progress through a watering run
#[derive(Clone, Copy, Debug)]
pub struct Run {
    pub pods: [PodRun; PLANT_SLOTS],
    pub cycles: [u8; PLANT_SLOTS], // doses given in this run
    pub pids: [Pid; PLANT_SLOTS],
}

impl Run {
    pub const fn new() -> Self {
        Run {
            pods: [PodRun::Out; PLANT_SLOTS],
            cycles: [0; PLANT_SLOTS],
            pids: [Pid::new(); PLANT_SLOTS],
        }
    }

    /// New run: every installed pod is READY, with a fresh PID
    pub fn start(&mut self, hygro_ok: &[bool; SENSORS]) {
        self.start_only(hygro_ok, |_| true);
    }

    /// New run with only the installed pods that `only(i)` picks
    /// (a PROFILE change waters just that pod)
    pub fn start_only(&mut self, hygro_ok: &[bool; SENSORS], only: impl Fn(usize) -> bool) {
        *self = Run::new();
        for i in 0..PLANT_SLOTS {
            if only(i) && sensor_valve(i, hygro_ok).is_some() {
                self.pods[i] = PodRun::Ready;
            }
        }
    }

    /// Join a pod to the run going on now (READY, fresh PID and doses).
    /// A pod already READY or soaking stays as it is.
    pub fn add(&mut self, idx: usize, hygro_ok: &[bool; SENSORS]) {
        if self.pods[idx] == PodRun::Out && sensor_valve(idx, hygro_ok).is_some() {
            self.pods[idx] = PodRun::Ready;
            self.cycles[idx] = 0;
            self.pids[idx] = Pid::new();
        }
    }

    /// First READY pod at or after `from`, wrapping around (round robin)
    pub fn next_ready(&self, from: usize) -> Option<usize> {
        (0..PLANT_SLOTS)
            .map(|k| (from + k) % PLANT_SLOTS)
            .find(|&i| self.pods[i] == PodRun::Ready)
    }

    pub fn soaking(&self) -> bool {
        self.pods.iter().any(|p| matches!(p, PodRun::Soak(_)))
    }

    pub fn is_soaking(&self, idx: usize) -> bool {
        matches!(self.pods[idx], PodRun::Soak(_))
    }

    /// Step every soaking pod; settled ones become READY.
    /// `pct(i)` = moisture of plant slot i (None: no sensor).
    pub fn soak_step(&mut self, now_s: u32, reads: u32, pct: impl Fn(usize) -> Option<u8>) {
        for i in 0..PLANT_SLOTS {
            if let PodRun::Soak(mut soak) = self.pods[i] {
                self.pods[i] = if soak.step(now_s, reads, pct(i)) { PodRun::Ready } else { PodRun::Soak(soak) };
            }
        }
    }

    /// First READY pod in FLOW_CHECK_ORDER (a run with no full flow saved starts
    /// there, so it is learned on a preferred pod), else the usual order
    pub fn first_for_flow_learning(&self) -> Water {
        match flow_check_slots(|i| self.pods[i] == PodRun::Ready).next() {
            Some(idx) => Water::Evaluate { idx },
            None => self.next(0),
        }
    }

    /// The pump is free: EVALUATE the next READY pod after `from`,
    /// WAIT while the others soak, or STANDBY once the run is over.
    pub fn next(&self, from: usize) -> Water {
        match self.next_ready(from) {
            Some(idx) => Water::Evaluate { idx },
            None if self.soaking() => Water::Wait,
            None => Water::Standby,
        }
    }
}

/// PID state of one pod (reset at the start of each run)
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Pid {
    integral: f32,          // mL, already scaled by Ki
    last_meas: Option<f32>, // moisture % at the previous cycle, for D
}

impl Pid {
    pub const fn new() -> Self {
        Pid { integral: 0.0, last_meas: None }
    }

    /// Integral term in mL (for the trace)
    pub fn integral(&self) -> f32 {
        self.integral
    }

    /// One PID step for a pot of `ml_per_pct`: returns the dose in mL.
    pub fn update(&mut self, error: f32, meas: f32, ml_per_pct: u8) -> f32 {
        self.integral = (self.integral + P_PID_KI * error).clamp(0.0, P_PID_I_MAX);
        let d = match self.last_meas {
            Some(prev) => -P_PID_KD * (meas - prev),
            None => 0.0, // first cycle: no history yet
        };
        self.last_meas = Some(meas);
        let pot_scale = ml_per_pct as f32 / P_ML_PER_PCT;
        ((P_PID_KP * error + self.integral + d) * pot_scale).clamp(P_DOSE_MIN_ML, P_DOSE_MAX_ML)
    }
}

/// What EVALUATE decided for a pod
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Decision {
    Dose(f32),  // water this many mL
    Done,       // at target (or OFF)
    NotReached, // max cycles used and still below target
}

pub fn decide(target: u8, current: u8, cycle: u8, pid: &mut Pid, ml_per_pct: u8) -> Decision {
    if target == 0 {
        return Decision::Done; // OFF: never watered automatically
    }
    let error = target as f32 - current as f32;
    if error <= P_DEADBAND_PCT as f32 {
        return Decision::Done;
    }
    if cycle >= P_MAX_CYCLES {
        return Decision::NotReached;
    }
    Decision::Dose(pid.update(error, current as f32, ml_per_pct))
}

/// mL -> flow meter pulses (at least 1)
pub fn ml_to_pulses(ml: f32) -> u32 {
    ((ml * P_FLOW_PULSES_PER_L / 1000.0) as u32).max(1)
}

/// flow meter pulses -> mL
pub fn pulses_to_ml(pulses: u32) -> u32 {
    (pulses as f32 * 1000.0 / P_FLOW_PULSES_PER_L) as u32
}

/// What the main screen shows in its state column (SM) for one plant
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PodState {
    Missing,  // "--" pod not installed (sensor not plugged in / not calibrated)
    Learning, // "LN" pot learning running on this pod
    Watering, // "WT" being watered right now
    Soaking,  // "SK" watered, waiting for the reading to settle (pump serves the others)
    Fault,    // "FL" has an active fault (see MENU > FAULTS)
    Off,      // "OF" target OFF: never watered automatically
    Low,      // "LO" drier than target: will be watered at the next watering time
    Ok,       // "OK" at target
}

impl PodState {
    pub fn text(self) -> &'static str {
        match self {
            PodState::Missing => "--",
            PodState::Learning => "LN",
            PodState::Watering => "WT",
            PodState::Soaking => "SK",
            PodState::Fault => "FL",
            PodState::Off => "OF",
            PodState::Low => "LO",
            PodState::Ok => "OK",
        }
    }

    /// Spelled out, for the plant info screen (10 characters at most)
    pub fn long_text(self) -> &'static str {
        match self {
            PodState::Missing => "NO POD",
            PodState::Learning => "LEARNING",
            PodState::Watering => "WATERING",
            PodState::Soaking => "SOAKING",
            PodState::Fault => "HAS FAULT",
            PodState::Off => "TARGET OFF",
            PodState::Low => "BELOW TGT",
            PodState::Ok => "AT TARGET",
        }
    }
}

/// State of plant slot `idx` for the main screen, most important first.
pub fn pod_state(
    idx: usize,
    installed: bool,
    target: u8,
    moisture: u8,
    water: &Water,
    soaking: bool,
    learning: bool,
    has_fault: bool,
) -> PodState {
    if !installed {
        PodState::Missing
    } else if learning {
        PodState::Learning
    } else if water.pod() == Some(idx) {
        PodState::Watering
    } else if soaking {
        PodState::Soaking
    } else if has_fault {
        PodState::Fault
    } else if target == 0 {
        PodState::Off
    } else if (moisture as i16) < target as i16 - P_DEADBAND_PCT as i16 {
        PodState::Low
    } else {
        PodState::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pot size the PID gains are tuned for
    const REF: u8 = P_ML_PER_PCT as u8;

    // ---- decide ----
    #[test]
    fn off_pod_is_never_watered() {
        assert_eq!(decide(0, 10, 0, &mut Pid::new(), REF), Decision::Done);
    }

    #[test]
    fn inside_deadband_is_done() {
        assert_eq!(decide(50, 50 - P_DEADBAND_PCT, 0, &mut Pid::new(), REF), Decision::Done);
    }

    #[test]
    fn wetter_than_target_is_done() {
        assert_eq!(decide(50, 80, 0, &mut Pid::new(), REF), Decision::Done);
    }

    #[test]
    fn just_outside_deadband_gets_water() {
        let d = decide(50, 50 - P_DEADBAND_PCT - 1, 0, &mut Pid::new(), REF);
        assert!(matches!(d, Decision::Dose(_)), "got {d:?}");
    }

    #[test]
    fn too_many_cycles_is_a_fault() {
        assert_eq!(decide(50, 10, P_MAX_CYCLES, &mut Pid::new(), REF), Decision::NotReached);
    }

    // ---- PID ----
    #[test]
    fn dose_is_always_within_limits() {
        for current in 0..=90u8 {
            if let Decision::Dose(ml) = decide(90, current, 0, &mut Pid::new(), REF) {
                assert!(ml >= P_DOSE_MIN_ML && ml <= P_DOSE_MAX_ML, "dose {ml} at {current}%");
            }
        }
    }

    #[test]
    fn dose_stays_within_limits_over_many_cycles() {
        // Even if the soil never gets wetter, the integral must not wind up past the limits
        let mut pid = Pid::new();
        for _ in 0..1000 {
            let ml = pid.update(90.0, 0.0, 250);
            assert!(ml >= P_DOSE_MIN_ML && ml <= P_DOSE_MAX_ML, "dose {ml}");
        }
    }

    #[test]
    fn repeated_shortfall_never_lowers_the_dose() {
        // Same reading twice: the integral grows, so the second dose is at least as big
        let mut pid = Pid::new();
        let first = pid.update(5.0, 45.0, REF);
        let second = pid.update(5.0, 45.0, REF);
        assert!(second >= first, "{second} < {first}");
    }

    // ---- flow meter conversion ----
    #[test]
    fn ml_to_pulses_never_zero() {
        assert_eq!(ml_to_pulses(0.0), 1);
        assert_eq!(ml_to_pulses(1000.0), P_FLOW_PULSES_PER_L as u32);
    }

    #[test]
    fn pulses_and_ml_roughly_round_trip() {
        for ml in [50u32, 100, 250, 300] {
            let back = pulses_to_ml(ml_to_pulses(ml as f32));
            // one pulse is 1000 / P_FLOW_PULSES_PER_L mL, so allow that much rounding
            let pulse_ml = (1000.0 / P_FLOW_PULSES_PER_L) as u32 + 1;
            assert!(ml.abs_diff(back) <= pulse_ml, "{ml} mL -> {back} mL");
        }
    }

    // ---- trace codes ----
    #[test]
    fn water_codes_are_distinct_and_in_order() {
        let states = [
            Water::Standby,
            Water::Evaluate { idx: 1 },
            Water::Active { idx: 1, sub: ActiveSub::PreControl, start_n: 0, start_s: 0, start_pulses: 0, goal: 0 },
            Water::Active { idx: 1, sub: ActiveSub::FlowActive, start_n: 0, start_s: 0, start_pulses: 0, goal: 0 },
            Water::Slowdown { idx: 1, start_n: 0, end: RunEnd::Done },
            Water::Wait,
        ];
        for (i, w) in states.iter().enumerate() {
            assert_eq!(w.code() as usize, i, "{w:?}");
        }
        assert_eq!(Water::Standby.pod(), None);
        assert_eq!(Water::Wait.pod(), None);
        for w in &states[1..5] {
            assert_eq!(w.pod(), Some(1), "{w:?}");
        }
    }

    // ---- pot size ----
    #[test]
    fn bigger_pot_gets_more_water() {
        // A small error, so neither dose hits the min/max limits
        let small = Pid::new().update(2.0, 40.0, REF);
        let double = Pid::new().update(2.0, 40.0, REF * 2);
        if small > P_DOSE_MIN_ML && double < P_DOSE_MAX_ML {
            assert!((double - 2.0 * small).abs() < 0.01, "{small} mL vs {double} mL");
        }
        assert!(double >= small);
    }

    #[test]
    fn pot_size_never_breaks_the_dose_limits() {
        for pot in [1u8, 5, 20, 100, 254] {
            for error in [1.0f32, 10.0, 90.0] {
                let ml = Pid::new().update(error, 0.0, pot);
                assert!(ml >= P_DOSE_MIN_ML && ml <= P_DOSE_MAX_ML, "pot {pot} error {error}: {ml}");
            }
        }
    }

    // ---- main screen state ----
    fn state(water: Water, installed: bool, target: u8, moisture: u8, learning: bool, fault: bool) -> PodState {
        pod_state(1, installed, target, moisture, &water, false, learning, fault)
    }

    #[test]
    fn pod_state_examples() {
        assert_eq!(state(Water::Standby, false, 50, 50, false, true), PodState::Missing);
        assert_eq!(state(Water::Evaluate { idx: 1 }, true, 50, 10, true, false), PodState::Learning);
        assert_eq!(state(Water::Evaluate { idx: 1 }, true, 50, 10, false, true), PodState::Watering);
        assert_eq!(pod_state(1, true, 50, 10, &Water::Evaluate { idx: 2 }, true, false, false), PodState::Soaking);
        assert_eq!(state(Water::Evaluate { idx: 2 }, true, 50, 10, false, true), PodState::Fault);
        assert_eq!(state(Water::Standby, true, 0, 10, false, false), PodState::Off);
        assert_eq!(state(Water::Standby, true, 50, 50 - P_DEADBAND_PCT - 1, false, false), PodState::Low);
        assert_eq!(state(Water::Standby, true, 50, 50 - P_DEADBAND_PCT, false, false), PodState::Ok);
        assert_eq!(state(Water::Standby, true, 50, 90, false, false), PodState::Ok);
    }

    #[test]
    fn pod_state_texts_are_2_chars_and_distinct() {
        let all = [
            PodState::Missing, PodState::Learning, PodState::Watering, PodState::Soaking,
            PodState::Fault, PodState::Off, PodState::Low, PodState::Ok,
        ];
        for (i, a) in all.iter().enumerate() {
            assert_eq!(a.text().len(), 2);
            for b in &all[i + 1..] {
                assert_ne!(a.text(), b.text());
            }
        }
    }

    #[test]
    fn pid_integral_starts_at_zero_and_grows() {
        let mut pid = Pid::new();
        assert_eq!(pid.integral(), 0.0);
        pid.update(10.0, 40.0, REF);
        assert!(pid.integral() > 0.0 || P_PID_KI == 0.0);
    }

    // ---- soak ----
    /// Feed readings 1, 2, 3, ... (one per call) until settled; returns how many it took
    fn readings_to_settle(values: &[u8]) -> Option<usize> {
        let mut soak = Soak::new(0, 0);
        for (k, &v) in values.iter().enumerate() {
            if soak.step(k as u32, k as u32 + 1, Some(v)) {
                return Some(k + 1);
            }
        }
        None
    }

    #[test]
    fn soak_settles_within_the_steady_band() {
        let p = P_HOLD_STEADY_PCT;
        // every reading moves by exactly the band: still counts as steady
        let vals: [u8; 10] = core::array::from_fn(|k| 20 + k as u8 * p);
        assert_eq!(readings_to_settle(&vals), Some(P_HOLD_STEADY_COUNT as usize + 1));
    }

    #[test]
    fn soak_keeps_waiting_while_the_reading_climbs() {
        let p = P_HOLD_STEADY_PCT;
        let vals: [u8; 8] = core::array::from_fn(|k| 10 + k as u8 * (p + 1));
        assert!(vals.len() > P_HOLD_STEADY_COUNT as usize + 1);
        assert_eq!(readings_to_settle(&vals), None);
    }

    #[test]
    fn soak_counts_each_reading_once() {
        let mut soak = Soak::new(0, 0);
        for t in 0..100 {
            assert!(!soak.step(t, 1, Some(40)), "same reading counted again at {t} s");
        }
    }

    #[test]
    fn soak_gives_up_after_hold_max() {
        let mut soak = Soak::new(100, 0);
        assert!(!soak.step(100 + P_HOLD_MAX_S - 1, 0, Some(40)));
        assert!(soak.step(100 + P_HOLD_MAX_S, 0, Some(40)));
    }

    #[test]
    fn soak_without_sensor_is_ready_at_once() {
        assert!(Soak::new(0, 0).step(0, 0, None));
    }

    // ---- run ----
    #[test]
    fn run_starts_with_the_installed_pods_ready() {
        let mut ok = [false; SENSORS];
        ok[2] = true; // only sensor 2 (R1 P3) plugged in
        let mut run = Run::new();
        run.start(&ok);
        assert_eq!(run.next(0), Water::Evaluate { idx: 2 });
        run.pods[2] = PodRun::Out;
        assert_eq!(run.next(0), Water::Standby);
    }

    #[test]
    fn no_installed_pods_means_standby() {
        let mut run = Run::new();
        run.start(&[false; SENSORS]);
        assert_eq!(run.next(0), Water::Standby);
    }

    #[test]
    fn pump_serves_the_next_pod_while_one_soaks() {
        let mut run = Run::new();
        run.start(&[true; SENSORS]);
        let first = run.next_ready(0).unwrap();
        run.pods[first] = PodRun::Soak(Soak::new(0, 0));
        // the next pod gets water, not the soaking one
        assert!(matches!(run.next(first + 1), Water::Evaluate { idx } if idx != first));
    }

    #[test]
    fn round_robin_wraps_around() {
        let mut run = Run::new();
        run.pods[0] = PodRun::Ready;
        run.pods[PLANT_SLOTS - 1] = PodRun::Ready;
        assert_eq!(run.next_ready(1), Some(PLANT_SLOTS - 1));
        assert_eq!(run.next_ready(PLANT_SLOTS), Some(0)); // past the end: from the start
    }

    #[test]
    fn wait_while_everyone_soaks_then_continue() {
        let mut run = Run::new();
        run.pods[1] = PodRun::Soak(Soak::new(0, 0));
        assert_eq!(run.next(0), Water::Wait);
        // readings that don't move: settles, pod 1 is ready again
        for k in 1..=P_HOLD_STEADY_COUNT as u32 + 1 {
            run.soak_step(k * P_HOLD_SAMPLE_S, k, |_| Some(40));
        }
        assert_eq!(run.pods[1], PodRun::Ready);
        assert_eq!(run.next(0), Water::Evaluate { idx: 1 });
    }

    #[test]
    fn flow_learning_run_starts_at_r1p3() {
        let mut run = Run::new();
        run.start(&[true; SENSORS]);
        assert_eq!(run.first_for_flow_learning(), Water::Evaluate { idx: 2 }); // R1 P3
        run.pods[2] = PodRun::Out;
        assert_eq!(run.first_for_flow_learning(), Water::Evaluate { idx: 1 }); // R1 P2
    }

    #[test]
    fn new_run_resets_every_pid_and_cycle() {
        let mut run = Run::new();
        run.cycles[3] = 4;
        for _ in 0..10 {
            run.pids[3].update(40.0, 10.0, REF);
        }
        run.start(&[true; SENSORS]);
        assert_eq!(run.cycles, [0; PLANT_SLOTS]);
        assert_eq!(run.pids[3], Pid::new());
    }

    #[test]
    fn single_pod_run_waters_only_that_pod() {
        let mut run = Run::new();
        run.start_only(&[true; SENSORS], |i| i == 4);
        assert_eq!(run.next(0), Water::Evaluate { idx: 4 });
        run.pods[4] = PodRun::Out;
        assert_eq!(run.next(0), Water::Standby);
    }

    #[test]
    fn pod_joins_a_running_run_fresh() {
        let mut run = Run::new();
        run.start_only(&[true; SENSORS], |i| i == 0);
        run.cycles[2] = 3;
        run.add(2, &[true; SENSORS]);
        assert_eq!(run.pods[2], PodRun::Ready);
        assert_eq!(run.cycles[2], 0);
        // a soaking pod is left alone
        run.pods[0] = PodRun::Soak(Soak::new(0, 0));
        run.add(0, &[true; SENSORS]);
        assert!(run.is_soaking(0));
        // no pod there: stays out
        run.add(5, &[false; SENSORS]);
        assert_eq!(run.pods[5], PodRun::Out);
    }

    #[test]
    fn long_state_names_fit_the_info_screen() {
        use PodState::*;
        for st in [Missing, Learning, Watering, Soaking, Fault, Off, Low, Ok] {
            assert!(st.long_text().len() <= 10, "{:?}", st);
        }
    }
}
