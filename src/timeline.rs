//! Pure, zero-allocation animation timeline for CursorPop.
//!
//! Apple-like shake-to-locate phases:
//! * **Grow (`150 ms` default):** snappy cubic ease-out (`1 - (1 - t)^3`).
//! * **Velocity-Aware Hold (`600 ms` default):** stays at `max_scale` and
//!   refreshes only while continued oscillating shake energy is observed,
//!   bounded by a hard maximum hold ceiling so normal linear mouse movement
//!   can never pin the cursor enlarged indefinitely.
//! * **Shrink (`230 ms` default):** smooth cubic ease-in-out (smoothstep
//!   `3t^2 - 2t^3`) that departs gently from `Hold`, glides symmetrically
//!   through the middle (`50%` at `t = 0.5`), reaches exact `1.0x` at
//!   `t = 1.0` with zero sticky tail, and unconditionally transitions to
//!   [`PopPhase::Done`] once `elapsed >= shrink_ms`.
//! * **Mid-Shrink Re-Inflation:** smoothly re-enters `Grow` from the current
//!   instantaneous scale with proportional remaining duration.
//!
//! No Win32 dependency; exercised directly by deterministic unit tests.

/// Default cubic ease-out grow duration (ms).
pub const DEFAULT_GROW_MS: f32 = 150.0;
/// Default velocity-aware hold duration (ms) once shake energy subsides.
pub const DEFAULT_HOLD_MS: f32 = 600.0;
/// Default smooth cubic ease-in-out shrink duration (ms).
pub const DEFAULT_SHRINK_MS: f32 = 230.0;

/// Minimum measurement window (ms) for hold-refresh velocity so a single raw
/// delta cannot compute an artificial speed spike from a 0 ms interval.
const HOLD_ENERGY_WINDOW_MS: u64 = 35;
/// Maximum gap (ms) before the hold-energy accumulator resets.
const HOLD_ENERGY_MAX_SPAN_MS: u64 = 120;
/// Minimum horizontal delta (counts) considered part of an active hold shake.
const HOLD_MIN_STEP_COUNTS: f32 = 2.0;

/// Snappy cubic ease-out on `[0, 1]`: fast initial pop, smooth cushion to peak.
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

