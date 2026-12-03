//! Frame pacing for generated frames, in 100 ns ticks (the capture clock).
//!
//! For x2: when frame N arrives, the frame halfway between N-1 and N is generated and
//! shown at once, then N is shown half a source interval later. Output frames are then
//! evenly spaced at twice the source rate, at the cost of about half a source frame of
//! extra latency (frame N has to wait for its turn).

/// Ticks per second of the capture clock.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// Weight of each new interval in the running average.
const SMOOTHING: f64 = 0.1;
/// A gap this many times longer or shorter than the average is an anomaly (a pause, a
/// load screen, a burst), not the steady rate.
const ANOMALY_FACTOR: f64 = 2.5;
/// Gaps that set the first estimate, by their median, before anything is generated.
const WARMUP_GAPS: usize = 5;
/// Consecutive anomalies that agree with each other mean the rate really changed.
const RELEARN_GAPS: usize = 3;
/// Agreement between those anomalies, as a fraction of their median.
const RELEARN_AGREEMENT: f64 = 0.25;
/// Half an interval may be this much shorter than a refresh and still count as fitting:
/// a 30 fps game on a 60 Hz display sits exactly on the boundary, with jitter either side.
const REFRESH_TOLERANCE: f64 = 0.9;
/// Generating and rendering must fit in this share of half an interval, or the loop falls
/// behind, drops source frames and stretches the interval it is pacing to.
pub const WORK_BUDGET: f64 = 0.75;
/// After this many frames skipped for cost, forget the cost and measure again: the game or
/// the GPU load may have changed.
const REMEASURE_AFTER: u32 = 120;

#[derive(Debug, Default)]
pub struct Pacer {
    /// Smoothed source frame interval, once warmed up.
    interval: Option<f64>,
    last_capture: Option<i64>,
    /// Gaps seen before the first estimate, or anomalies since the last normal gap.
    pending: Vec<f64>,
    /// The latest gap was not a normal one: do not interpolate across it.
    anomaly: bool,
    /// Smoothed time to generate and render one frame.
    work: Option<f64>,
    /// Frames skipped because the work did not fit, since the last measurement.
    over_budget: u32,
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}

impl Pacer {
    /// Records the capture time of a new source frame.
    pub fn on_capture(&mut self, time: i64) {
        let previous = self.last_capture.replace(time);
        let Some(previous) = previous else {
            return;
        };
        let gap = (time - previous) as f64;
        if gap <= 0.0 {
            self.anomaly = true;
            return;
        }
        let Some(average) = self.interval else {
            self.anomaly = true;
            self.pending.push(gap);
            if self.pending.len() == WARMUP_GAPS {
                let centre = median(&self.pending);
                self.interval = Some(centre);
                self.pending.clear();
                self.anomaly = gap > centre * ANOMALY_FACTOR || gap < centre / ANOMALY_FACTOR;
            }
            return;
        };
        if gap > average * ANOMALY_FACTOR || gap < average / ANOMALY_FACTOR {
            self.anomaly = true;
            self.pending.push(gap);
            let recent = &self.pending[self.pending.len().saturating_sub(RELEARN_GAPS)..];
            if recent.len() == RELEARN_GAPS {
                let centre = median(recent);
                if recent
                    .iter()
                    .all(|g| (g - centre).abs() <= centre * RELEARN_AGREEMENT)
                {
                    // A lasting rate change, not a hitch: adopt it.
                    self.interval = Some(centre);
                    self.pending.clear();
                }
            }
            return;
        }
        self.anomaly = false;
        self.pending.clear();
        let interval = average + SMOOTHING * (gap - average);
        self.interval = Some(interval);
        if !self.work_fits(interval) {
            self.over_budget += 1;
            if self.over_budget >= REMEASURE_AFTER {
                self.work = None;
                self.over_budget = 0;
            }
        }
    }

    fn work_fits(&self, interval: f64) -> bool {
        self.work
            .is_none_or(|work| work <= interval / 2.0 * WORK_BUDGET)
    }

    /// Forgets the rate, for example after the frame size changed. The measured work
    /// cost is kept.
    pub fn reset(&mut self) {
        let work = self.work;
        *self = Self::default();
        self.work = work;
    }

    /// Records how long generating and rendering one frame took.
    pub fn on_work(&mut self, ticks: i64) {
        let ticks = ticks.max(0) as f64;
        self.work = Some(match self.work {
            Some(average) => average + SMOOTHING * (ticks - average),
            None => ticks,
        });
    }

