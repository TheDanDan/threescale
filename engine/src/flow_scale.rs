//! Chooses the optical-flow divisor while running, from the measured cost of each
//! generated frame, so x2 fits its budget on whatever GPU and window it meets.
//!
//! Over budget: shrink the flow one step (divisor + 1) at once, because the pacer stops
//! generating until the cost fits. Well under budget for a while: grow it one step, unless
//! that size was recently too slow for a budget no larger than now. The first frame after
//! a change is a warm-up (new scratch buffers) and is not judged or recorded.

/// The flow may grow again when the work stays under this share of the budget.
const GROW_BELOW: f64 = 0.5;
/// For this many generated frames in a row.
const GROW_AFTER: u32 = 60;
/// A size that was too slow is retried once the budget is this much larger than it was
/// then (the source rate dropped), or after this many generated frames.
const RETRY_BUDGET_FACTOR: f64 = 1.25;
const RETRY_AFTER: u64 = 600;
/// Divisors above this are not tracked (the flow is at most 16 times smaller).
const LARGEST_DIVISOR: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A warm-up frame: do not feed it to the pacer.
    Ignore,
    Keep,
    /// Switch the flow to this divisor; the pacer's work estimate no longer applies.
    Change(u32),
}

#[derive(Debug)]
pub struct FlowScale {
    divisor: u32,
    max: u32,
    adaptive: bool,
    warming_up: bool,
    under: u32,
    generated: u64,
    /// For each divisor, when it was last too slow: (budget then, generated count then).
    too_slow: Vec<Option<(f64, u64)>>,
}

impl FlowScale {
    /// Starts at `divisor`, between 1 and `max`. A fixed scale never changes.
    pub fn new(divisor: u32, max: u32, adaptive: bool) -> Self {
        let max = max.clamp(1, LARGEST_DIVISOR);
        Self {
            divisor: divisor.clamp(1, max),
            max,
            adaptive,
            warming_up: true,
            under: 0,
            generated: 0,
            too_slow: vec![None; max as usize + 1],
        }
    }

    pub fn divisor(&self) -> u32 {
        self.divisor
    }

    /// Starts over at `divisor`, for example after the source size changed.
    pub fn restart(&mut self, divisor: u32) {
        *self = Self::new(divisor, self.max, self.adaptive);
    }

    /// Judges one generated frame's work (generate and render) against `budget`, both in ticks.
    pub fn on_work(&mut self, work: f64, budget: f64) -> Step {
        self.generated += 1;
        if std::mem::take(&mut self.warming_up) {
            return Step::Ignore;
        }
        if !self.adaptive {
            return Step::Keep;
        }
        if work > budget {
            self.under = 0;
            if self.divisor < self.max {
                self.too_slow[self.divisor as usize] = Some((budget, self.generated));
                return self.change(self.divisor + 1);
            }
            return Step::Keep;
        }
        let roomy = work < budget * GROW_BELOW; // false for NaN
        if !roomy {
            self.under = 0;
            return Step::Keep;
        }
        // Counted even while the larger flow is still marked too slow, so that it is tried
        // as soon as the retry window ends.
        self.under = self.under.saturating_add(1);
        let smaller = self.divisor - 1;
        let may_grow = smaller >= 1
            && self.too_slow[smaller as usize].is_none_or(|(then, at)| {
                budget > then * RETRY_BUDGET_FACTOR || self.generated - at >= RETRY_AFTER
            });
        if may_grow && self.under >= GROW_AFTER {
            return self.change(smaller);
        }
        Step::Keep
    }

    /// The pacer skipped a frame because its measured cost at this scale no longer fits
    /// `budget` (the source rate rose). Shrinks the flow a step if it can, so generation
    /// resumes at once instead of waiting for the pacer to measure again.
    pub fn on_skipped_for_cost(&mut self, budget: f64) -> Step {
        if !self.adaptive || self.divisor >= self.max {
            return Step::Keep;
        }
        self.too_slow[self.divisor as usize] = Some((budget, self.generated));
        self.change(self.divisor + 1)
    }