/// Smooth cubic ease-in-out (smoothstep `3t^2 - 2t^3`) remaining scale fraction
/// on `[0, 1]`: `1.0` at `t = 0` (`max_scale`), `0.5` at `t = 0.5`, and exact
/// `0.0` at `t = 1` (`1.0x`).
///
/// Zero-velocity start and finish eliminate both abrupt drops out of `Hold`
/// and long asymptotic sticky tails.
#[inline]
pub fn shrink_remaining_fraction(t: f32) -> f32 {
    if !t.is_finite() || t >= 1.0 {
        return 0.0;
    }
    if t <= 0.0 {
        return 1.0;
    }
    let ease = t * t * (3.0 - 2.0 * t);
    (1.0 - ease).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopConfig {
    pub max_scale: f32,
    pub grow_ms: f32,
    pub hold_ms: f32,
    pub shrink_ms: f32,
    pub drop_shadow: bool,
    /// Minimum oscillating shake speed (counts/sec) that refreshes `Hold`.
    pub hold_refresh_velocity: f32,
}

impl Default for PopConfig {
    fn default() -> Self {
        Self {
            max_scale: 3.5,
            grow_ms: DEFAULT_GROW_MS,
            hold_ms: DEFAULT_HOLD_MS,
            shrink_ms: DEFAULT_SHRINK_MS,
            drop_shadow: false,
            hold_refresh_velocity: 450.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopPhase {
    Grow {
        start_scale: f32,
        duration_ms: f32,
        elapsed_ms: f32,
    },
    Hold {
        remaining_ms: f32,
        total_elapsed_ms: f32,
    },
    Shrink {
        elapsed_ms: f32,
    },
    Done,
}

/// Stateful, pure, zero-allocation animation timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopTimeline {
    max_scale: f32,
    grow_ms: f32,
    hold_ms: f32,
    max_hold_total_ms: f32,
    shrink_ms: f32,
    hold_refresh_velocity: f32,
    phase: PopPhase,
    current_scale: f32,
    energy_window_start_ms: Option<u64>,
    energy_dist: f32,
    energy_last_dir: i8,
    energy_reversals: u8,
}

impl PopTimeline {
    pub fn new(
        max_scale: f32,
        grow_ms: f32,
        hold_ms: f32,
        shrink_ms: f32,
        hold_refresh_velocity: f32,
    ) -> Self {
        let max_scale = if max_scale.is_finite() {
            max_scale.clamp(1.0, 8.0)
        } else {
            3.5
        };
        let grow_ms = if grow_ms.is_finite() {
            grow_ms.clamp(1.0, 5000.0)
        } else {
            DEFAULT_GROW_MS
        };
        let hold_ms = if hold_ms.is_finite() {
            hold_ms.clamp(0.0, 5000.0)
        } else {
            DEFAULT_HOLD_MS
        };
        let shrink_ms = if shrink_ms.is_finite() {
            shrink_ms.clamp(1.0, 5000.0)
        } else {
            DEFAULT_SHRINK_MS
        };
        let hold_refresh_velocity = if hold_refresh_velocity.is_finite() {
            hold_refresh_velocity.max(50.0)
        } else {
            450.0
        };
        // Hard upper bound on continuous hold extension so even sustained
        // shaking eventually settles cleanly.
        let max_hold_total_ms = if hold_ms > 0.0 {
            (hold_ms * 3.0).max(hold_ms + 1200.0).min(5000.0)
        } else {
            0.0
        };
        Self {
            max_scale,
            grow_ms,
            hold_ms,
            max_hold_total_ms,
            shrink_ms,
            hold_refresh_velocity,
            phase: PopPhase::Grow {
                start_scale: 1.0,
                duration_ms: grow_ms,
                elapsed_ms: 0.0,
            },
            current_scale: 1.0,
            energy_window_start_ms: None,
            energy_dist: 0.0,
            energy_last_dir: 0,
            energy_reversals: 0,
        }
    }

    pub fn is_shrinking(&self) -> bool {
        matches!(self.phase, PopPhase::Shrink { .. })
    }

    pub fn shrink_ms(&self) -> f32 {
        self.shrink_ms
    }

    /// Hard terminal transition used by the wall-clock watchdog if external
    /// timing stalls during `Shrink`.
    pub fn force_done(&mut self) {
        self.current_scale = 1.0;
        self.phase = PopPhase::Done;
        self.reset_hold_energy();
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        matches!(self.phase, PopPhase::Done)
    }

    #[cfg(test)]
    pub fn phase(&self) -> PopPhase {
        self.phase
    }

    #[cfg(test)]
    pub fn current_scale(&self) -> f32 {
        self.current_scale
    }

    fn reset_hold_energy(&mut self) {
        self.energy_window_start_ms = None;
        self.energy_dist = 0.0;
        self.energy_last_dir = 0;
        self.energy_reversals = 0;
    }

    /// Advance the timeline by `dt_ms` (carrying overflow across phase boundaries).
    ///
    /// Guarantees that `Shrink` unconditionally clamps to `1.0`, transitions
    /// to [`PopPhase::Done`], and returns `None` once `elapsed >= shrink_ms`.
    pub fn advance(&mut self, dt_ms: f32) -> Option<f32> {
        let mut remain = if dt_ms.is_finite() && dt_ms > 0.0 {
            dt_ms
        } else {
            0.0
        };
        loop {
            match self.phase {
                PopPhase::Grow {
                    start_scale,
                    duration_ms,
                    elapsed_ms,
                } => {
                    let next = elapsed_ms + remain;
                    if next < duration_ms {
                        let t = (next / duration_ms).clamp(0.0, 1.0);
                        self.current_scale =
                            start_scale + (self.max_scale - start_scale) * ease_out_cubic(t);
                        self.phase = PopPhase::Grow {
                            start_scale,
                            duration_ms,
                            elapsed_ms: next,
                        };
                        return Some(self.current_scale);
                    }
                    remain = next - duration_ms;
                    self.current_scale = self.max_scale;
                    self.reset_hold_energy();
                    if self.hold_ms > 0.0 {
                        self.phase = PopPhase::Hold {
                            remaining_ms: self.hold_ms,
                            total_elapsed_ms: 0.0,
                        };
                        if remain == 0.0 {
                            return Some(self.current_scale);
                        }
                    } else {
                        self.phase = PopPhase::Shrink { elapsed_ms: 0.0 };
                    }
                }
                PopPhase::Hold {
                    remaining_ms,
                    total_elapsed_ms,
                } => {
                    let cap_left = (self.max_hold_total_ms - total_elapsed_ms).max(0.0);
                    let effective_rem = remaining_ms.min(cap_left);
                    if remain < effective_rem {
                        self.current_scale = self.max_scale;
                        self.phase = PopPhase::Hold {
                            remaining_ms: effective_rem - remain,
                            total_elapsed_ms: total_elapsed_ms + remain,
                        };
                        return Some(self.current_scale);
                    }
                    remain -= effective_rem;
                    self.reset_hold_energy();
                    self.phase = PopPhase::Shrink { elapsed_ms: 0.0 };
                }
                PopPhase::Shrink { elapsed_ms } => {
                    let next = elapsed_ms + remain;
                    if !next.is_finite() || next >= self.shrink_ms {
                        self.current_scale = 1.0;
                        self.phase = PopPhase::Done;
                        return None;
                    }
                    let t = (next / self.shrink_ms).clamp(0.0, 1.0);
                    if t >= 1.0 {
                        self.current_scale = 1.0;
                        self.phase = PopPhase::Done;
                        return None;
                    }
                    self.current_scale =
                        1.0 + (self.max_scale - 1.0) * shrink_remaining_fraction(t);
                    self.phase = PopPhase::Shrink { elapsed_ms: next };
                    return Some(self.current_scale);
                }
                PopPhase::Done => return None,
            }
        }
    }

    /// Refresh the hold countdown if `speed_cps` meets `hold_refresh_velocity`.
    /// Never affects `Grow`, `Shrink`, or `Done`, and respects the hard
    /// `max_hold_total_ms` cap.
    pub fn notify_motion_speed(&mut self, speed_cps: f32) {
        if !speed_cps.is_finite() || speed_cps < self.hold_refresh_velocity {
            return;
        }
        if let PopPhase::Hold {
            remaining_ms,
            total_elapsed_ms,
        } = &mut self.phase
        {
            let cap_left = (self.max_hold_total_ms - *total_elapsed_ms).max(0.0);
            if cap_left > 0.0 {
                *remaining_ms = self.hold_ms.min(cap_left);
            }
        }
    }

    /// Accumulate raw mouse deltas during `Hold` and refresh the hold countdown
    /// only when continued **oscillating** shake motion (at least one X-axis
    /// direction reversal over a real window) exceeds `hold_refresh_velocity`.
    ///
    /// Normal linear pointer aiming toward a UI target will NOT keep `Hold`
    /// alive, and `Shrink` is never extended or modified by raw motion.
    pub fn notify_raw_delta(&mut self, dx: f32, dy: f32, t_ms: u64) {
        if !matches!(self.phase, PopPhase::Hold { .. }) {
            return;
        }
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let ax = dx.abs();
        if ax < HOLD_MIN_STEP_COUNTS {
            return;
        }
        let step = dx.hypot(dy.abs().min(ax));
        let start = match self.energy_window_start_ms {
            Some(s) if t_ms >= s && t_ms.saturating_sub(s) <= HOLD_ENERGY_MAX_SPAN_MS => s,
            _ => {
                self.energy_window_start_ms = Some(t_ms);
                self.energy_dist = 0.0;
                self.energy_last_dir = 0;
                self.energy_reversals = 0;
                t_ms
            }
        };
        let dir = if dx > 0.0 { 1i8 } else { -1i8 };
        if self.energy_last_dir != 0 && self.energy_last_dir != dir {
            self.energy_reversals = self.energy_reversals.saturating_add(1);
        }
        self.energy_last_dir = dir;
        self.energy_dist += step;

        let win_ms = t_ms.saturating_sub(start);
        if win_ms >= HOLD_ENERGY_WINDOW_MS {
            if self.energy_reversals >= 1 {
                let speed = self.energy_dist * 1000.0 / win_ms as f32;
                self.notify_motion_speed(speed);
            }
            self.energy_window_start_ms = Some(t_ms);
            self.energy_dist = 0.0;
            self.energy_reversals = 0;
        }
    }

    /// Smoothly re-inflate back toward `max_scale` from the current scale if
    /// shrinking (or refresh `Hold` within its cap). Never snaps to `1.0x`.
    pub fn reinflate(&mut self) -> bool {
        match self.phase {
            PopPhase::Shrink { .. } => {
                let s = self.current_scale.clamp(1.0, self.max_scale);
                let span = (self.max_scale - 1.0).max(1e-4);
                let frac = ((s - 1.0) / span).clamp(0.0, 1.0);
                self.reset_hold_energy();
                if frac >= 0.995 {
                    self.current_scale = self.max_scale;
                    self.phase = PopPhase::Hold {
                        remaining_ms: self.hold_ms,
                        total_elapsed_ms: 0.0,
                    };
                } else {
                    self.phase = PopPhase::Grow {
                        start_scale: s,
                        duration_ms: (self.grow_ms * (1.0 - frac)).max(25.0),
                        elapsed_ms: 0.0,
                    };
                }
                true
            }
            PopPhase::Hold {
                remaining_ms,
                total_elapsed_ms,
            } => {
                let cap_left = (self.max_hold_total_ms - total_elapsed_ms).max(0.0);
                if cap_left <= 0.0 {
                    return false;
                }
                self.phase = PopPhase::Hold {
                    remaining_ms: remaining_ms.max(self.hold_ms).min(cap_left),
                    total_elapsed_ms,
                };
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_like_timeline_grow_hold_shrink_curves() {
        assert_eq!(DEFAULT_GROW_MS, 150.0);
        assert_eq!(DEFAULT_HOLD_MS, 600.0);
        assert_eq!(DEFAULT_SHRINK_MS, 230.0);

        let max = 3.5f32;
        let mut tl =
            PopTimeline::new(max, DEFAULT_GROW_MS, DEFAULT_HOLD_MS, DEFAULT_SHRINK_MS, 450.0);

        // Grow: snappy cubic ease-out, monotonic, cushions into peak.
        let mut prev = 1.0;
        let mut t = 0.0;
        while t < DEFAULT_GROW_MS {
            let s = tl.advance(5.0).unwrap();
            assert!(s >= prev - 1e-6, "grow reversed at t={t}");
            if (t + 5.0 - 75.0).abs() < 0.1 {
                assert!(
                    s > 1.0 + (max - 1.0) * 0.8,
                    "cubic ease-out should be fast ({s})"
                );
            }
            prev = s;
            t += 5.0;
        }
        assert!((prev - max).abs() < 1e-4, "must land at max_scale ({prev})");

        // Hold: steady at max_scale for 600 ms.
        for _ in 0..59 {
            let s = tl.advance(10.0).unwrap();
            assert!((s - max).abs() < 1e-5);
        }
        assert!((tl.advance(9.0).unwrap() - max).abs() < 1e-5);

        // Shrink: 230 ms smooth cubic ease-in-out glide back to exact 1.0x.
        let first_shrink = tl.advance(2.0).unwrap();
        assert!(max - first_shrink < (max - 1.0) * 0.01, "soft departure from hold");
        let mut prev = first_shrink;
        let mut shrunk = 1.0;
        while shrunk < DEFAULT_SHRINK_MS - 10.0 {
            let s = tl.advance(10.0).unwrap();
            assert!(s <= prev + 1e-5, "shrink must not bounce");
            assert!(s >= 1.0 - 1e-5, "shrink must not overshoot");
            prev = s;
            shrunk += 10.0;
        }
        assert!(prev < 1.05, "nearly settled near end ({prev})");
        assert!(tl.advance(20.0).is_none(), "finishes cleanly");
        assert!(tl.is_done());
        assert_eq!(tl.current_scale(), 1.0);
    }

    #[test]
    fn ease_in_out_shrink_curve_is_symmetric_monotonic_and_has_no_cliff_or_tail() {
        assert_eq!(shrink_remaining_fraction(0.0), 1.0);
        assert_eq!(shrink_remaining_fraction(-0.5), 1.0);
        assert_eq!(shrink_remaining_fraction(1.0), 0.0);
        assert_eq!(shrink_remaining_fraction(1.5), 0.0);
        assert_eq!(shrink_remaining_fraction(f32::NAN), 0.0);

        // First-half drop must be balanced (50%, never a >65% cliff).
        let mid = shrink_remaining_fraction(0.5);
        assert!((mid - 0.5).abs() < 1e-6, "expected 0.5 at midpoint, got {mid}");
        assert!(1.0 - mid <= 0.65, "first-half drop must not exceed 65%");

        // Symmetry: rem(t) + rem(1 - t) == 1.0 across the full curve.
        let mut prev = 1.0f32;
        for step in 1..=100 {
            let t = step as f32 / 100.0;
            let v = shrink_remaining_fraction(t);
            let sym = shrink_remaining_fraction(1.0 - t);
            assert!(v <= prev + 1e-6, "non-monotonic at t={t}: {v} > {prev}");
            assert!((0.0..=1.0).contains(&v));
            assert!(
                (v + sym - 1.0).abs() < 1e-5,
                "asymmetry at t={t}: {v} + {sym} != 1.0"
            );
            prev = v;
        }
        assert_eq!(prev, 0.0);
    }

    #[test]
    fn velocity_aware_hold_refreshes_on_oscillating_shake_not_linear_aiming() {
        // Direct speed API refreshes hold and drains when slow.
        let mut tl = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 450.0);
        assert!((tl.advance(150.0).unwrap() - 3.5).abs() < 1e-4);
        assert!((tl.advance(400.0).unwrap() - 3.5).abs() < 1e-4);
        tl.notify_motion_speed(650.0);
        assert!((tl.advance(450.0).unwrap() - 3.5).abs() < 1e-4);
        assert!(!tl.is_shrinking());
        tl.notify_motion_speed(150.0);
        let s = tl.advance(200.0).unwrap();
        assert!(tl.is_shrinking());
        assert!(s < 3.5);

        // Linear desktop aiming (even fast at 1200 counts/s) must NOT keep Hold alive!
        let mut linear = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 450.0);
        linear.advance(150.0); // enter Hold
        for i in 0..70 {
            let t = 1_000 + i * 10;
            linear.notify_raw_delta(12.0, 2.0, t); // 1200 counts/s linear move right
            linear.advance(10.0);
        }
        assert!(
            linear.is_shrinking() || linear.is_done(),
            "linear pointer movement must not pin Hold open, phase={:?}",
            linear.phase()
        );

        // Oscillating shake motion during Hold DOES refresh Hold, up to the hard cap.
        let mut osc = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 450.0);
        osc.advance(150.0);
        for i in 0..90 {
            let t = 2_000 + i * 10;
            let dir = if (i / 2) % 2 == 0 { 15.0 } else { -15.0 };
            osc.notify_raw_delta(dir, 0.0, t);
            osc.advance(10.0);
        }
        assert!(
            matches!(osc.phase(), PopPhase::Hold { .. }),
            "active oscillating shake should extend Hold past 600 ms"
        );
        // Continuing past the hard hold cap (1800 ms) must still force Shrink -> Done.
        for i in 90..350 {
            let t = 2_000 + i * 10;
            let dir = if (i / 2) % 2 == 0 { 15.0 } else { -15.0 };
            osc.notify_raw_delta(dir, 0.0, t);
            if osc.advance(10.0).is_none() {
                break;
            }
        }
        assert!(osc.is_done(), "hard hold ceiling must guarantee eventual settle");
    }

    #[test]
    fn mid_shrink_reinflation_grows_smoothly_from_current_scale_without_snapping() {
        let mut tl = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 450.0);
        tl.advance(150.0); // grow
        tl.advance(600.0); // hold
        let mid_scale = tl.advance(100.0).unwrap(); // mid-shrink
        assert!(tl.is_shrinking());
        assert!(mid_scale > 1.2 && mid_scale < 3.3, "mid_scale={mid_scale}");

        assert!(tl.reinflate());
        match tl.phase() {
            PopPhase::Grow {
                start_scale,
                duration_ms,
                elapsed_ms,
            } => {
                assert!((start_scale - mid_scale).abs() < 1e-6);
                assert!(duration_ms < 150.0 && duration_ms >= 25.0);
                assert_eq!(elapsed_ms, 0.0);
            }
            other => panic!("expected Grow after reinflate, got {other:?}"),
        }

        // First step after reinflate never snaps back down to 1.0x.
        let s1 = tl.advance(5.0).unwrap();
        assert!(s1 >= mid_scale, "reinflate dropped from {mid_scale} to {s1}");
        let peak = tl.advance(200.0).unwrap();
        assert!((peak - 3.5).abs() < 1e-4);
        assert!(matches!(tl.phase(), PopPhase::Hold { .. }));
    }

    #[test]
    fn shrink_unconditionally_reaches_done_across_all_valid_durations() {
        for &shrink_ms in &[40.0f32, 100.0, 230.0, 280.0, 600.0, 1200.0, 2000.0] {
            let mut tl = PopTimeline::new(3.5, 150.0, 100.0, shrink_ms, 450.0);
            tl.advance(150.0);
            tl.advance(100.0);
            // Advance with small steps + occasional zero/NaN dt_ms noise.
            let mut elapsed = 0.0f32;
            let mut steps = 0usize;
            while !tl.is_done() {
                if steps % 7 == 0 {
                    let _ = tl.advance(0.0);
                    let _ = tl.advance(f32::NAN);
                }
                let dt = 8.333f32;
                let res = tl.advance(dt);
                elapsed += dt;
                steps += 1;
                if res.is_none() {
                    break;
                }
                assert!(
                    elapsed <= shrink_ms + dt,
                    "Shrink outlived shrink_ms={shrink_ms} (elapsed={elapsed})"
                );
            }
            assert!(tl.is_done(), "must reach Done for shrink_ms={shrink_ms}");
            assert_eq!(tl.current_scale(), 1.0);
            assert!(tl.advance(16.0).is_none());
        }
    }

    #[test]
    fn notify_raw_delta_and_jitter_never_extend_or_stall_shrink() {
        let mut tl = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 450.0);
        tl.advance(150.0);
        tl.advance(600.0);
        assert!(tl.advance(10.0).is_some());
        assert!(tl.is_shrinking());

        let mut t = 5_000u64;
        let mut shrink_elapsed = 10.0f32;
        while shrink_elapsed < 280.0 {
            // Hammer Shrink with both high-speed motion and micro-jitter.
            let dx = if (t / 10) % 2 == 0 { 25.0 } else { -25.0 };
            tl.notify_raw_delta(dx, 0.0, t);
            tl.notify_motion_speed(2000.0);
            t += 10;
            shrink_elapsed += 10.0;
            let out = tl.advance(10.0);
            if shrink_elapsed >= 280.0 {
                assert!(out.is_none(), "Shrink must finish at exact 280 ms");
            }
        }
        assert!(tl.is_done());
        assert_eq!(tl.current_scale(), 1.0);
    }

    #[test]
    fn repeated_reinflate_then_stop_always_terminates_cleanly() {
        let mut tl = PopTimeline::new(3.5, 150.0, 600.0, 280.0, 450.0);
        tl.advance(150.0); // grow
        for _ in 0..3 {
            tl.advance(600.0); // hold
            assert!(tl.advance(120.0).is_some()); // mid-shrink
            assert!(tl.is_shrinking());
            assert!(tl.reinflate());
            tl.advance(200.0); // finish proportional re-grow into Hold
            assert!(matches!(tl.phase(), PopPhase::Hold { .. }));
        }
        // Now user stops moving: must drain Hold and Shrink cleanly to Done.
        let mut total = 0.0f32;
        while tl.advance(10.0).is_some() {
            total += 10.0;
            assert!(total < 1200.0, "stalled after reinflate stop at {total} ms");
        }
        assert!(tl.is_done());
        assert_eq!(tl.current_scale(), 1.0);
    }
}
