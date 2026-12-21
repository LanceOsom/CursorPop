//! Pure, unit-testable "in-place shake" detector.
//!
//! Design:
//! * Raw input events arrive at up to 1000+ Hz, where each individual delta
//!   can be ~1 px. Deltas are therefore accumulated into small fixed time
//!   buckets (10 ms) so velocity/step thresholds are polling-rate agnostic.
//! * Buckets live in a ring buffer covering `window_ms` (default 750 ms,
//!   enough for a ~3 Hz hand wiggle to complete 5 swings).
//! * The buffer is cut into runs of consecutive same-direction X motion
//!   ("segments"). A shake is reported only when the trailing run has at
//!   least `min_reversals + 1` fast, strictly alternating segments, the
//!   entire path fits inside a `max_box_px` bounding box — i.e. shaking in
//!   place, not sweeping across the screen or scrubbing a timeline.
//! * A direction reversal always starts a new bucket (even inside the same
//!   10 ms window), so slow motion does not cancel a burst at a bucket edge.
//! * Leading slow buckets in a same-direction run are trimmed before the
//!   speed and bounding-box checks, so a slow warm-up cannot dilute the
//!   first rapid swing or inflate the burst's path.
//!
//! Raw input deltas are device counts (mickeys), independent of the Windows
//! pointer-speed setting; defaults are sized for 800-1600 DPI mice.
//!
//! This module has no Win32 dependency and is exercised entirely by tests.

use crate::config::Sensitivity;
use std::collections::VecDeque;

/// Raw input events are merged into buckets of this width (ms).
pub const BUCKET_MS: u64 = 10;
/// Hard cap on buffered buckets (safety against odd timestamps).
const MAX_BUCKETS: usize = 256;

/// Result of feeding one delta to the detector. `Triggered` is the only
/// outcome that pops the overlay; the other variants exist so `--debug` can
/// say exactly which gate rejected the motion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PushOutcome {
    /// Zero movement in this report.
    Idle,
    /// Post-trigger cooldown is still active.
    Cooldown { remaining_ms: u64 },
    /// Fewer than `needed` fast, alternating X swings in the trailing run.
    NotEnoughSwings {
        fast_swings: usize,
        needed: usize,
        box_w: f32,
        box_h: f32,
    },
    /// Enough fast swings, but the path is too wide/tall to be "in place".
    TooWide { box_w: f32, box_h: f32, max_box: f32 },
    /// A shake completed on this delta.
    Triggered,
}

impl PushOutcome {
    /// Short stable tag for log throttling.
    pub fn kind(&self) -> &'static str {
        match self {
            PushOutcome::Idle => "idle",
            PushOutcome::Cooldown { .. } => "cooldown",
            PushOutcome::NotEnoughSwings { .. } => "not_enough_swings",
            PushOutcome::TooWide { .. } => "too_wide",
            PushOutcome::Triggered => "triggered",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    /// Timestamp of the first event in this bucket.
    t_ms: u64,
    dx: f32,
    dy: f32,
}

/// One run of consecutive same-direction X buckets.
#[derive(Debug, Clone, Copy)]
struct Seg {
    dir: i8,
    first: usize,
    last: usize,
    dist: f32,
    fast: bool,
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
    /// Scratch buffer reused across evaluations (no per-event allocation
    /// once warmed up).
    segs: Vec<Seg>,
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
            buckets: VecDeque::with_capacity(16),
            segs: Vec::with_capacity(16),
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

    /// Forget all buffered motion (called after an animation and on reload).
    pub fn reset(&mut self) {
        self.buckets.clear();
        self.segs.clear();
    }

    /// Clear buffered motion and cooldown (e.g. when the user pauses/resumes,
    /// after an animation settles, or after a trigger is rejected/filtered)
    /// so the next valid burst is evaluated fresh instead of returning
    /// `Cooldown`.
    pub fn reset_all(&mut self) {
        self.reset();
        self.last_trigger_ms = None;
        if self.buckets.capacity() > 64 {
            self.buckets.shrink_to(32);
        }
        if self.segs.capacity() > 64 {
            self.segs.shrink_to(32);
        }
    }

    /// Feed one raw delta. Returns `true` if this delta completes an
    /// in-place shake. Zero deltas update nothing except pruning.
    #[cfg(test)]
    pub fn push(&mut self, dx: f32, dy: f32, t_ms: u64) -> bool {
        self.push_detailed(dx, dy, t_ms) == PushOutcome::Triggered
    }

