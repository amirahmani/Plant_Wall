//! Pump drive during a watering dose, the saved "full flow", and flow rate
//! from flow meter pulse times.
//!
//! Full flow = the flow with the pump at full power, steady for
//! P_FULL_FLOW_STEADY_MS (0.5 s) within P_FULL_FLOW_BAND_PCT (20 %). It is saved
//! in the settings and learned
//!   - while watering, whenever the pump runs at full power with a valve open:
//!     only ever raised, a steady stretch that flows more overwrites it (with no
//!     full flow saved yet, the first dose stays at full power until it has one;
//!     the run starts at the first pod in FLOW_CHECK_ORDER)
//!   - in RELEARN, with more than 3 sensors plugged in: FlowCheck runs the pump
//!     with 2 valves open (the first two plugged-in pods in FLOW_CHECK_ORDER).
//!     Its result always overwrites the saved value, so RELEARN can bring a
//!     full flow that is too high back down.
//!
//! PEAK HIGH fault: the PWM duty stuck at 100 % (the PWM isn't cycling) for
//! P_PUMP_PWM_STUCK_MS, because the flow can't reach its target: the saved full
//! flow is too high for that valve.
//!
//! A dose (the valve opens after PRE-CONTROL, 1 s at full power):
//!
//! ```text
//!   KICK   full power for P_PUMP_KICK_MS (0.5 s)
//!   FULL   full power: no full flow saved yet, learning it
//!   PWM    duty regulated every P_PUMP_PWM_CHECK_MS so the flow meets
//!          P_PUMP_TARGET_FLOW_PCT (60 %) of the full flow; starts at
//!          P_PUMP_PWM_START_PCT, kept within P_PUMP_PWM_MIN_PCT..=100
//! ```
//!
//! Flow rate: the meter gives about 7-15 pulses per second, too few to count
//! over half a second. So the rate is timed from pulse to pulse (the interrupt
//! stamps each pulse with the CPU cycle counter), which is accurate even with
//! only a handful of pulses.

use crate::params::*;

/// Flow meter pulse count and the cycle-counter time of the pulse that made it
/// that count (both read together from the interrupt)
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PulseMark {
    pub pulses: u32,
    pub cyc: u32,
}

/// L/min from `a` to `b` (None if no pulses or no time between them)
pub fn lpm_between(a: PulseMark, b: PulseMark, cyc_per_s: u32) -> Option<f32> {
    let pulses = b.pulses.wrapping_sub(a.pulses);
    let cycles = b.cyc.wrapping_sub(a.cyc);
    if pulses == 0 || cycles == 0 {
        return None;
    }
    let seconds = cycles as f32 / cyc_per_s as f32;
    Some(pulses as f32 / P_FLOW_PULSES_PER_L / seconds * 60.0)
}

/// Flow rate over the pulses seen since `new()`
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct RateWindow {
    start_pulses: u32,
    first: Option<PulseMark>, // first pulse seen in this window
}

impl RateWindow {
    pub fn new(pulses_now: u32) -> Self {
        RateWindow { start_pulses: pulses_now, first: None }
    }

    /// Call on every step with the latest mark
    pub fn update(&mut self, now: PulseMark) {
        if self.first.is_none() && now.pulses != self.start_pulses {
            self.first = Some(now);
        }
    }

    /// L/min from the first pulse in the window to the latest one.
    /// None until at least two pulses were seen (no rate yet, or no flow).
    pub fn lpm(&self, now: PulseMark, cyc_per_s: u32) -> Option<f32> {
        lpm_between(self.first?, now, cyc_per_s)
    }
}

// ---------------------------------------------------------------------------
// Steady flow detector (for learning the full flow)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
struct Streak {
    first: PulseMark, // start of the steady stretch
    min: f32,         // slowest and fastest step rate in it
    max: f32,
}

/// Watches the flow for a steady stretch: every step's rate within
/// P_FULL_FLOW_BAND_PCT of each other for at least P_FULL_FLOW_STEADY_MS.
/// Only feed it while the pump is at full power; make a new one otherwise.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct SteadyFlow {
    start_pulses: u32,
    last: Option<PulseMark>,
    streak: Option<Streak>,
}

impl SteadyFlow {
    pub fn new(pulses_now: u32) -> Self {
        SteadyFlow { start_pulses: pulses_now, last: None, streak: None }
    }

