//! Pure, unit-testable "in-place shake" detector.
//!
//! Design:
//! * Raw input events arrive at up to 1000+ Hz, where each individual delta
//!   can be ~1 px. Deltas are therefore accumulated into small fixed time
//!   buckets (10 ms) so velocity/step thresholds are polling-rate agnostic.
//! * Buckets live in a ring buffer covering `window_ms` (~350 ms).
//! * The buffer is cut into runs of consecutive same-direction X motion
//!   ("segments"). A shake is reported only when the trailing run has at
//!   least `min_reversals + 1` alternating segments, every one of them
//!   travelling fast enough, and the entire path fits inside a tight
//!   `max_box_px` bounding box — i.e. shaking in place, not sweeping across
//!   the screen or scrubbing a timeline.
//!
//! This module has no Win32 dependency and is exercised entirely by tests.

use crate::config::Sensitivity;
use std::collections::VecDeque;

/// Raw input events are merged into buckets of this width (ms).
pub const BUCKET_MS: u64 = 10;
/// Hard cap on buffered buckets (safety against odd timestamps).
const MAX_BUCKETS: usize = 256;

#[derive(Debug, Clone, Copy)]
struct Bucket {
    /// Timestamp of the first event in this bucket.
    t_ms: u64,
    dx: f32,
    dy: f32,
}

#[derive(Debug, Clone)]
struct Params {
    window_ms: u64,
    min_velocity: f32,
    min_step_px: f32,
    min_reversals: usize,
    max_box_px: f32,
    cooldown_ms: u64,
}

/// Stateful detector. Feed it raw mouse deltas with millisecond timestamps;
/// `push` returns `true` on the single event that completes a shake.
#[derive(Debug, Clone)]
pub struct ShakeDetector {
    buckets: VecDeque<Bucket>,
    params: Params,
    last_trigger_ms: Option<u64>,
}

impl ShakeDetector {
    pub fn new(sensitivity: &Sensitivity) -> Self {
        Self::with_cooldown(sensitivity, 350)
    }

    /// `cooldown_ms` prevents an immediate re-trigger while the user keeps
    /// shaking (the buffer is also cleared on every trigger).
    pub fn with_cooldown(sensitivity: &Sensitivity, cooldown_ms: u64) -> Self {
        Self {
            buckets: VecDeque::with_capacity(64),
            params: Params {
                window_ms: sensitivity.window_ms.max(1) as u64,
                min_velocity: sensitivity.min_velocity.max(1.0),
                min_step_px: sensitivity.min_step_px.max(0.5),
                min_reversals: sensitivity.min_reversals.max(1) as usize,
                max_box_px: sensitivity.max_box_px.max(1.0),
                cooldown_ms,
            },
            last_trigger_ms: None,
        }
    }

    /// Forget all buffered motion (called after a trigger and on config reload).
    pub fn reset(&mut self) {
        self.buckets.clear();
    }

    /// Clear buffered motion and cooldown (e.g. when the user pauses/resumes).
    pub fn reset_all(&mut self) {
        self.buckets.clear();
        self.last_trigger_ms = None;
    }

    /// Feed one raw delta. Returns `true` if this delta completes an
    /// in-place shake. Zero deltas update nothing except pruning.
    pub fn push(&mut self, dx: f32, dy: f32, t_ms: u64) -> bool {
        // Drop buckets that fell out of the sliding window.
        let cutoff = t_ms.saturating_sub(self.params.window_ms);
        while let Some(front) = self.buckets.front() {
            if front.t_ms < cutoff {
                self.buckets.pop_front();
            } else {
                break;
            }
        }

        if dx == 0.0 && dy == 0.0 {
            return false;
        }

        match self.buckets.back_mut() {
            Some(back) if t_ms < back.t_ms + BUCKET_MS => {
                // Same 10 ms bucket: accumulate.
                back.dx += dx;
                back.dy += dy;
            }
            _ => {
                if let Some(back) = self.buckets.back() {
                    // A gap larger than the whole window means a pause in
                    // motion; anything older is irrelevant.
                    if t_ms.saturating_sub(back.t_ms) > self.params.window_ms {
                        self.buckets.clear();
                    }
                }
                if self.buckets.len() >= MAX_BUCKETS {
                    self.buckets.pop_front();
                }
                self.buckets.push_back(Bucket { t_ms, dx, dy });
            }
        }

        self.evaluate(t_ms)
    }