    /// Like [`ShakeDetector::push`], but reports which gate rejected the
    /// motion. Used by the `--debug` trace; cheap when logging is off.
    pub fn push_detailed(&mut self, dx: f32, dy: f32, t_ms: u64) -> PushOutcome {
        if !self.ingest_delta(dx, dy, t_ms) {
            return PushOutcome::Idle;
        }
        self.evaluate_with_reversals(t_ms, self.params.min_reversals, true)
    }

    /// Shorter burst detector used only while the overlay is shrinking so a
    /// follow-up shake smoothly re-inflates the cursor without needing 5 full
    /// swings inside the 280 ms shrink window. Still rejects single flicks
    /// and slow aiming.
    pub fn push_reinflate(&mut self, dx: f32, dy: f32, t_ms: u64) -> bool {
        if !self.ingest_delta(dx, dy, t_ms) {
            return false;
        }
        let needed = self.params.min_reversals.min(2);
        self.evaluate_with_reversals(t_ms, needed, false) == PushOutcome::Triggered
    }

    fn ingest_delta(&mut self, dx: f32, dy: f32, t_ms: u64) -> bool {
        // Drop buckets that fell out of the sliding window.
        let cutoff = t_ms.saturating_sub(self.params.window_ms);
        while let Some(front) = self.buckets.front() {
            if front.t_ms < cutoff {
                self.buckets.pop_front();
            } else {
                break;
            }
        }

        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return false;
        }

        // Accumulate into the open 10 ms bucket only in the same X
        // direction. Opposite-direction motion (e.g. a rapid reversal at a
        // misaligned bucket edge right after a slow warm-up) starts a fresh
        // bucket so the two swings cannot cancel into a slow/empty bucket.
        let same_direction = self.buckets.back().map_or(false, |back| {
            back.dx == 0.0 || dx == 0.0 || (back.dx > 0.0) == (dx > 0.0)
        });
        match self.buckets.back_mut() {
            Some(back)
                if same_direction
                    && t_ms >= back.t_ms
                    && t_ms < back.t_ms.saturating_add(BUCKET_MS) =>
            {
                // Same 10 ms bucket and direction: accumulate.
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
                let t_ms = self.buckets.back().map_or(t_ms, |b| t_ms.max(b.t_ms));
                self.buckets.push_back(Bucket { t_ms, dx, dy });
            }
        }
        true
    }