    /// Feed the latest mark (every 100 ms step). `now_cyc` = cycle counter now.
    /// Returns the flow over the steady stretch, L/min, once it is long enough
    /// (and on every step after, while it stays steady).
    pub fn step(&mut self, mark: PulseMark, now_cyc: u32, cyc_per_s: u32) -> Option<f32> {
        if mark.pulses == self.start_pulses {
            return None; // no pulse yet
        }
        let Some(last) = self.last else {
            self.last = Some(mark); // first pulse: rates are timed from here
            return None;
        };
        if mark.pulses == last.pulses {
            // No new pulse this step: a flow that stopped breaks the stretch
            let gap_ms = now_cyc.wrapping_sub(last.cyc) as u64 * 1000 / cyc_per_s as u64;
            if gap_ms > P_FULL_FLOW_STEADY_MS as u64 {
                self.streak = None;
            }
        } else if let Some(rate) = lpm_between(last, mark, cyc_per_s) {
            self.streak = match self.streak {
                Some(s) if in_band(s.min.min(rate), s.max.max(rate)) => {
                    Some(Streak { first: s.first, min: s.min.min(rate), max: s.max.max(rate) })
                }
                _ => Some(Streak { first: last, min: rate, max: rate }), // (re)start the stretch
            };
            self.last = Some(mark);
        }
        let s = self.streak?;
        let end = self.last?;
        let ms = end.cyc.wrapping_sub(s.first.cyc) as u64 * 1000 / cyc_per_s as u64;
        if ms >= P_FULL_FLOW_STEADY_MS as u64 { lpm_between(s.first, end, cyc_per_s) } else { None }
    }
}

/// Fastest within P_FULL_FLOW_BAND_PCT of the slowest
fn in_band(min: f32, max: f32) -> bool {
    max <= min * (1.0 + P_FULL_FLOW_BAND_PCT as f32 / 100.0)
}

// ---------------------------------------------------------------------------
// Saved full flow (settings: mL/min, 0 = not learned)
// ---------------------------------------------------------------------------

pub const FULL_FLOW_UNSET: u16 = 0;

pub fn lpm_to_ml_min(lpm: f32) -> u16 {
    (lpm * 1000.0 + 0.5).clamp(1.0, u16::MAX as f32 - 1.0) as u16
}

pub fn full_flow_lpm(ml_min: u16) -> Option<f32> {
    match ml_min {
        FULL_FLOW_UNSET | u16::MAX => None,
        v => Some(v as f32 / 1000.0),
    }
}

/// The saved full flow after seeing `lpm` at full power: only ever raised.
/// Returns Some(new value) if it should be saved.
pub fn full_flow_raise(saved_ml_min: u16, lpm: f32) -> Option<u16> {
    let seen = lpm_to_ml_min(lpm);
    match full_flow_lpm(saved_ml_min) {
        Some(_) if seen <= saved_ml_min => None,
        _ => Some(seen),
    }
}

// ---------------------------------------------------------------------------
// Pump drive while the valve is open (watering)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Drive {
    Kick { start_ms: u32 },
    Full,
    /// `full_ms` = how long the duty has been stuck at 100 % (not cycling)
    Pwm { duty: u8, check_ms: u32, win: RateWindow, full_ms: u32 },
}

impl Drive {
    /// Valve just opened
    pub fn start(now_ms: u32) -> Self {
        Drive::Kick { start_ms: now_ms }
    }

    /// Pump duty, % (100 = full power)
    pub fn duty_pct(&self) -> u8 {
        match self {
            Drive::Pwm { duty, .. } => *duty,
            Drive::Kick { .. } | Drive::Full => 100,
        }
    }

    fn pwm(now_ms: u32, mark: PulseMark) -> Self {
        Drive::Pwm { duty: P_PUMP_PWM_START_PCT, check_ms: now_ms, win: RateWindow::new(mark.pulses), full_ms: 0 }
    }

    /// PEAK HIGH: Some(true) once the PWM duty has been stuck at 100 % for
    /// P_PUMP_PWM_STUCK_MS, Some(false) while it regulates below 100 %,
    /// None when not in PWM (kick / learning the full flow)
    pub fn pwm_stuck(&self) -> Option<bool> {
        match *self {
            Drive::Pwm { duty, full_ms, .. } if duty == 100 => {
                if full_ms >= P_PUMP_PWM_STUCK_MS { Some(true) } else { None }
            }
            Drive::Pwm { .. } => Some(false),
            _ => None,
        }
    }