    fn evaluate(&mut self, now_ms: u64) -> bool {
        if let Some(last) = self.last_trigger_ms {
            if now_ms.saturating_sub(last) < self.params.cooldown_ms {
                return false;
            }
        }

        let n = self.buckets.len();
        let min_segments = self.params.min_reversals + 1;
        if n < min_segments {
            return false;
        }

        let p = &self.params;

        // Pass 1: cut the window into runs of consecutive same-direction
        // X motion, ignoring buckets that move less than `min_step_px`.
        struct Seg {
            dir: i8,
            first: usize,
            last: usize,
            dist: f32,
            /// Mean horizontal speed of the segment clears `min_velocity`.
            fast: bool,
        }

        let mut segs: Vec<Seg> = Vec::with_capacity(n);
        for i in 0..n {
            let b = self.buckets[i];
            let ax = b.dx.abs();
            if ax < p.min_step_px {
                continue;
            }
            let dir = if b.dx > 0.0 { 1i8 } else { -1i8 };
            match segs.last_mut() {
                // Only merge with the immediately preceding bucket, so a
                // pause or an ignored bucket breaks the segment.
                Some(seg) if seg.dir == dir && seg.last + 1 == i => {
                    seg.last = i;
                    seg.dist += ax;
                }
                _ => segs.push(Seg {
                    dir,
                    first: i,
                    last: i,
                    dist: ax,
                    fast: false,
                }),
            }
        }

        // Pass 2: mean speed of each segment = travel / elapsed time. The
        // trailing bucket is still open, so it is credited at least one
        // nominal bucket width.
        for seg in segs.iter_mut() {
            let start_t = self.buckets[seg.first].t_ms;
            let end_t = if seg.last + 1 < n {
                self.buckets[seg.last + 1].t_ms
            } else {
                now_ms.max(start_t + BUCKET_MS)
            };
            let dur_ms = end_t.saturating_sub(start_t).max(BUCKET_MS) as f32;
            seg.fast = seg.dist * 1000.0 / dur_ms >= p.min_velocity;
        }

        // The trailing run of fast segments must contain enough reversals.
        let mut run_start = segs.len();
        let mut run_segments = 0usize;
        for seg in segs.iter().rev() {
            if !seg.fast {
                break;
            }
            run_start -= 1;
            run_segments += 1;
        }
        if run_segments < min_segments {
            return false;
        }

        // Bounding box of the actual path across the trailing run.
        let first_idx = segs[run_start].first;
        let mut x = 0.0f32;
        let mut y = 0.0f32;
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        for b in self.buckets.iter().skip(first_idx) {
            x += b.dx;
            y += b.dy;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        if (max_x - min_x) > p.max_box_px || (max_y - min_y) > p.max_box_px {
            return false;
        }

        self.last_trigger_ms = Some(now_ms);
        self.buckets.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Sensitivity;

    fn default_detector() -> ShakeDetector {
        ShakeDetector::new(&Sensitivity::default())
    }

    /// Feeds events every `step_ms` and returns the index of the first event
    /// that triggered, if any.
    fn feed(det: &mut ShakeDetector, deltas: &[(f32, f32)], step_ms: u64, start_ms: u64) -> Option<usize> {
        let mut triggered = None;
        for (i, &(dx, dy)) in deltas.iter().enumerate() {
            let t = start_ms + i as u64 * step_ms;
            if det.push(dx, dy, t) && triggered.is_none() {
                triggered = Some(i);
            }
        }
        triggered
    }

    fn alternating_x(n: usize, amp: f32) -> Vec<(f32, f32)> {
        (0..n)
            .map(|i| (if i % 2 == 0 { amp } else { -amp }, 0.0))
            .collect()
    }

    #[test]
    fn in_place_rapid_shake_triggers() {
        let mut det = default_detector();
        // 12 ms between events, +/-14 px: ~1167 px/s, 14 px box.
        let seq = alternating_x(20, 14.0);
        let at = feed(&mut det, &seq, 12, 1_000);
        let at = at.expect("in-place shake must trigger");
        // 4 reversals need 5 swings => no earlier than the 5th event.
        assert!(at >= 4, "triggered suspiciously early at index {at}");
        assert!(at <= 8, "triggered too late at index {at}");
    }

    #[test]
    fn shake_bucketed_at_1000hz_polling_still_triggers() {
        // 1 kHz mouse: ~1.1 px per 1 ms event; shaking +/-35 px every ~36 ms.
        // Per-event deltas are tiny, so this only works if the detector
        // aggregates into buckets before applying thresholds.
        let mut det = default_detector();
        let mut t = 5_000u64;
        let mut triggered = false;
        for cycle in 0..14 {
            let dir = if cycle % 2 == 0 { 1.0 } else { -1.0 };
            for _ in 0..40 {
                // 40 ms per swing, 1.25 px/ms => 1250 px/s
                if det.push(dir * 1.25, 0.0, t) {
                    triggered = true;
                }
                t += 1;
            }
        }
        assert!(triggered, "1 kHz-polled shake must trigger");
    }

    #[test]
    fn long_linear_sweep_does_not_trigger() {
        let mut det = default_detector();
        // Steady 1500 px/s sweep to the right for 600 ms.
        let seq: Vec<(f32, f32)> = (0..60).map(|_| (12.0, 0.0)).collect();
        assert_eq!(feed(&mut det, &seq, 8, 0), None);
        // ...and the same sweep back to the left.
        let seq: Vec<(f32, f32)> = (0..60).map(|_| (-12.0, 0.0)).collect();
        assert_eq!(feed(&mut det, &seq, 8, 480), None);
    }

    #[test]
    fn slow_circles_do_not_trigger() {
        let mut det = default_detector();
        // Radius 40 px, full circle every ~0.39 s: ~640 px/s per axis,
        // each 10 ms delta ~6.4 px (> min_step_px) but below min_velocity.
        let r = 40.0f32;
        let dtheta = 0.16f32;
        let mut seq = Vec::new();
        for k in 0..400 {
            let a0 = k as f32 * dtheta;
            let a1 = (k + 1) as f32 * dtheta;
            seq.push(((r * a1.cos() - r * a0.cos()), (r * a1.sin() - r * a0.sin())));
        }
        assert_eq!(feed(&mut det, &seq, 10, 0), None);
    }

    #[test]
    fn single_flick_does_not_trigger() {
        let mut det = default_detector();
        let mut seq = vec![(0.0, 0.0); 2];
        seq.push((85.0, 0.0));
        seq.extend(vec![(0.0, 0.0); 30]);
        assert_eq!(feed(&mut det, &seq, 10, 0), None);
    }

    #[test]
    fn single_fast_flick_with_overshoot_does_not_trigger() {
        // A quick flick right then a small correction back: only 1 reversal.
        let mut det = default_detector();
        let mut seq = vec![(30.0, 0.0), (35.0, 0.0), (-20.0, 0.0)];
        seq.extend(vec![(0.0, 0.0); 20]);
        assert_eq!(feed(&mut det, &seq, 10, 0), None);
    }

    #[test]
    fn wide_fast_scrub_across_screen_does_not_trigger() {
        // Fast back-and-forth like scrubbing a timeline: reversals and
        // velocity are fine, but the 150 px bounding box is not "in place".
        let mut det = default_detector();
        let seq = alternating_x(30, 150.0);
        assert_eq!(feed(&mut det, &seq, 16, 0), None);
    }

    #[test]
    fn too_few_reversals_do_not_trigger() {
        // 4 segments = 3 reversals (< 4 required).
        let mut det = default_detector();
        let seq = alternating_x(4, 14.0);
        assert_eq!(feed(&mut det, &seq, 12, 0), None);

        // One more swing (5 segments = 4 reversals) does trigger.
        let mut det = default_detector();
        let seq = alternating_x(5, 14.0);
        // 5th event lands 60 ms in; cooldown is irrelevant on first trigger.
        assert!(feed(&mut det, &seq, 12, 0).is_some());
    }

    #[test]
    fn diagonal_in_place_shake_triggers() {
        let mut det = default_detector();
        let seq: Vec<(f32, f32)> = (0..12)
            .map(|i| {
                let s = if i % 2 == 0 { 1.0 } else { -1.0 };
                (s * 15.0, s * 9.0)
            })
            .collect();
        assert!(feed(&mut det, &seq, 12, 0).is_some());
    }

    #[test]
    fn slow_shake_below_velocity_threshold_does_not_trigger() {
        let mut det = default_detector();
        // Same shape as a real shake, but only +/-3 px per 12 ms (~250 px/s).
        let seq = alternating_x(20, 3.0);
        assert_eq!(feed(&mut det, &seq, 12, 0), None);
    }

    #[test]
    fn cooldown_blocks_immediate_retrigger_and_reset_clears_state() {
        let mut det = default_detector();
        // Continuous shaking for 2 s at 12 ms per swing.
        let seq = alternating_x(160, 14.0);
        let mut trigger_times = Vec::new();
        for (i, &(dx, dy)) in seq.iter().enumerate() {
            let t = i as u64 * 12;
            if det.push(dx, dy, t) {
                trigger_times.push(t);
            }
        }
        assert!(trigger_times.len() >= 2, "long shaking should re-trigger after cooldown");
        for w in trigger_times.windows(2) {
            assert!(
                w[1] - w[0] >= 350,
                "re-trigger {} ms after previous (cooldown 350 ms)",
                w[1] - w[0]
            );
        }

        det.reset_all();
        assert_eq!(feed(&mut det, &alternating_x(20, 14.0), 12, 100_000), Some(4));
    }

    #[test]
    fn gaps_in_motion_break_the_shake() {
        let mut det = default_detector();
        // 2 swings, 500 ms pause, 2 more swings: never 5 within 350 ms.
        let mut t = 0u64;
        for i in 0..2 {
            det.push(if i % 2 == 0 { 14.0 } else { -14.0 }, 0.0, t);
            t += 12;
        }
        t += 500;
        for i in 0..2 {
            assert!(!det.push(if i % 2 == 0 { 14.0 } else { -14.0 }, 0.0, t));
            t += 12;
        }
    }

    #[test]
    fn tiny_jitter_does_not_accumulate_into_a_shake() {
        let mut det = default_detector();
        // 1 px back-and-forth jitter at 12 ms: below min_step_px and velocity.
        let seq = alternating_x(60, 1.0);
        assert_eq!(feed(&mut det, &seq, 12, 0), None);
    }
}