    /// Whether a known rate and a measured cost exist and the cost does not fit, so
    /// [`Pacer::should_generate`] is refusing for cost alone.
    pub fn work_over_budget(&self) -> bool {
        self.interval
            .is_some_and(|interval| !self.work_fits(interval))
    }

    /// Forgets the measured work cost, for example after the work itself changed.
    pub fn forget_work(&mut self) {
        self.work = None;
        self.over_budget = 0;
    }

    /// How long generating and rendering one frame may take, in ticks, once the rate is known.
    pub fn work_budget(&self) -> Option<f64> {
        self.interval.map(|interval| interval / 2.0 * WORK_BUDGET)
    }

    /// The smoothed source interval, once known.
    pub fn interval(&self) -> Option<i64> {
        self.interval.map(|i| i.round() as i64)
    }

    /// Whether to generate a frame before the one just captured. Not before the rate is
    /// known, not across an anomaly, not when half an interval is shorter than `refresh`
    /// (the display could not show the extra frame), and not when the measured work does
    /// not fit in half an interval.
    pub fn should_generate(&self, refresh: i64) -> bool {
        let Some(interval) = self.interval else {
            return false;
        };
        let half = interval / 2.0;
        !self.anomaly && half >= refresh as f64 * REFRESH_TOLERANCE && self.work_fits(interval)
    }

    /// When to present the real frame, given that the generated one went out at `generated_at`.
    pub fn real_frame_at(&self, generated_at: i64) -> i64 {
        generated_at + self.interval().unwrap_or(0) / 2
    }
}

/// Frame-time percentiles of a run of present times, in milliseconds.
#[derive(Debug, PartialEq)]
pub struct FrameTimes {
    pub fps: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
}

pub fn frame_times(presents: &[i64]) -> Option<FrameTimes> {
    if presents.len() < 2 {
        return None;
    }
    let mut gaps: Vec<f64> = presents
        .windows(2)
        .map(|w| (w[1] - w[0]) as f64 * 1000.0 / TICKS_PER_SECOND as f64)
        .collect();
    let span_s = (presents[presents.len() - 1] - presents[0]) as f64 / TICKS_PER_SECOND as f64;
    gaps.sort_by(f64::total_cmp);
    let at = |q: f64| gaps[((gaps.len() - 1) as f64 * q).round() as usize];
    Some(FrameTimes {
        fps: if span_s > 0.0 {
            gaps.len() as f64 / span_s
        } else {
            0.0
        },
        p50_ms: at(0.5),
        p95_ms: at(0.95),
        p99_ms: at(0.99),
    })
}

