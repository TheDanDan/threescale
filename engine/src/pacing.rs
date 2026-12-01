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
/// A gap this many times the average is a hitch (a pause, a load screen), not motion.
const HITCH_FACTOR: f64 = 2.5;

#[derive(Debug, Default)]
pub struct Pacer {
    /// Smoothed source frame interval.
    interval: Option<f64>,
    last_capture: Option<i64>,
    /// The latest gap was a hitch: do not interpolate across it.
    hitch: bool,
}

impl Pacer {
    /// Records the capture time of a new source frame.
    pub fn on_capture(&mut self, time: i64) {
        if let Some(last) = self.last_capture {
            let gap = (time - last) as f64;
            self.hitch = match self.interval {
                Some(average) if gap > average * HITCH_FACTOR => true,
                Some(average) if gap > 0.0 => {
                    self.interval = Some(average + SMOOTHING * (gap - average));
                    false
                }
                None if gap > 0.0 => {
                    self.interval = Some(gap);
                    false
                }
                _ => true,
            };
        }
        self.last_capture = Some(time);
    }

    /// Forgets the history, for example after the frame size changed.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The smoothed source interval, once known.
    pub fn interval(&self) -> Option<i64> {
        self.interval.map(|i| i.round() as i64)
    }

    /// Whether to generate a frame before the one just captured. Not before the rate is
    /// known, not across a hitch, and not when half an interval is shorter than
    /// `min_gap` (one display refresh): the display could not show the extra frame.
    pub fn should_generate(&self, min_gap: i64) -> bool {
        !self.hitch && self.interval.is_some_and(|i| i / 2.0 >= min_gap as f64)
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

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = TICKS_PER_SECOND / 1000;

    fn fed(times: impl IntoIterator<Item = i64>) -> Pacer {
        let mut pacer = Pacer::default();
        for t in times {
            pacer.on_capture(t);
        }
        pacer
    }

    #[test]
    fn learns_the_source_rate_and_splits_it_in_half() {
        // 30 fps source on a 60 Hz display.
        let pacer = fed((0..20).map(|i| i * 333_333));
        assert_eq!(pacer.interval(), Some(333_333));
        assert!(pacer.should_generate(166_667 - 1));
        assert_eq!(pacer.real_frame_at(1_000_000), 1_000_000 + 166_666);
    }

    #[test]
    fn does_not_generate_before_it_knows_the_rate() {
        assert!(!fed([0]).should_generate(MS));
        assert!(fed([0, 33 * MS]).should_generate(MS));
    }

    #[test]
    fn a_source_too_fast_for_the_display_is_not_doubled() {
        // 60 fps source on a 60 Hz display: half an interval is shorter than a refresh.
        let pacer = fed((0..20).map(|i| i * 166_667));
        assert!(!pacer.should_generate(166_667));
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
    fn repeated_or_backwards_timestamps_never_generate() {
        let mut pacer = fed((0..5).map(|i| i * 33 * MS));
        pacer.on_capture(4 * 33 * MS);
        assert!(!pacer.should_generate(MS));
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