    fn evaluate_with_reversals(
        &mut self,
        now_ms: u64,
        min_reversals: usize,
        enforce_cooldown: bool,
    ) -> PushOutcome {
        if enforce_cooldown {
            if let Some(last) = self.last_trigger_ms {
                let elapsed = now_ms.saturating_sub(last);
                if elapsed < self.params.cooldown_ms {
                    return PushOutcome::Cooldown {
                        remaining_ms: self.params.cooldown_ms - elapsed,
                    };
                }
            }
        }

        let n = self.buckets.len();
        let min_segments = min_reversals + 1;

        // Pass 1: cut the window into runs of consecutive same-direction
        // X motion, skipping buckets that move less than `min_step_px`
        // (they also break a run, so a pause splits a swing).
        self.segs.clear();
        for i in 0..n {
            let b = self.buckets[i];
            let ax = b.dx.abs();
            if ax < self.params.min_step_px {
                continue;
            }
            let dir = if b.dx > 0.0 { 1i8 } else { -1i8 };
            match self.segs.last_mut() {
                Some(seg) if seg.dir == dir && seg.last + 1 == i => {
                    seg.last = i;
                    seg.dist += ax;
                }
                _ => self.segs.push(Seg {
                    dir,
                    first: i,
                    last: i,
                    dist: ax,
                    fast: false,
                }),
            }
        }

        // Pass 2: trim any slow warm-up prefix from each same-direction run,
        // then measure mean speed over what remains. A slow drift followed
        // by a hard swing can land in adjacent buckets of the same segment;
        // the fast suffix must still count as a swing and the slow prefix
        // must not dilute its velocity or inflate the bounding box. The
        // trailing bucket is still open, so it is credited at least one
        // nominal bucket width.
        let seg_count = self.segs.len();
        for k in 0..seg_count {
            let mut seg = self.segs[k];
            while seg.first < seg.last {
                let b = self.buckets[seg.first];
                let next_t = self.buckets[seg.first + 1].t_ms;
                let bucket_dur = next_t.saturating_sub(b.t_ms).max(BUCKET_MS) as f32;
                if b.dx.abs() * 1000.0 / bucket_dur < self.params.min_velocity {
                    seg.first += 1;
                } else {
                    break;
                }
            }
            let mut dist = 0.0f32;
            for b in self
                .buckets
                .iter()
                .skip(seg.first)
                .take(seg.last - seg.first + 1)
            {
                dist += b.dx.abs();
            }
            let start_t = self.buckets[seg.first].t_ms;
            let end_t = if seg.last + 1 < n {
                self.buckets[seg.last + 1].t_ms
            } else {
                now_ms.max(start_t.saturating_add(BUCKET_MS))
            };
            let dur_ms = end_t.saturating_sub(start_t).max(BUCKET_MS) as f32;
            seg.dist = dist;
            seg.fast = dist * 1000.0 / dur_ms >= self.params.min_velocity;
            self.segs[k] = seg;
        }

        // The trailing run of fast segments must alternate in direction:
        // walking backwards, a same-direction repeat (one swing split by a
        // sub-threshold gap) ends the run and is NOT counted as a reversal.
        let mut run_start = seg_count;
        let mut run_segments = 0usize;
        let mut last_dir: Option<i8> = None;
        for k in (0..seg_count).rev() {
            let seg = &self.segs[k];
            if !seg.fast {
                break;
            }
            if let Some(d) = last_dir {
                if seg.dir == d {
                    break;
                }
            }
            last_dir = Some(seg.dir);
            run_start = k;
            run_segments += 1;
        }

        // Bounding box of the actual path across the trailing run.
        let (mut box_w, mut box_h) = (0.0f32, 0.0f32);
        if run_segments > 0 {
            let first_idx = self.segs[run_start].first;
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
            box_w = max_x - min_x;
            box_h = max_y - min_y;
        }

        if run_segments < min_segments {
            return PushOutcome::NotEnoughSwings {
                fast_swings: run_segments,
                needed: min_segments,
                box_w,
                box_h,
            };
        }
        if box_w > self.params.max_box_px || box_h > self.params.max_box_px {
            return PushOutcome::TooWide {
                box_w,
                box_h,
                max_box: self.params.max_box_px,
            };
        }

        if enforce_cooldown {
            self.last_trigger_ms = Some(now_ms);
        }
        self.buckets.clear();
        self.segs.clear();
        PushOutcome::Triggered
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
    fn feed(
        det: &mut ShakeDetector,
        deltas: &[(f32, f32)],
        step_ms: u64,
        start_ms: u64,
    ) -> Option<usize> {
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

    /// Simulate a hand wiggling the mouse sideways: x(t) = A * sin(2*pi*f*t)
    /// in raw mouse counts, sampled every `poll_ms` (1 ms = 1000 Hz, 8 ms =
    /// 125 Hz) and rounded to integer counts like real raw input. Returns
    /// the first trigger time (ms), if any.
    fn realistic_wiggle(
        amplitude: f32,
        freq_hz: f32,
        poll_ms: u64,
        duration_ms: u64,
    ) -> Option<u64> {
        let mut det = default_detector();
        let t0 = 10_000u64;
        let mut prev = 0i64;
        let mut t = 0u64;
        while t <= duration_ms {
            let phase = 2.0 * std::f32::consts::PI * freq_hz * t as f32 / 1000.0;
            let x = (amplitude * phase.sin()).round() as i64;
            let dx = (x - prev) as f32;
            prev = x;
            if det.push(dx, 0.0, t0 + t) {
                return Some(t);
            }
            t += poll_ms;
        }
        None
    }

    // ---- realistic hand wiggles (default thresholds) -------------------

    #[test]
    fn realistic_wiggle_at_800_dpi_triggers() {
        // 800 DPI: 1 count = 1/800 in. These amplitudes are ~4-7 mm p-p.
        for (amp, freq, poll) in [
            (70.0, 3.5, 8),   // quick small wiggle, 125 Hz mouse
            (70.0, 3.5, 1),   // same at 1000 Hz
            (60.0, 3.5, 1),   // gentler, 1000 Hz
            (110.0, 3.0, 8),  // relaxed 3 Hz wiggle, 125 Hz
            (150.0, 3.0, 4),  // wider wiggle, 250 Hz
        ] {
            let at = realistic_wiggle(amp, freq, poll, 1_500);
            assert!(
                at.is_some(),
                "800 DPI wiggle amp={amp} freq={freq} poll={poll}ms must trigger"
            );
            let at = at.unwrap();
            assert!(at <= 1_100, "triggered too late ({at} ms) for amp={amp} freq={freq}");
        }
    }

    #[test]
    fn realistic_wiggle_at_1600_dpi_triggers() {
        // 1600 DPI: amplitudes cover ~5-14 mm peak-to-peak hand movement.
        for (amp, freq, poll) in [
            (150.0, 3.0, 2),  // 500 Hz
            (150.0, 3.5, 8),  // 125 Hz
            (100.0, 4.0, 4),  // small fast wiggle
            (300.0, 3.5, 8),  // typical wiggle, 125 Hz
            (450.0, 3.0, 1),  // wide 3 Hz wiggle (14 mm p-p), 1000 Hz
        ] {
            let at = realistic_wiggle(amp, freq, poll, 1_500);
            assert!(
                at.is_some(),
                "1600 DPI wiggle amp={amp} freq={freq} poll={poll}ms must trigger"
            );
            let at = at.unwrap();
            assert!(at <= 1_100, "triggered too late ({at} ms) for amp={amp} freq={freq}");
        }
    }

    #[test]
    fn slow_gentle_wiggle_below_velocity_does_not_trigger() {
        // Same shape as a real wiggle but slow: 4*A*f = 4*30*2.2 = 264 counts/s.
        assert_eq!(realistic_wiggle(30.0, 2.2, 1, 3_000), None);
        assert_eq!(realistic_wiggle(50.0, 1.5, 8, 3_000), None);
    }

    #[test]
    fn wiggle_too_slow_for_the_window_does_not_trigger() {
        // 1.8 Hz is fast enough per swing (~860 counts/s) but five swings
        // take ~1.4 s, far beyond the 750 ms window.
        assert_eq!(realistic_wiggle(120.0, 1.8, 1, 3_000), None);
    }

    #[test]
    fn wiggle_wider_than_the_box_does_not_trigger() {
        // +/-700 counts = 1400 counts peak-to-peak > 1200 box ("not in place").
        assert_eq!(realistic_wiggle(700.0, 3.0, 1, 1_500), None);
    }

    // ---- original gesture shapes ----------------------------------------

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
        // 1 kHz mouse: ~1.25 px per 1 ms event; shaking +/-50 px every 40 ms.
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
        // Radius 50 counts, dtheta 0.08 rad per 10 ms => omega = 8 rad/s,
        // ~400 counts/s per axis (~1.27 revolutions per second). Each bucket
        // can exceed min_step_px near the middle of a half turn, but a
        // segment never reaches the 600 counts/s mean-velocity gate.
        let r = 50.0f32;
        let dtheta = 0.08f32;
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
        // velocity are fine, but the 1300 px bounding box is not "in place".
        let mut det = default_detector();
        let seq = alternating_x(30, 1300.0);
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
    fn same_direction_segments_split_by_gaps_do_not_count_as_reversals() {
        // +/-14 px swings at 12 ms, with sub-threshold (0.5 px) buckets
        // splitting same-direction swings in two. There are only 2 real
        // reversals, so this must NOT trigger even though 5 fast segments
        // exist in the trailing run.
        let mut det = default_detector();
        let deltas = [14.0f32, 0.5, 14.0, -14.0, 0.5, -14.0, 14.0];
        let seq: Vec<(f32, f32)> = deltas.iter().map(|&dx| (dx, 0.0)).collect();
        assert_eq!(feed(&mut det, &seq, 12, 0), None);

        // Control: the same motion without the gaps really is a shake.
        let mut det = default_detector();
        let clean = alternating_x(5, 14.0);
        assert!(feed(&mut det, &clean, 12, 0).is_some());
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
        // 2 swings, 900 ms pause (> 750 ms window), 3 more swings: the
        // second burst alone has only 4 segments and the first has aged out.
        let mut det = default_detector();
        let mut t = 0u64;
        for i in 0..2 {
            det.push(if i % 2 == 0 { 14.0 } else { -14.0 }, 0.0, t);
            t += 12;
        }
        t += 900;
        for i in 0..3 {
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

    // ---- slow warm-up -> hard burst across misaligned bucket edges ------

    /// Builds a slow linear drift of `drift_counts` over `drift_ms` sampled
    /// every `poll_ms` from `start_ms`, then appends `swings` alternating X
    /// deltas of `fast_amp` starting at `start_ms + drift_ms + gap_ms` every
    /// `fast_step_ms`. Returns the events and the burst's start timestamp.
    fn slow_drift_then_burst(
        drift_counts: i64,
        drift_ms: u64,
        poll_ms: u64,
        start_ms: u64,
        gap_ms: u64,
        fast_amp: f32,
        fast_step_ms: u64,
        swings: usize,
    ) -> (Vec<(f32, u64)>, u64) {
        let mut events = Vec::new();
        let mut prev = 0i64;
        let mut t = 0u64;
        while t <= drift_ms {
            let num = drift_counts * t as i64;
            let x = if num >= 0 {
                (2 * num + drift_ms as i64) / (2 * drift_ms as i64)
            } else {
                (2 * num - drift_ms as i64) / (2 * drift_ms as i64)
            };
            let dx = x - prev;
            prev = x;
            if dx != 0 {
                events.push((dx as f32, start_ms + t));
            }
            t += poll_ms;
        }
        let burst_start = start_ms + drift_ms + gap_ms;
        for i in 0..swings {
            let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
            events.push((sign * fast_amp, burst_start + i as u64 * fast_step_ms));
        }
        (events, burst_start)
    }

    fn feed_timed(det: &mut ShakeDetector, events: &[(f32, u64)]) -> Option<u64> {
        let mut triggered = None;
        for &(dx, t) in events {
            if det.push(dx, 0.0, t) && triggered.is_none() {
                triggered = Some(t);
            }
        }
        triggered
    }

    #[test]
    fn slow_warmup_then_fast_burst_across_misaligned_buckets_800_dpi() {
        // 800 DPI: slow drift (150 counts / 500 ms = 300 counts/s) sampled
        // every 12 ms starting at t=...003 (off the 10 ms grid), then a
        // +/-14 count (~1167 counts/s) burst at 12 ms. The drift tail and the
        // first burst swing share one same-direction segment, so the burst's
        // velocity must be measured over its fast suffix alone.
        let (events, burst_start) =
            slow_drift_then_burst(150, 500, 12, 10_003, 5, 14.0, 12, 5);
        let mut det = default_detector();
        let at = feed_timed(&mut det, &events).expect("follow-up fast burst must trigger");
        assert_eq!(
            at,
            burst_start + 4 * 12,
            "burst should only complete on its 5th swing"
        );
    }

    #[test]
    fn slow_warmup_then_fast_burst_across_misaligned_buckets_1600_dpi() {
        // 1600 DPI: slow drift (250 counts / 480 ms = 521 counts/s) sampled
        // off the 10 ms grid, then a +/-28 count (~2333 counts/s) burst.
        let (events, burst_start) =
            slow_drift_then_burst(250, 480, 12, 10_003, 5, 28.0, 12, 5);
        let mut det = default_detector();
        let at = feed_timed(&mut det, &events).expect("follow-up fast burst must trigger");
        assert_eq!(
            at,
            burst_start + 4 * 12,
            "burst should only complete on its 5th swing"
        );
    }

    #[test]
    fn slow_then_hard_wiggle_shortly_after_settle_rearms() {
        // First shake triggers at t=1048 (5 swings every 12 ms from t=1000).
        // Use a 600 ms cooldown so a stale trigger timestamp would still
        // suppress a follow-up burst completing 553 ms after that trigger.
        let sens = Sensitivity::default();
        let mut det = ShakeDetector::with_cooldown(&sens, 600);
        let first = alternating_x(5, 14.0);
        assert_eq!(feed(&mut det, &first, 12, 1_000), Some(4));

        // Main loop behavior at animation settle (t=1348, 300 ms after the
        // trigger for a zero-hold animation): slow warm-up, then a hard burst.
        let settle_ms = 1_348;
        let (events, burst_start) =
            slow_drift_then_burst(100, 200, 12, settle_ms, 5, 14.0, 12, 5);
        let expected = burst_start + 4 * 12;
        assert_eq!(expected, 1_601);
        assert!(
            expected - 1_048 < 600,
            "follow-up burst must fall inside the original cooldown window"
        );

        // Control: clearing only the buckets (the old post-settle path) leaves
        // the cooldown armed, so the same slow->hard wiggle is swallowed.
        let mut stale = det.clone();
        stale.reset();
        assert_eq!(feed_timed(&mut stale, &events), None);

        // Full re-arm: the follow-up slow-then-hard wiggle triggers cleanly.
        det.reset_all();
        let at = feed_timed(&mut det, &events).expect("follow-up wiggle after settle must trigger");
        assert_eq!(at, expected);
    }

    #[test]
    fn pure_slow_drift_remains_suppressed() {
        // Monotonic slow drift: 300 counts over 1.2 s = 250 counts/s.
        let (mut events, _) = slow_drift_then_burst(300, 1_200, 12, 10_003, 0, 0.0, 12, 0);
        let mut det = default_detector();
        assert_eq!(feed_timed(&mut det, &events), None);

        // Slow left/right drift with real reversals but below min_velocity:
        // 6 counts / 12 ms = 500 counts/s in each direction.
        events.clear();
        let mut t = 20_003u64;
        for _ in 0..60 {
            events.push((-6.0, t));
            t += 12;
        }
        for _ in 0..60 {
            events.push((6.0, t));
            t += 12;
        }
        let mut det = default_detector();
        assert_eq!(feed_timed(&mut det, &events), None);
    }

    // ---- diagnostics outcomes -------------------------------------------

    #[test]
    fn outcomes_explain_each_rejection_and_trigger() {
        let mut det = default_detector();
        assert_eq!(det.push_detailed(0.0, 0.0, 1_000), PushOutcome::Idle);

        // Two fast swings: not enough reversals yet.
        let first = det.push_detailed(14.0, 0.0, 1_000);
        assert_eq!(first.kind(), "not_enough_swings");
        let second = det.push_detailed(-14.0, 0.0, 1_012);
        match second {
            PushOutcome::NotEnoughSwings {
                fast_swings,
                needed,
                ..
            } => {
                assert_eq!(fast_swings, 2);
                assert_eq!(needed, 5);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Complete the shake: swings 3, 4, 5.
        assert_eq!(det.push_detailed(14.0, 0.0, 1_024).kind(), "not_enough_swings");
        assert_eq!(det.push_detailed(-14.0, 0.0, 1_036).kind(), "not_enough_swings");
        assert_eq!(det.push_detailed(14.0, 0.0, 1_048), PushOutcome::Triggered);

        // Immediately after: cooldown.
        match det.push_detailed(14.0, 0.0, 1_060) {
            PushOutcome::Cooldown { remaining_ms } => assert_eq!(remaining_ms, 338),
            other => panic!("unexpected {other:?}"),
        }

        // Wide scrub: enough fast swings, but the box gate rejects it.
        let mut det = default_detector();
        let mut last = PushOutcome::Idle;
        for i in 0..5 {
            let dx = if i % 2 == 0 { 1300.0 } else { -1300.0 };
            last = det.push_detailed(dx, 0.0, i as u64 * 16);
        }
        match last {
            PushOutcome::TooWide {
                box_w,
                box_h,
                max_box,
            } => {
                assert!((box_w - 1300.0).abs() < 0.01, "box_w={box_w}");
                assert_eq!(box_h, 0.0);
                assert_eq!(max_box, 1200.0);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn non_finite_and_out_of_order_timestamps_never_panic_or_corrupt() {
        let mut det = default_detector();
        assert_eq!(det.push_detailed(f32::NAN, 0.0, 100), PushOutcome::Idle);
        assert_eq!(det.push_detailed(0.0, f32::INFINITY, 105), PushOutcome::Idle);
        assert_eq!(
            det.push_detailed(f32::NEG_INFINITY, 1.0, 110),
            PushOutcome::Idle
        );

        // Near u64::MAX (overflow guard) and an out-of-order earlier timestamp.
        let t_high = u64::MAX - 2;
        assert_eq!(
            det.push_detailed(14.0, 0.0, t_high).kind(),
            "not_enough_swings"
        );
        assert_eq!(
            det.push_detailed(-14.0, 0.0, t_high - 5).kind(),
            "not_enough_swings"
        );
        for w in det.buckets.make_contiguous().windows(2) {
            assert!(w[0].t_ms <= w[1].t_ms, "bucket timestamps must stay monotonic");
        }
    }

    #[test]
    fn reinflate_triggers_on_quick_two_reversal_burst_and_ignores_slow_or_single_flick() {
        let mut det = default_detector();
        // Single flick back (1 reversal = 2 swings) must not reinflate.
        assert!(!det.push_reinflate(18.0, 0.0, 100));
        assert!(!det.push_reinflate(-18.0, 0.0, 112));
        // Third fast alternating swing (2 reversals) triggers reinflate.
        assert!(det.push_reinflate(18.0, 0.0, 124));

        // Slow aiming back and forth stays ignored.
        let mut slow = default_detector();
        assert!(!slow.push_reinflate(3.0, 0.0, 200));
        assert!(!slow.push_reinflate(-3.0, 0.0, 212));
        assert!(!slow.push_reinflate(3.0, 0.0, 224));
    }
}