    fn change(&mut self, divisor: u32) -> Step {
        self.divisor = divisor;
        self.under = 0;
        self.warming_up = true;
        Step::Change(divisor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: f64 = 75_000.0; // 7.5 ms

    /// Work per generated frame that scales with the flow area, like the matcher.
    fn cost(divisor: u32, full_flow: f64, rest: f64) -> f64 {
        full_flow / f64::from(divisor * divisor) + rest
    }

    fn run(scale: &mut FlowScale, frames: usize, full_flow: f64, rest: f64) -> Vec<u32> {
        (0..frames)
            .map(|_| {
                scale.on_work(cost(scale.divisor(), full_flow, rest), BUDGET);
                scale.divisor()
            })
            .collect()
    }

    #[test]
    fn the_first_frame_and_the_first_after_a_change_are_warm_ups() {
        let mut scale = FlowScale::new(2, 4, true);
        assert_eq!(scale.on_work(1e9, BUDGET), Step::Ignore);
        assert_eq!(scale.on_work(1e9, BUDGET), Step::Change(3));
        assert_eq!(scale.on_work(1e9, BUDGET), Step::Ignore);
        assert_eq!(scale.on_work(1.0, BUDGET), Step::Keep);
    }

    #[test]
    fn settles_on_the_largest_flow_that_fits() {
        // The RX 6600 test: 1/2 costs 5.9 + 3.0 ms (over 7.5), 1/4 costs 3.3 + 3.8 ms.
        // Full-size flow is about 4 x 5.9 = 23.6 ms; renders about 3.4 ms.
        let mut scale = FlowScale::new(2, 4, true);
        let path = run(&mut scale, 2000, 236_000.0, 34_000.0);
        // 1/3 costs 23.6 / 9 + 3.4 = 6.0 ms: it fits, and it is the largest flow that does.
        assert_eq!(*path.last().unwrap(), 3, "{:?}", &path[..10]);
        // It never comes back to 1/2 while 1/2 stays too slow, apart from rare retries.
        let retries = path.windows(2).filter(|w| w[1] < w[0]).count();
        assert!(
            retries <= 2000 / RETRY_AFTER as usize + 1,
            "{retries} retries"
        );
    }

    #[test]
    fn grows_back_when_there_is_room() {
        let mut scale = FlowScale::new(4, 4, true);
        let path = run(&mut scale, 1000, 40_000.0, 10_000.0);
        // Each step down to 1/2 costs at most 2 ms, well under half the budget, so the flow
        // grows; 1/1 costs 5 ms, which fits, so it stays there.
        assert_eq!(*path.last().unwrap(), 1, "{path:?}");
    }

    #[test]
    fn a_single_spike_is_recovered_from() {
        let mut scale = FlowScale::new(1, 4, true);
        scale.on_work(10_000.0, BUDGET); // warm-up
        for _ in 0..10 {
            assert_eq!(scale.on_work(10_000.0, BUDGET), Step::Keep);
        }
        assert_eq!(scale.on_work(500_000.0, BUDGET), Step::Change(2));
        let path = run(&mut scale, 2 * RETRY_AFTER as usize, 30_000.0, 5_000.0);
        assert_eq!(
            *path.last().unwrap(),
            1,
            "back to full size after the retry window"
        );
    }

    #[test]
    fn a_slower_source_rate_allows_a_retry_sooner() {
        let mut scale = FlowScale::new(1, 4, true);
        scale.on_work(0.0, BUDGET);
        assert_eq!(scale.on_work(100_000.0, BUDGET), Step::Change(2));
        scale.on_work(0.0, BUDGET); // warm-up at 1/2
        // The budget doubles (source fps halved): 1/1 may be tried again after GROW_AFTER.
        let steps: Vec<_> = (0..GROW_AFTER)
            .map(|_| scale.on_work(10_000.0, 2.0 * BUDGET))
            .collect();
        assert_eq!(*steps.last().unwrap(), Step::Change(1));
    }

    #[test]
    fn a_spike_is_undone_as_soon_as_the_retry_window_ends() {
        let mut scale = FlowScale::new(1, 4, true);
        scale.on_work(10_000.0, BUDGET);
        assert_eq!(scale.on_work(500_000.0, BUDGET), Step::Change(2));
        let held = (0..2 * RETRY_AFTER)
            .position(|_| scale.on_work(10_000.0, BUDGET) == Step::Change(1))
            .unwrap();
        assert!(held as u64 <= RETRY_AFTER, "held at 1/2 for {held} frames");
    }

    #[test]
    fn a_cost_the_pacer_rejects_shrinks_the_flow() {
        let mut scale = FlowScale::new(2, 4, true);
        assert_eq!(scale.on_skipped_for_cost(BUDGET), Step::Change(3));
        assert_eq!(scale.on_work(1e9, BUDGET), Step::Ignore);
        let mut fixed = FlowScale::new(2, 4, false);
        assert_eq!(fixed.on_skipped_for_cost(BUDGET), Step::Keep);
        let mut at_max = FlowScale::new(4, 4, true);
        assert_eq!(at_max.on_skipped_for_cost(BUDGET), Step::Keep);
    }

    #[test]
    fn any_largest_divisor_is_accepted() {
        let mut scale = FlowScale::new(u32::MAX, u32::MAX, true);
        assert_eq!(scale.divisor(), LARGEST_DIVISOR);
        scale.on_work(f64::NAN, f64::NAN);
        scale.on_work(f64::INFINITY, 0.0);
        assert_eq!(FlowScale::new(0, 0, true).divisor(), 1);
    }

    #[test]
    fn a_fixed_scale_never_changes_and_the_largest_divisor_stays() {
        let mut fixed = FlowScale::new(2, 4, false);
        assert!((0..100).all(|_| matches!(fixed.on_work(1e9, BUDGET), Step::Ignore | Step::Keep)));
        assert_eq!(fixed.divisor(), 2);
        let mut at_max = FlowScale::new(4, 4, true);
        at_max.on_work(0.0, BUDGET);
        assert_eq!(at_max.on_work(1e9, BUDGET), Step::Keep);
        assert_eq!(at_max.divisor(), 4);
    }

    /// The app's x2 loop with a cost model: pacer and controller together.
    fn simulate(
        intervals: &[i64],
        cost: impl Fn(u32) -> f64,
        scale: &mut FlowScale,
    ) -> (u32, usize) {
        use crate::pacing::Pacer;
        let mut pacer = Pacer::default();
        let (mut time, mut gap, mut longest) = (0i64, 0usize, 0usize);
        for &interval in intervals {
            time += interval;
            pacer.on_capture(time);
            if pacer.work_over_budget() {
                let budget = pacer.work_budget().unwrap();
                if let Step::Change(_) = scale.on_skipped_for_cost(budget) {
                    pacer.forget_work();
                }
            }
            if pacer.should_generate(0) {
                gap = 0;
                let work = cost(scale.divisor());
                let budget = pacer.work_budget().unwrap_or(f64::INFINITY);
                match scale.on_work(work, budget) {
                    Step::Ignore => {}
                    Step::Keep => pacer.on_work(work as i64),
                    Step::Change(_) => pacer.forget_work(),
                }
            } else if pacer.interval().is_some() {
                gap += 1;
                longest = longest.max(gap);
            }
        }
        (scale.divisor(), longest)
    }

    #[test]
    fn a_faster_source_shrinks_the_flow_without_stopping_x2() {
        // 30 fps settles at 1/2 (7.0 ms of 12.5); at 60 fps (6.25 ms) only 1/3 fits.
        let cost = |d: u32| 200_000.0 / f64::from(d * d) + 20_000.0;
        let slow = vec![333_333i64; 600];
        let (settled, _) = simulate(&slow, cost, &mut FlowScale::new(1, 4, true));
        assert_eq!(settled, 2);
        // One continuous run: the pacer still holds the 1/2 cost when the rate doubles.
        let mut both = slow.clone();
        both.extend(vec![166_667i64; 1200]);
        let (settled, longest) = simulate(&both, cost, &mut FlowScale::new(1, 4, true));
        assert_eq!(settled, 3);
        // Only the pacer's rate relearning (a few anomalous gaps) may pause it.
        assert!(longest <= 10, "x2 stopped for {longest} source frames");
    }
}