/// Frame times as the display showed them, from (present count, vblank time) samples
/// such as DXGI frame statistics. Several presents between two samples share the gap
/// evenly. A sample whose count or time does not move forward from the last good sample
/// is dropped, and the next gap is measured from that last good sample.
pub fn displayed_frame_times(samples: &[(u32, i64)]) -> Option<FrameTimes> {
    let mut gaps = Vec::new();
    let mut shown = 0u64;
    let mut span = 0i64;
    let &(mut c0, mut t0) = samples.first()?;
    for &(c1, t1) in &samples[1..] {
        let presents = c1.wrapping_sub(c0);
        if presents == 0 || presents > u32::MAX / 2 || t1 <= t0 {
            // Not forward from the last good sample (a repeat, or a count or time that went
            // backwards): drop it and keep measuring from the last good one.
            continue;
        }
        if presents <= 1000 {
            let gap_ms = (t1 - t0) as f64 * 1000.0 / TICKS_PER_SECOND as f64 / f64::from(presents);
            gaps.extend(std::iter::repeat_n(gap_ms, presents as usize));
            shown += u64::from(presents);
            span += t1 - t0;
        }
        // A jump of more than 1000 presents is a reset, not frames; start again from here.
        (c0, t0) = (c1, t1);
    }
    if gaps.is_empty() {
        return None;
    }
    gaps.sort_by(f64::total_cmp);
    let at = |q: f64| gaps[((gaps.len() - 1) as f64 * q).round() as usize];
    Some(FrameTimes {
        fps: shown as f64 * TICKS_PER_SECOND as f64 / span as f64,
        p50_ms: at(0.5),
        p95_ms: at(0.95),
        p99_ms: at(0.99),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = TICKS_PER_SECOND / 1000;
    /// 60 Hz as DWM reports it, rounded either way.
    const HZ60: [i64; 2] = [166_666, 166_667];

    fn fed(times: impl IntoIterator<Item = i64>) -> Pacer {
        let mut pacer = Pacer::default();
        for t in times {
            pacer.on_capture(t);
        }
        pacer
    }

    /// Feeds `count` frames `interval` apart starting after `start`, with deterministic
    /// jitter of up to `jitter` ticks, and counts how many would get a generated frame.
    fn generated(
        pacer: &mut Pacer,
        start: i64,
        interval: i64,
        count: i64,
        jitter: i64,
        refresh: i64,
    ) -> i64 {
        let mut generated = 0;
        for i in 1..=count {
            let wobble = if jitter == 0 {
                0
            } else {
                (i * 7919 % (2 * jitter + 1)) - jitter
            };
            pacer.on_capture(start + i * interval + wobble);
            generated += i64::from(pacer.should_generate(refresh));
        }
        generated
    }

    #[test]
    fn learns_the_source_rate_and_splits_it_in_half() {
        let pacer = fed((0..20).map(|i| i * 333_333));
        assert_eq!(pacer.interval(), Some(333_333));
        assert_eq!(pacer.real_frame_at(1_000_000), 1_000_000 + 166_666);
    }

    #[test]
    fn thirty_fps_on_sixty_hz_always_generates_with_or_without_jitter() {
        for refresh in HZ60 {
            for jitter in [0, 2 * MS / 10, 5 * MS / 10] {
                let mut pacer = Pacer::default();
                let n = generated(&mut pacer, 0, 333_333, 600, jitter, refresh);
                // Only the warm-up frames go without.
                assert!(
                    n >= 600 - WARMUP_GAPS as i64 - 1,
                    "refresh {refresh} jitter {jitter}: {n} of 600"
                );
            }
        }
    }

    #[test]
    fn does_not_generate_during_warm_up() {
        let mut pacer = Pacer::default();
        for i in 0..=WARMUP_GAPS as i64 {
            assert!(
                !pacer.should_generate(MS),
                "generated during warm-up at frame {i}"
            );
            pacer.on_capture(i * 33 * MS);
        }
        assert!(pacer.should_generate(MS));
    }

    #[test]
    fn a_misleading_first_gap_does_not_set_the_rate() {
        // An idle second before the game starts drawing, or a 1 ms burst: the median of the
        // warm-up gaps ignores either.
        for first in [1000 * MS, MS] {
            let mut times = vec![0, first];
            times.extend((1..=10).map(|i| first + i * 33 * MS));
            let pacer = fed(times);
            let interval = pacer.interval().unwrap();
            assert!(
                (interval - 33 * MS).abs() < MS,
                "first gap {first}: interval {interval}"
            );
        }
    }

    #[test]
    fn a_source_too_fast_for_the_display_is_not_doubled() {
        let mut pacer = Pacer::default();
        assert_eq!(generated(&mut pacer, 0, 166_667, 100, 0, 166_667), 0);
    }

    #[test]
    fn a_hitch_is_not_interpolated_and_does_not_skew_the_rate() {
        let mut pacer = fed((0..20).map(|i| i * 33 * MS));
        let before = pacer.interval();
        pacer.on_capture(19 * 33 * MS + 500 * MS);
        assert!(
            !pacer.should_generate(MS),
            "interpolating across a half-second pause"
        );
        assert_eq!(pacer.interval(), before);
        pacer.on_capture(19 * 33 * MS + 533 * MS);
        assert!(pacer.should_generate(MS), "normal frames resume generation");
    }

    #[test]
    fn a_lasting_rate_change_is_relearned() {
        // 100 fps then 30 fps on 144 Hz, and 30 fps then 10 fps on 60 Hz: after a few
        // frames at the new rate, generation resumes.
        for (before, after, refresh) in [(100_000, 333_333, 69_444), (333_333, 1_000_000, 166_667)]
        {
            let mut pacer = fed((0..30).map(|i| i * before));
            let n = generated(&mut pacer, 29 * before, after, 300, 0, refresh);
            assert!(
                n >= 300 - RELEARN_GAPS as i64 - 1,
                "{before} -> {after}: {n} of 300"
            );
            assert_eq!(pacer.interval(), Some(after));
        }
        // Speeding up a lot is relearned the same way.
        let mut pacer = fed((0..30).map(|i| i * 1_000_000));
        let n = generated(&mut pacer, 29 * 1_000_000, 333_333, 100, 0, 166_667);
        assert!(n >= 100 - RELEARN_GAPS as i64 - 1, "{n} of 100");
    }

    #[test]
    fn repeated_or_backwards_timestamps_never_generate() {
        let mut pacer = fed((0..10).map(|i| i * 33 * MS));
        pacer.on_capture(9 * 33 * MS);
        assert!(!pacer.should_generate(MS));
    }

    #[test]
    fn work_that_does_not_fit_half_an_interval_turns_generation_off() {
        let mut pacer = fed((0..10).map(|i| i * 16 * MS));
        pacer.on_work(3 * MS);
        assert!(pacer.should_generate(4 * MS));
        for _ in 0..50 {
            pacer.on_work(12 * MS);
        }
        assert!(
            !pacer.should_generate(4 * MS),
            "8 ms of half-interval cannot hold 12 ms of work"
        );
        // The cost is measured again after a while, in case the load changed; the loop
        // measures each generated frame, and here it is still too slow.
        let mut generated = 0;
        for i in 1..=2 * i64::from(REMEASURE_AFTER) + 2 {
            pacer.on_capture(9 * 16 * MS + i * 16 * MS);
            if pacer.should_generate(4 * MS) {
                generated += 1;
                pacer.on_work(12 * MS);
            }
        }
        assert_eq!(generated, 2, "one re-measuring frame per {REMEASURE_AFTER}");
        pacer.on_work(12 * MS);
        pacer.reset();
        assert!(pacer.work.is_some(), "the cost survives a size change");
    }

    #[test]
    fn displayed_frame_times_follow_the_vblanks() {
        // 30 fps on 100 Hz shows frames for 3, 3, 4 refreshes: 30, 30, 40 ms.
        let mut samples = Vec::new();
        let mut t = 0;
        for i in 0..300u32 {
            samples.push((i, t));
            t += [300_000, 300_000, 400_000][i as usize % 3];
        }
        let stats = displayed_frame_times(&samples).unwrap();
        assert!((stats.fps - 30.0).abs() < 0.1, "{stats:?}");
        assert!(
            (stats.p50_ms - 30.0).abs() < 0.01 && (stats.p99_ms - 40.0).abs() < 0.01,
            "{stats:?}"
        );
        // A sample that skips two presents spreads its gap over both; repeats are ignored.
        let stats = displayed_frame_times(&[(1, 0), (1, 0), (3, 333_334), (4, 500_000)]).unwrap();
        assert!((stats.p50_ms - 16.6667).abs() < 0.01, "{stats:?}");
        assert!((stats.fps - 60.0).abs() < 0.01, "{stats:?}");
        assert_eq!(displayed_frame_times(&[(5, 10)]), None);
    }

    #[test]
    fn a_sample_that_goes_back_in_time_is_dropped() {
        // 100 Hz, one present per vblank; present 3 reports a time before present 2's.
        let samples = [
            (1, 0),
            (2, 100_000),
            (3, 50_000),
            (4, 300_000),
            (5, 400_000),
        ];
        let stats = displayed_frame_times(&samples).unwrap();
        assert!((stats.fps - 100.0).abs() < 0.01, "{stats:?}");
        assert!((stats.p99_ms - 10.0).abs() < 0.01, "{stats:?}");
        // A count that goes backwards is dropped the same way.
        let samples = [(1, 0), (2, 100_000), (1, 150_000), (3, 200_000)];
        let stats = displayed_frame_times(&samples).unwrap();
        assert!((stats.fps - 100.0).abs() < 0.01, "{stats:?}");
        // Counts wrap around u32.
        let samples = [
            (u32::MAX - 1, 0),
            (u32::MAX, 100_000),
            (0, 200_000),
            (1, 300_000),
        ];
        let stats = displayed_frame_times(&samples).unwrap();
        assert!((stats.fps - 100.0).abs() < 0.01, "{stats:?}");
    }

    #[test]
    fn frame_time_percentiles() {
        let presents: Vec<i64> = (0..=100).map(|i| i * 166_667).collect();
        let stats = frame_times(&presents).unwrap();
        assert!((stats.fps - 60.0).abs() < 0.01, "{stats:?}");
        assert!((stats.p50_ms - 16.6667).abs() < 0.001);
        assert!((stats.p99_ms - 16.6667).abs() < 0.001);
        assert_eq!(frame_times(&[5]), None);
    }
}