    /// One step (every 100 ms). `full_lpm` = saved full flow, if any. `now_ms` may wrap.
    pub fn step(self, now_ms: u32, mark: PulseMark, cyc_per_s: u32, full_lpm: Option<f32>) -> Self {
        match self {
            Drive::Kick { start_ms } if now_ms.wrapping_sub(start_ms) < P_PUMP_KICK_MS => self,
            Drive::Kick { .. } | Drive::Full => match full_lpm {
                Some(_) => Drive::pwm(now_ms, mark),
                None => Drive::Full, // learning the full flow first
            },
            Drive::Pwm { duty, check_ms, mut win, full_ms } => {
                win.update(mark);
                let Some(full) = full_lpm else { return Drive::Full };
                let since = now_ms.wrapping_sub(check_ms);
                if since < P_PUMP_PWM_CHECK_MS {
                    Drive::Pwm { duty, check_ms, win, full_ms }
                } else {
                    let target = full * P_PUMP_TARGET_FLOW_PCT as f32 / 100.0;
                    let next = pwm_adjust(duty, target, win.lpm(mark, cyc_per_s));
                    // time at 100 % counts up while it stays there, back to 0 once it cycles
                    let full_ms = if duty == 100 && next == 100 { full_ms.saturating_add(since) } else { 0 };
                    Drive::Pwm { duty: next, check_ms: now_ms, win: RateWindow::new(mark.pulses), full_ms }
                }
            }
        }
    }
}

/// New PWM duty from the flow in the last check window (None = fewer than two
/// pulses: flow stalled, go to full power)
pub fn pwm_adjust(duty: u8, target_lpm: f32, now_lpm: Option<f32>) -> u8 {
    let Some(lpm) = now_lpm else { return 100 };
    let error = (target_lpm - lpm) / target_lpm; // + = too little flow
    let next = duty as f32 + P_PUMP_PWM_GAIN * error * 100.0;
    (next + 0.5).clamp(P_PUMP_PWM_MIN_PCT as f32, 100.0) as u8
}

// ---------------------------------------------------------------------------
// RELEARN flow check: full power with two valves open
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FlowCheck {
    Pressure { start_ms: u32 },                             // pump on, valves closed
    Open { start_ms: u32, steady: SteadyFlow },             // valves open, waiting for a steady flow
    Slowdown { start_ms: u32, result: Option<f32> },        // valves closed, pump about to stop
    Done(Option<f32>),                                      // full flow, L/min (None = no steady flow)
}

impl FlowCheck {
    pub fn start(now_ms: u32) -> Self {
        FlowCheck::Pressure { start_ms: now_ms }
    }

    /// (pump on, valves open)
    pub fn outputs(&self) -> (bool, bool) {
        match self {
            FlowCheck::Pressure { .. } => (true, false),
            FlowCheck::Open { .. } => (true, true),
            FlowCheck::Slowdown { .. } => (true, false),
            FlowCheck::Done(_) => (false, false),
        }
    }

    /// One step (every 100 ms)
    pub fn step(self, now_ms: u32, mark: PulseMark, now_cyc: u32, cyc_per_s: u32) -> Self {
        match self {
            FlowCheck::Pressure { start_ms } => {
                if now_ms.wrapping_sub(start_ms) >= P_PRECONTROL_MS {
                    FlowCheck::Open { start_ms: now_ms, steady: SteadyFlow::new(mark.pulses) }
                } else {
                    self
                }
            }
            FlowCheck::Open { start_ms, mut steady } => {
                let found = steady.step(mark, now_cyc, cyc_per_s);
                if found.is_some() || now_ms.wrapping_sub(start_ms) >= P_FULL_FLOW_CHECK_S * 1000 {
                    FlowCheck::Slowdown { start_ms: now_ms, result: found }
                } else {
                    FlowCheck::Open { start_ms, steady }
                }
            }
            FlowCheck::Slowdown { start_ms, result } => {
                if now_ms.wrapping_sub(start_ms) >= P_SLOWDOWN_MS { FlowCheck::Done(result) } else { self }
            }
            FlowCheck::Done(_) => self,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std; // Vec, for the simulated runs (tests run on the PC)
    use super::*;
    use std::vec::Vec;

    const CPS: u32 = 48_000_000; // cycles per second (48 MHz)

    /// Simulated flow meter, stepped every 100 ms
    struct Meter {
        pulses: u32,
        cyc: u32,      // time of the last pulse
        next: f64,     // time of the next pulse, cycles
        now: f64,      // cycles
        jitter: f64,   // +- share of each pulse period (deterministic pattern)
    }

    impl Meter {
        fn new() -> Self {
            Meter { pulses: 0, cyc: 0, next: f64::MAX, now: 1000.0, jitter: 0.0 }
        }
        /// Advance 100 ms at `lpm`, return the mark
        fn step(&mut self, lpm: f64) -> PulseMark {
            let end = self.now + CPS as f64 / 10.0;
            if lpm <= 0.0 {
                self.next = f64::MAX;
            } else {
                let period = CPS as f64 * 60.0 / (lpm * P_FLOW_PULSES_PER_L as f64);
                if self.next == f64::MAX {
                    self.next = self.now + period / 2.0;
                }
                while self.next <= end {
                    self.pulses += 1;
                    self.cyc = self.next as u64 as u32;
                    let wobble = if self.pulses % 2 == 0 { self.jitter } else { -self.jitter };
                    self.next += period * (1.0 + wobble);
                }
            }
            self.now = end;
            self.mark()
        }
        fn mark(&self) -> PulseMark {
            PulseMark { pulses: self.pulses, cyc: self.cyc }
        }
        fn now_cyc(&self) -> u32 {
            self.now as u64 as u32
        }
    }

    // ---- rate ----
    #[test]
    fn rate_is_timed_from_pulse_to_pulse() {
        let mut m = Meter::new();
        let mut w = RateWindow::new(m.pulses);
        for _ in 0..5 {
            w.update(m.step(1.5));
        }
        let lpm = w.lpm(m.mark(), CPS).unwrap();
        assert!((lpm - 1.5).abs() < 0.01, "{lpm}");
    }

    #[test]
    fn rate_needs_two_pulses() {
        let mut w = RateWindow::new(10);
        assert_eq!(w.lpm(PulseMark { pulses: 10, cyc: 0 }, CPS), None);
        w.update(PulseMark { pulses: 11, cyc: 1000 });
        assert_eq!(w.lpm(PulseMark { pulses: 11, cyc: 1000 }, CPS), None);
        assert!(w.lpm(PulseMark { pulses: 12, cyc: 2000 }, CPS).is_some());
    }

    #[test]
    fn rate_survives_counter_wrap() {
        let a = PulseMark { pulses: u32::MAX, cyc: u32::MAX - 100 };
        let b = PulseMark { pulses: 1, cyc: 100 }; // 2 pulses, 201 cycles later
        assert!(lpm_between(a, b, CPS).unwrap() > 0.0);
    }

    // ---- steady flow ----
    /// Feed `lpm(step)` for `steps` steps; returns the first steady result and its step
    fn steady_run(steps: usize, jitter: f64, lpm: impl Fn(usize) -> f64) -> Option<(usize, f32)> {
        let mut m = Meter::new();
        m.jitter = jitter;
        let mut s = SteadyFlow::new(m.pulses);
        (0..steps).find_map(|k| {
            let mark = m.step(lpm(k));
            s.step(mark, m.now_cyc(), CPS).map(|v| (k, v))
        })
    }

    #[test]
    fn steady_flow_is_found_after_half_a_second() {
        let (k, lpm) = steady_run(30, 0.0, |_| 1.5).unwrap();
        assert!((lpm - 1.5).abs() < 0.02, "{lpm}");
        let steps_needed = (P_FULL_FLOW_STEADY_MS / 100) as usize;
        assert!(k >= steps_needed && k <= steps_needed + 3, "found at step {k}");
    }

    #[test]
    fn small_jitter_is_still_steady() {
        let band = P_FULL_FLOW_BAND_PCT as f64 / 100.0;
        assert!(steady_run(30, band / 4.0, |_| 1.5).is_some());
    }

    #[test]
    fn ramping_flow_is_not_steady_until_it_levels_off() {
        // +25 % per step for 1 s, then flat
        let (k, lpm) = steady_run(40, 0.0, |k| if k < 10 { 0.5 * 1.25f64.powi(k as i32) } else { 0.5 * 1.25f64.powi(10) }).unwrap();
        assert!(k >= 10 + (P_FULL_FLOW_STEADY_MS / 100) as usize - 1, "steady at step {k}");
        // the stretch may start on the last ramp step, which is inside the band
        let level = 0.5 * 1.25f64.powi(10);
        assert!((lpm as f64 - level).abs() / level < 0.05, "{lpm} vs {level}");
    }

    #[test]
    fn no_flow_is_never_steady() {
        assert_eq!(steady_run(30, 0.0, |_| 0.0), None);
    }

    #[test]
    fn flow_that_stops_breaks_the_stretch() {
        let mut m = Meter::new();
        let mut s = SteadyFlow::new(0);
        for _ in 0..3 {
            s.step(m.step(1.5), m.now_cyc(), CPS);
        }
        for _ in 0..10 {
            assert_eq!(s.step(m.step(0.0), m.now_cyc(), CPS), None);
        }
    }

    // ---- saved full flow ----
    #[test]
    fn full_flow_is_only_raised() {
        assert_eq!(full_flow_raise(FULL_FLOW_UNSET, 1.5), Some(1500));
        assert_eq!(full_flow_raise(1500, 1.6), Some(1600));
        assert_eq!(full_flow_raise(1500, 1.4), None);
        assert_eq!(full_flow_raise(1500, 1.5), None);
        assert_eq!(full_flow_raise(u16::MAX, 1.2), Some(1200)); // erased flash = not set
    }

    #[test]
    fn full_flow_units() {
        assert_eq!(full_flow_lpm(FULL_FLOW_UNSET), None);
        assert_eq!(full_flow_lpm(u16::MAX), None);
        assert_eq!(full_flow_lpm(2345), Some(2.345));
        assert_eq!(lpm_to_ml_min(0.0), 1); // never saves "not set" by accident
    }

    // ---- drive ----
    /// Pump model: flow = full * duty^0.7 (a pump moves less than its duty share)
    fn pump_flow(full: f64, duty: u8) -> f64 {
        full * (duty as f64 / 100.0).powf(0.7)
    }

    /// Run a dose with a saved full flow; returns the duty at every step
    fn dose(steps: u32, saved: Option<f32>, flow: impl Fn(u8, u32) -> f64) -> Vec<u8> {
        let mut m = Meter::new();
        let mut d = Drive::start(0);
        let mut duties = Vec::new();
        for k in 1..=steps {
            let t = k * 100;
            let mark = m.step(flow(d.duty_pct(), t));
            d = d.step(t, mark, CPS, saved);
            duties.push(d.duty_pct());
        }
        duties
    }

    #[test]
    fn kick_is_full_power_then_pwm() {
        let duties = dose(20, Some(1.5), |d, _| pump_flow(1.5, d));
        let kick = (P_PUMP_KICK_MS / 100) as usize;
        assert!(duties[..kick - 1].iter().all(|&d| d == 100), "{duties:?}");
        assert_eq!(duties[kick], P_PUMP_PWM_START_PCT, "{duties:?}");
    }

    #[test]
    fn pwm_settles_on_the_target_flow() {
        let full = 1.5;
        let target = full * P_PUMP_TARGET_FLOW_PCT as f64 / 100.0;
        let mut m = Meter::new();
        let mut d = Drive::start(0);
        let mut flow = 0.0;
        for k in 1..=300 {
            flow = pump_flow(full, d.duty_pct());
            d = d.step(k * 100, m.step(flow), CPS, Some(full as f32));
        }
        assert!((flow - target).abs() / target < 0.05, "flow {flow:.3} vs target {target:.3}, duty {}", d.duty_pct());
    }

    #[test]
    fn weak_flow_drives_the_duty_up_to_full() {
        // The pump can only reach half the saved full flow: the duty climbs to 100
        let duties = dose(200, Some(1.5), |d, _| pump_flow(0.75, d));
        assert_eq!(*duties.last().unwrap(), 100, "{duties:?}");
    }

    #[test]
    fn stalled_flow_under_pwm_means_full_power() {
        let duties = dose(40, Some(1.5), |d, t| if t < 1500 { pump_flow(1.5, d) } else { 0.0 });
        assert!(duties.contains(&P_PUMP_PWM_START_PCT));
        assert_eq!(*duties.last().unwrap(), 100);
    }

    #[test]
    fn no_full_flow_saved_stays_at_full_power() {
        let duties = dose(40, None, |d, _| pump_flow(1.5, d));
        assert!(duties.iter().all(|&d| d == 100), "{duties:?}");
    }

    #[test]
    fn full_flow_learned_mid_dose_starts_pwm() {
        let mut m = Meter::new();
        let mut d = Drive::start(0);
        for k in 1..=10 {
            d = d.step(k * 100, m.step(1.5), CPS, None);
        }
        assert_eq!(d, Drive::Full);
        d = d.step(1100, m.step(1.5), CPS, Some(1.5));
        assert_eq!(d.duty_pct(), P_PUMP_PWM_START_PCT);
    }

    #[test]
    fn peak_too_high_is_reported_once_the_duty_is_stuck() {
        // Saved full flow 1.5 but this valve only gets 0.75 at full power:
        // target 0.9 can't be reached, the duty pins at 100 (not cycling)
        let mut m = Meter::new();
        let mut d = Drive::start(0);
        let mut first_stuck = None;
        for k in 1..=200u32 {
            d = d.step(k * 100, m.step(pump_flow(0.75, d.duty_pct())), CPS, Some(1.5));
            if d.pwm_stuck() == Some(true) && first_stuck.is_none() {
                first_stuck = Some(k * 100);
            }
        }
        assert_eq!(d.duty_pct(), 100);
        let t = first_stuck.expect("never reported");
        // reported only after the duty sat at 100 for P_PUMP_PWM_STUCK_MS
        assert!(t >= P_PUMP_KICK_MS + P_PUMP_PWM_STUCK_MS, "at {t} ms");
    }

    #[test]
    fn regulating_pwm_is_not_stuck() {
        let mut m = Meter::new();
        let mut d = Drive::start(0);
        for k in 1..=200u32 {
            d = d.step(k * 100, m.step(pump_flow(1.5, d.duty_pct())), CPS, Some(1.5));
            assert_ne!(d.pwm_stuck(), Some(true), "at {} ms, duty {}", k * 100, d.duty_pct());
        }
        assert_eq!(d.pwm_stuck(), Some(false));
        assert_eq!(Drive::start(0).pwm_stuck(), None);
        assert_eq!(Drive::Full.pwm_stuck(), None);
    }

    #[test]
    fn pwm_adjust_limits() {
        assert_eq!(pwm_adjust(50, 1.0, None), 100);
        assert_eq!(pwm_adjust(100, 1.0, Some(0.1)), 100);
        assert_eq!(pwm_adjust(P_PUMP_PWM_MIN_PCT, 1.0, Some(5.0)), P_PUMP_PWM_MIN_PCT);
        assert!(pwm_adjust(50, 1.0, Some(0.8)) > 50);
        assert!(pwm_adjust(50, 1.0, Some(1.2)) < 50);
        assert_eq!(pwm_adjust(50, 1.0, Some(1.0)), 50);
    }

    // ---- RELEARN flow check ----
    fn check_run(flow: f64) -> (Option<f32>, Vec<(bool, bool)>) {
        let mut m = Meter::new();
        let mut c = FlowCheck::start(0);
        let mut outs = Vec::new();
        for k in 1..=200 {
            let open = c.outputs().1;
            let mark = m.step(if open { flow } else { 0.0 });
            c = c.step(k * 100, mark, m.now_cyc(), CPS);
            outs.push(c.outputs());
            if let FlowCheck::Done(r) = c {
                return (r, outs);
            }
        }
        panic!("flow check never finished");
    }

    #[test]
    fn flow_check_finds_the_full_flow() {
        let (r, outs) = check_run(2.4);
        assert!((r.unwrap() - 2.4).abs() < 0.03, "{r:?}");
        // pump builds pressure with the valves closed first, and stops last
        assert_eq!(outs[0], (true, false));
        assert!(outs.contains(&(true, true)));
        assert_eq!(*outs.last().unwrap(), (false, false));
        let pressure_steps = outs.iter().take_while(|o| **o == (true, false)).count();
        assert!(pressure_steps as u32 * 100 + 100 >= P_PRECONTROL_MS);
    }

    #[test]
    fn flow_check_without_flow_gives_up() {
        let (r, outs) = check_run(0.0);
        assert_eq!(r, None);
        let open_steps = outs.iter().filter(|o| **o == (true, true)).count() as u32;
        assert!(open_steps * 100 >= P_FULL_FLOW_CHECK_S * 1000 - 100, "{open_steps}");
    }
}
