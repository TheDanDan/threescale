//! Media mode: one output frame on every display refresh, each taken at the right moment of
//! a fixed-rate source such as a film, in 100 ns ticks (the capture clock).
//!
//! A player shows 24 fps on a 60 Hz display in a 3:2 pattern, so captured frames arrive
//! 50, 33, 50, 33 ms apart. [`ContentClock`] puts each frame back on the film's own straight
//! timeline. [`Timeline`] holds recent frames and, for each display refresh, picks the two
//! frames around `refresh time - delay` and how far between them to interpolate.
//! [`DisplayClock`] predicts when the frame being queued will reach the screen.

use std::collections::VecDeque;

use crate::pacing::TICKS_PER_SECOND;

/// GPU frame slots the timeline can hold. A 30 fps source on 60 Hz at the largest delay
/// needs 7.
pub const SLOTS: usize = 8;

/// Gaps that set the first period estimate.
const WARMUP_GAPS: usize = 8;
/// Warm-up gaps longer than this many times their median (a pause) are dropped from the
/// mean. Not less: 50 fps on 60 Hz has gaps of 1 and 2 refreshes, and both count.
const WARMUP_OUTLIER: f64 = 2.5;
/// The line is fitted through at most this many recent frames.
const FIT_WINDOW: usize = 120;
/// Fewer points than this: keep the warm-up period and fit only the phase.
const FIT_MIN_POINTS: usize = WARMUP_GAPS + 1;
/// A least-squares period further than this from the current one is not trusted.
const FIT_MAX_CHANGE: f64 = 0.2;
/// A gap longer than this many periods, or than [`PAUSE_TICKS`], is a pause or a seek.
const PAUSE_PERIODS: f64 = 4.0;
const PAUSE_TICKS: f64 = TICKS_PER_SECOND as f64 / 4.0;
/// A frame further than this share of a period from the line is off it.
const OFF_LINE: f64 = 0.5;
/// This many off-line frames in a row mean the rate changed: warm up again.
const OFF_LINE_RESTART: u32 = 3;
/// Successive content times are at least this share of a period apart.
const MIN_STEP: f64 = 0.5;

/// Least-squares slope through `points` and the largest distance of a point from the line,
/// or `None` with fewer than two distinct x values.
fn line_fit(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    if sxx <= 0.0 {
        return None;
    }
    let slope = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum::<f64>() / sxx;
    let worst = points
        .iter()
        .map(|p| (p.1 - my - slope * (p.0 - mx)).abs())
        .fold(0.0, f64::max);
    Some((slope, worst))
}

/// What to do with a captured frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Admit {
    /// Its timestamp is not after the previous one: drop it.
    Ignore,
    /// The rate is not known yet: show the frame as it is, never blend it.
    Warming,
    /// The frame lies on the content line.
    Timed(ContentFrame),
}

/// A frame's place on the content line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContentFrame {
    /// Frames of different generations are never blended together.
    pub generation: u64,
    pub index: i64,
    /// When the frame belongs on the source's own timeline, in ticks.
    pub time: f64,
}

#[derive(Debug, Clone, Copy)]
struct Line {
    /// Time of index 0.
    origin: f64,
    period: f64,
}

impl Line {
    fn at(&self, index: i64) -> f64 {
        self.origin + self.period * index as f64
    }
}

/// Puts captured frames of a fixed-rate source on a straight timeline.
#[derive(Debug, Default)]
pub struct ContentClock {
    /// Known period, kept across a pause.
    period: Option<f64>,
    line: Option<Line>,
    /// (index, capture time) of the frames the line is fitted through.
    points: VecDeque<(i64, i64)>,
    /// Capture times while warming up.
    warmup: Vec<i64>,
    last_capture: Option<i64>,
    /// Index and content time of the last frame on the line.
    last: Option<(i64, f64)>,
    off_line: u32,
    generation: u64,
    restarts: u32,
    /// The display refresh period the capture times are snapped to, if known.
    refresh: Option<f64>,
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}

impl ContentClock {
    /// The source period in ticks, once known.
    pub fn period(&self) -> Option<f64> {
        self.period
    }

    /// How many times the line was started again after the first time.
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// Tells the clock the display refresh period: capture times are snapped to its
    /// vblanks, so a frame can sit up to one refresh after its place on the line.
    pub fn set_refresh(&mut self, refresh: f64) {
        self.refresh = Some(refresh);
    }

    /// Forgets everything, including the period, for example after a frame-size change.
    pub fn restart(&mut self) {
        let (generation, restarts, refresh) = (self.generation, self.restarts, self.refresh);
        *self = Self::default();
        self.generation = generation;
        self.restarts = restarts;
        self.refresh = refresh;
    }

    /// Places a frame captured at `time`.
    pub fn on_frame(&mut self, time: i64) -> Admit {
        let previous = self.last_capture;
        if previous.is_some_and(|p| time <= p) {
            return Admit::Ignore;
        }
        self.last_capture = Some(time);
        if let (Some(previous), Some(period), Some(_)) = (previous, self.period, self.line) {
            let gap = (time - previous) as f64;
            if gap > (period * PAUSE_PERIODS).max(PAUSE_TICKS) {
                // A pause or a seek: same rate, new line from this frame.
                self.line = None;
            }
        }
        let Some(line) = self.line else {
            return match self.period {
                Some(_) => Admit::Timed(self.start_line(&[time])),
                None => self.warm_up(time),
            };
        };
        let period = line.period;
        let last_index = self.last.map_or(-1, |(index, _)| index);
        let mut index = (((time as f64 - line.origin) / period).round() as i64).max(last_index + 1);
        if let Some(refresh) = self.refresh
            && index > last_index + 1
            && (time as f64 - line.at(last_index + 1)).abs() <= refresh / 2.0 + period * 0.1
        {
            // Within the vblank snapping of the next frame's place: take it as the next
            // frame, not a drop. A source under twice the refresh rate (50 fps on 60 Hz)
            // snaps by most of a period, which rounding alone misreads.
            index = last_index + 1;
        }
        let residual = time as f64 - line.at(index);
        if residual.abs() > period * OFF_LINE {
            self.off_line += 1;
            if self.off_line >= OFF_LINE_RESTART {
                // The rate changed, or the index slipped: learn the rate again.
                self.period = None;
                self.line = None;
                self.points.clear();
                self.last = None;
                self.off_line = 0;
                self.warmup.clear();
                return self.warm_up(time);
            }
        } else {
            self.off_line = 0;
            self.points.push_back((index, time));
            if self.points.len() > FIT_WINDOW {
                self.points.pop_front();
            }
            self.refit();
        }
        Admit::Timed(self.place(index))
    }

    fn warm_up(&mut self, time: i64) -> Admit {
        self.warmup.push(time);
        if self.warmup.len() <= WARMUP_GAPS {
            return Admit::Warming;
        }
        let gaps: Vec<f64> = self
            .warmup
            .windows(2)
            .map(|w| (w[1] - w[0]) as f64)
            .collect();
        let centre = median(&gaps);
        let kept: Vec<f64> = gaps
            .iter()
            .copied()
            .filter(|&g| g <= centre * WARMUP_OUTLIER)
            .collect();
        self.period = Some(kept.iter().sum::<f64>() / kept.len() as f64);
        let times = std::mem::take(&mut self.warmup);
        Admit::Timed(self.start_line(&times))
    }

    /// Starts a new generation's line through `times` (oldest first) with the known period,
    /// and places the last of them.
    fn start_line(&mut self, times: &[i64]) -> ContentFrame {
        let period = self.period.expect("a line needs a period");
        if self.generation > 0 {
            self.restarts += 1;
        }
        self.generation += 1;
        self.points.clear();
        self.off_line = 0;
        self.last = None;
        // Number the frames consecutively unless that does not fit a straight line: gaps
        // alone mislead, since 48 fps on 60 Hz has gaps of 1.6 periods with no frame
        // missing. Vblank snapping moves each frame by less than a period, so with nothing
        // dropped every frame lies within half a period of the line. Otherwise a frame was
        // dropped in warm-up: number by rounded gaps instead.
        let fits = |indices: &[i64]| {
            let points: Vec<(f64, f64)> = indices
                .iter()
                .zip(times)
                .map(|(&i, &t)| (i as f64, (t - times[0]) as f64))
                .collect();
            line_fit(&points).is_some_and(|(slope, worst)| worst <= slope * OFF_LINE && slope > 0.0)
        };
        let consecutive: Vec<i64> = (0..times.len() as i64).collect();
        let indices = if fits(&consecutive) {
            consecutive
        } else {
            let mut by_gap = vec![0i64];
            for pair in times.windows(2) {
                let step = (((pair[1] - pair[0]) as f64 / period).round() as i64).max(1);
                by_gap.push(by_gap.last().unwrap() + step);
            }
            by_gap
        };
        let index = *indices.last().unwrap();
        for (&index, &time) in indices.iter().zip(times) {
            self.points.push_back((index, time));
        }
        self.line = Some(Line {
            origin: times[0] as f64,
            period,
        });
        self.refit();
        self.place(index)
    }

    /// Fits the line through the points: the phase alone with few points, else least squares.
    fn refit(&mut self) {
        let Some(line) = self.line.as_mut() else {
            return;
        };
        let (i0, t0) = self.points[0];
        let xy: Vec<(f64, f64)> = self
            .points
            .iter()
            .map(|&(i, t)| ((i - i0) as f64, (t - t0) as f64))
            .collect();
        let n = xy.len() as f64;
        let mut period = line.period;
        if xy.len() >= FIT_MIN_POINTS {
            let mx = xy.iter().map(|p| p.0).sum::<f64>() / n;
            let my = xy.iter().map(|p| p.1).sum::<f64>() / n;
            let sxx: f64 = xy.iter().map(|p| (p.0 - mx).powi(2)).sum();
            let sxy: f64 = xy.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
            if sxx > 0.0 {
                let fitted = sxy / sxx;
                if (fitted / period - 1.0).abs() <= FIT_MAX_CHANGE {
                    period = fitted;
                }
            }
        }
        // The phase that centres the points on the line.
        let offset = xy.iter().map(|&(x, y)| y - period * x).sum::<f64>() / n;
        line.period = period;
        line.origin = t0 as f64 + offset - period * i0 as f64;
        self.period = Some(period);
    }

    fn place(&mut self, index: i64) -> ContentFrame {
        let line = self.line.expect("placed on a line");
        let mut time = line.at(index);
        if let Some((_, last)) = self.last {
            time = time.max(last + line.period * MIN_STEP);
        }
        self.last = Some((index, time));
        ContentFrame {
            generation: self.generation,
            index,
            time,
        }
    }
}

/// Identifies a pair of frames, so a flow estimated for it is not reused for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pair {
    pub generation: u64,
    pub previous: i64,
    pub next: i64,
}

impl Pair {
    /// A single number for [`crate::framegen`]'s flow key.
    pub fn key(&self) -> u64 {
        let mut hash = self.generation.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= (self.previous as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
        hash = hash.rotate_left(31) ^ (self.next as u64).wrapping_mul(0x1656_67B1_9E37_79F9);
        hash
    }
}

/// What to show on one display refresh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pick {
    /// No frame yet.
    Nothing,
    /// Show the frame in this slot as it is.
    Hold(usize),
    /// Show the frame `t` of the way from the frame in `previous` to the one in `next`.
    Blend {
        previous: usize,
        next: usize,
        t: f32,
        pair: Pair,
    },
}

impl Pick {
    /// The held frame nearest to the blend, for when blending is too expensive.
    pub fn nearest(self) -> Pick {
        match self {
            Pick::Blend {
                previous, next, t, ..
            } => Pick::Hold(if t < 0.5 { previous } else { next }),
            other => other,
        }
    }
}

/// The delay starts at one period plus this many refreshes...
const START_EXTRA_REFRESHES: f64 = 3.0;
/// ...or plus this many ticks, whichever is longer: capture lag is roughly fixed in time,
/// so a fast display needs more refreshes of margin.
const START_EXTRA_TICKS: f64 = 300_000.0;
/// It grows to at most this many refreshes past the start.
const GROWTH_REFRESHES: f64 = 5.0;
/// With no late frame for this long, the delay shrinks back towards the start...
const QUIET_TICKS: f64 = 30.0 * TICKS_PER_SECOND as f64;
/// ...by this share of a refresh per refresh, too little to see.
const SHRINK_PER_REFRESH: f64 = 0.005;
/// Each late frame after a shrink doubles the quiet time needed, up to this.
const MAX_QUIET_TICKS: f64 = 480.0 * TICKS_PER_SECOND as f64;
/// A source this close to the refresh rate, or faster, gains nothing from blending.
const FAST_SOURCE: f64 = 1.05;
/// Blend weights this close to 0 or 1 show the frame itself.
const T_EPSILON: f32 = 1e-3;

#[derive(Debug, Clone, Copy)]
struct Held {
    slot: usize,
    frame: Option<ContentFrame>,
}

/// Recent frames in GPU slots, and which to show at a given display time.
#[derive(Debug)]
pub struct Timeline {
    refresh: f64,
    /// Arrival order, which is content order within a generation.
    held: VecDeque<Held>,
    /// Delay beyond one period, in ticks.
    extra: f64,
    /// The last content time shown, and its generation.
    shown: Option<(u64, f64)>,
    /// The delay beyond one period that content time was chosen with.
    shown_extra: f64,
    late: u32,
    /// The last display time asked about.
    display: Option<f64>,
    /// When the last frame came late (or the run started), in display time.
    quiet_from: Option<f64>,
    /// How long the delay must go without a late frame before it shrinks.
    quiet_needed: f64,
    /// The delay shrank since the last late frame.
    shrank: bool,
}

impl Timeline {
    /// `refresh` is the display refresh period in ticks.
    pub fn new(refresh: f64) -> Self {
        Self {
            refresh,
            held: VecDeque::new(),
            extra: start_extra(refresh),
            shown: None,
            shown_extra: 0.0,
            late: 0,
            display: None,
            quiet_from: None,
            quiet_needed: QUIET_TICKS,
            shrank: false,
        }
    }

    fn largest_extra(&self) -> f64 {
        start_extra(self.refresh) + self.refresh * GROWTH_REFRESHES
    }

    /// Updates the refresh period as the display clock measures it.
    pub fn set_refresh(&mut self, refresh: f64) {
        self.refresh = refresh;
    }

    /// Frames that arrived after a content time already shown.
    pub fn late(&self) -> u32 {
        self.late
    }

    /// How far the shown picture runs behind the source, in ticks, for a source `period`.
    pub fn delay(&self, period: f64) -> f64 {
        period + self.extra
    }

    /// Drops every frame and starts the delay over, for example after a frame-size change.
    pub fn clear(&mut self) {
        let late = self.late;
        *self = Self::new(self.refresh);
        self.late = late;
    }

    /// The slot to upload the next frame into: a free one, else the oldest frame's.
    pub fn claim(&mut self) -> usize {
        (0..SLOTS)
            .find(|slot| self.held.iter().all(|h| h.slot != *slot))
            .unwrap_or_else(|| self.held.pop_front().expect("all slots held").slot)
    }

    /// Records the frame just uploaded into `slot` (from [`Timeline::claim`]). Returns the
    /// new delay beyond one period if the frame came too late and the delay grew.
    pub fn push(&mut self, slot: usize, admit: Admit) -> Option<f64> {
        let frame = match admit {
            Admit::Ignore => return None,
            Admit::Warming => None,
            Admit::Timed(frame) => Some(frame),
        };
        self.held.retain(|h| h.slot != slot);
        let previous = self.held.back().and_then(|h| h.frame);
        let mut grew = None;
        if let Some(frame) = frame
            && let Some(previous) = previous
            && let Some((generation, shown)) = self.shown
            && generation == frame.generation
            && previous.generation == frame.generation
            && frame.index == previous.index + 1
            && shown > previous.time
            // Frames held up together are one late event, not several.
            && self.shown_extra + (shown - previous.time) + self.refresh / 2.0 > self.extra
        {
            // Content past the previous frame was due before this one, the other end of
            // the blend, arrived: it was held instead, so this frame came too late.
            self.late += 1;
            if self.shrank {
                self.quiet_needed = (self.quiet_needed * 2.0).min(MAX_QUIET_TICKS);
                self.shrank = false;
            }
            self.quiet_from = self.display;
            let extra = (self.shown_extra + (shown - previous.time) + self.refresh / 2.0)
                .min(self.largest_extra());
            if extra > self.extra {
                self.extra = extra;
                grew = Some(extra);
            }
        }
        self.held.push_back(Held { slot, frame });
        grew
    }

    /// What to show on the refresh at display time `display`, for a source `period`
    /// (`None` while unknown).
    pub fn pick(&mut self, display: i64, period: Option<f64>) -> Pick {
        self.shrink_when_quiet(display as f64);
        let Some(newest) = self.held.back().copied() else {
            return Pick::Nothing;
        };
        let (Some(frame), Some(period)) = (newest.frame, period) else {
            return Pick::Hold(newest.slot);
        };
        if period < self.refresh * FAST_SOURCE {
            return Pick::Hold(newest.slot);
        }
        let generation = frame.generation;
        let mut at = display as f64 - self.delay(period);
        if let Some((shown_generation, shown)) = self.shown
            && shown_generation == generation
        {
            // Never go back in time, even when the delay grows.
            at = at.max(shown);
        }
        self.shown = Some((generation, at));
        self.shown_extra = self.extra;
        let frames: Vec<(usize, ContentFrame)> = self
            .held
            .iter()
            .filter_map(|h| h.frame.map(|f| (h.slot, f)))
            .filter(|(_, f)| f.generation == generation)
            .collect();
        let (first_slot, first) = frames[0];
        if at >= frame.time {
            return Pick::Hold(newest.slot);
        }
        if at < first.time {
            // Not yet time for this generation (just after a pause or seek): keep showing
            // the last frame before it, if one is still held.
            let before = self
                .held
                .iter()
                .take_while(|h| h.frame.is_none_or(|f| f.generation != generation))
                .last();
            return Pick::Hold(before.map_or(first_slot, |h| h.slot));
        }
        for pair in frames.windows(2) {
            let ((previous, a), (next, b)) = (pair[0], pair[1]);
            if a.time <= at && at < b.time {
                let t = ((at - a.time) / (b.time - a.time)) as f32;
                if t <= T_EPSILON {
                    return Pick::Hold(previous);
                }
                if t >= 1.0 - T_EPSILON {
                    return Pick::Hold(next);
                }
                return Pick::Blend {
                    previous,
                    next,
                    t,
                    pair: Pair {
                        generation,
                        previous: a.index,
                        next: b.index,
                    },
                };
            }
        }
        Pick::Hold(newest.slot)
    }
}

impl Timeline {
    /// After a quiet spell with no late frame, eases the delay back towards its start.
    fn shrink_when_quiet(&mut self, display: f64) {
        self.display = Some(display);
        let quiet_from = *self.quiet_from.get_or_insert(display);
        let start = start_extra(self.refresh);
        if self.extra > start && display - quiet_from >= self.quiet_needed {
            self.extra = (self.extra - self.refresh * SHRINK_PER_REFRESH).max(start);
            self.shrank = true;
        }
    }
}

/// The delay beyond one period that a run starts with.
fn start_extra(refresh: f64) -> f64 {
    (refresh * START_EXTRA_REFRESHES).max(START_EXTRA_TICKS)
}

/// DXGI's frame statistics: the last present the display showed and its vblank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    pub present_count: u32,
    pub refresh_count: u32,
    /// Vblank time on the capture clock.
    pub vblank: i64,
}

/// Refreshes the period is measured over before it replaces the nominal one.
const MEASURE_REFRESHES: i64 = 120;
/// A measured period further than this from the nominal one means the statistics broke.
const MEASURE_TOLERANCE: f64 = 0.05;

/// Predicts the display time of the next present from DXGI frame statistics.
#[derive(Debug)]
pub struct DisplayClock {
    nominal: f64,
    period: f64,
    anchor: Option<(u32, i64)>,
    latest: Option<FrameStats>,
    last: Option<i64>,
}

impl DisplayClock {
    /// `nominal` is the compositor's refresh period in ticks.
    pub fn new(nominal: i64) -> Self {
        Self {
            nominal: nominal as f64,
            period: nominal as f64,
            anchor: None,
            latest: None,
            last: None,
        }
    }

    /// The refresh period in ticks: measured once possible, nominal until then.
    pub fn period(&self) -> f64 {
        self.period
    }

    pub fn on_stats(&mut self, stats: FrameStats) {
        if self.latest == Some(stats) {
            return;
        }
        match self.anchor {
            None => self.anchor = Some((stats.refresh_count, stats.vblank)),
            Some((refresh, vblank)) => {
                let refreshes = i64::from(stats.refresh_count.wrapping_sub(refresh) as i32);
                if refreshes <= 0 {
                    self.anchor = Some((stats.refresh_count, stats.vblank));
                } else if refreshes >= MEASURE_REFRESHES {
                    let measured = (stats.vblank - vblank) as f64 / refreshes as f64;
                    if (measured / self.nominal - 1.0).abs() <= MEASURE_TOLERANCE {
                        self.period = measured;
                    } else {
                        // A mode change or a gap in the statistics: measure again.
                        self.anchor = Some((stats.refresh_count, stats.vblank));
                    }
                }
            }
        }
        self.latest = Some(stats);
    }

    /// When present number `next_present` will reach the screen, if one present goes out
    /// per refresh from now on. Always later than the previous answer.
    pub fn next_vblank(&mut self, next_present: u32, now: i64) -> i64 {
        let period = self.period;
        let mut at = match self.latest {
            Some(stats) => {
                let presents = f64::from(next_present.wrapping_sub(stats.present_count) as i32);
                let predicted = stats.vblank as f64 + presents * period;
                if predicted < now as f64 + period / 2.0 {
                    // Behind: the next vblank on the grid that is far enough ahead.
                    let since = (now as f64 + period / 2.0 - stats.vblank as f64) / period;
                    stats.vblank as f64 + since.ceil() * period
                } else {
                    predicted
                }
            }
            None => now as f64 + period,
        }
        .round() as i64;
        if let Some(last) = self.last
            && (at as f64) < last as f64 + period / 2.0
        {
            at = last + period.round() as i64;
        }
        self.last = Some(at);
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: f64 = 10_000.0;

    /// Capture times of a `fps` source shown on a `hz` display: each frame appears on the
    /// first vblank at or after its content time, plus a small fixed lag.
    fn quantised(fps: f64, hz: f64, frames: usize, start: f64) -> Vec<(f64, i64)> {
        let period = TICKS_PER_SECOND as f64 / fps;
        let refresh = TICKS_PER_SECOND as f64 / hz;
        (0..frames)
            .map(|i| {
                // Off the vblank grid, as a real source is, so rounding cannot flip a vblank.
                let content = start + 0.3 * refresh + i as f64 * period;
                let vblank = (content / refresh).ceil() * refresh;
                (content, vblank.round() as i64)
            })
            .collect()
    }

    /// Feeds frames and returns (true content time, admitted frame) for timed frames.
    fn feed(clock: &mut ContentClock, frames: &[(f64, i64)]) -> Vec<(f64, ContentFrame)> {
        frames
            .iter()
            .filter_map(|&(truth, t)| match clock.on_frame(t) {
                Admit::Timed(f) => Some((truth, f)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn film_rates_land_on_their_own_timeline() {
        for (fps, hz) in [
            (24.0, 60.0),
            (24_000.0 / 1001.0, 60.0),
            (25.0, 60.0),
            (30.0, 60.0),
            (24.0, 144.0),
            (24_000.0 / 1001.0, 59.94),
            (48.0, 60.0),
            (50.0, 60.0),
            (50.0, 144.0),
        ] {
            let mut clock = ContentClock::default();
            clock.set_refresh(TICKS_PER_SECOND as f64 / hz);
            let frames = quantised(fps, hz, 400, 1e9);
            let timed = feed(&mut clock, &frames);
            assert_eq!(timed.len(), 400 - WARMUP_GAPS, "{fps} on {hz}");
            // The content line sits a mean lag after the truth, and that lag drifts slowly
            // when the rates beat (23.976 on 60 Hz); what matters is that each step between
            // frames is the true one. The first few seconds settle
            // from about 0.5 ms.
            let settled = &timed[100..];
            let worst = settled
                .windows(2)
                .map(|w| ((w[1].1.time - w[0].1.time) - (w[1].0 - w[0].0)).abs())
                .fold(0.0, f64::max);
            assert!(
                worst < 0.35 * MS,
                "{fps} fps on {hz} Hz: steps off by up to {:.2} ms",
                worst / MS
            );
            let period = TICKS_PER_SECOND as f64 / fps;
            assert!(
                (clock.period().unwrap() / period - 1.0).abs() < 0.002,
                "{fps} on {hz}: period {}",
                clock.period().unwrap()
            );
            assert_eq!(clock.restarts(), 0);
        }
    }

    #[test]
    fn warm_up_shows_frames_as_they_are_then_times_them() {
        let mut clock = ContentClock::default();
        let frames = quantised(24.0, 60.0, 12, 0.0);
        let admits: Vec<Admit> = frames.iter().map(|&(_, t)| clock.on_frame(t)).collect();
        assert!(admits[..WARMUP_GAPS].iter().all(|a| *a == Admit::Warming));
        assert!(
            admits[WARMUP_GAPS..]
                .iter()
                .all(|a| matches!(a, Admit::Timed(_)))
        );
        // 3:2 cadence: the median gap would be a whole number of refreshes; the mean is the film.
        let period = clock.period().unwrap();
        assert!((period / (TICKS_PER_SECOND as f64 / 24.0) - 1.0).abs() < 0.05);
    }

    #[test]
    fn one_long_gap_in_warm_up_does_not_set_the_rate() {
        let mut clock = ContentClock::default();
        let period = 416_667i64;
        let mut times: Vec<i64> = (0..5).map(|i| i * period).collect();
        // Half a second of nothing (not long enough to restart: no rate yet), then on.
        times.extend((0..5).map(|i| 5_000_000 + i * period));
        for t in &times {
            clock.on_frame(*t);
        }
        assert!((clock.period().unwrap() / period as f64 - 1.0).abs() < 0.01);
    }

    #[test]
    fn duplicate_and_backwards_timestamps_are_ignored() {
        let mut clock = ContentClock::default();
        assert_eq!(clock.on_frame(100), Admit::Warming);
        assert_eq!(clock.on_frame(100), Admit::Ignore);
        assert_eq!(clock.on_frame(50), Admit::Ignore);
    }

    #[test]
    fn a_dropped_frame_skips_an_index() {
        let mut clock = ContentClock::default();
        let mut frames = quantised(24.0, 60.0, 60, 0.0);
        frames.remove(40);
        let timed = feed(&mut clock, &frames);
        let indices: Vec<i64> = timed.iter().map(|(_, f)| f.index).collect();
        let jump = indices.windows(2).filter(|w| w[1] - w[0] == 2).count();
        assert_eq!(jump, 1, "{indices:?}");
        assert!(indices.windows(2).all(|w| w[1] > w[0]));
        assert_eq!(clock.restarts(), 0);
    }

    #[test]
    fn a_pause_starts_a_new_generation_with_the_same_rate() {
        let mut clock = ContentClock::default();
        let before = quantised(24.0, 60.0, 50, 0.0);
        let after = quantised(24.0, 60.0, 50, before.last().unwrap().0 + 2e7);
        let first = feed(&mut clock, &before);
        let second = feed(&mut clock, &after);
        // No warm-up after the pause: every frame is timed at once.
        assert_eq!(second.len(), 50);
        assert_eq!(second[0].1.generation, first[0].1.generation + 1);
        assert_eq!(clock.restarts(), 1);
    }

    #[test]
    fn a_rate_change_warms_up_again() {
        let mut clock = ContentClock::default();
        let before = quantised(24.0, 60.0, 100, 0.0);
        let after = quantised(30.0, 60.0, 100, before.last().unwrap().0 + 333_334.0);
        feed(&mut clock, &before);
        let timed = feed(&mut clock, &after);
        let period = clock.period().unwrap();
        assert!(
            (period / (TICKS_PER_SECOND as f64 / 30.0) - 1.0).abs() < 0.01,
            "period {period}"
        );
        assert!(timed.len() > 80);
    }

    /// A simulated media-mode run: source frames arrive `lag` after their vblank, the
    /// display ticks at `hz`, and every refresh asks the timeline what to show.
    struct Run {
        picks: Vec<(i64, Pick)>,
        shown: Vec<f64>,
        late_after_settle: u32,
        timeline: Timeline,
    }

    fn simulate(fps: f64, hz: f64, seconds: f64, lag: f64, gaps: &[(f64, f64)]) -> Run {
        simulate_from(fps, hz, seconds, lag, gaps, None, 0.0, &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn simulate_from(
        fps: f64,
        hz: f64,
        seconds: f64,
        lag: f64,
        gaps: &[(f64, f64)],
        extra: Option<f64>,
        jitter: f64,
        hiccups: &[(usize, f64)],
    ) -> Run {
        let refresh = TICKS_PER_SECOND as f64 / hz;
        let mut frames = quantised(fps, hz, (fps * seconds) as usize, 1e8);
        // Remove frames in the given (start, end) seconds, like a pause.
        frames.retain(|(content, _)| {
            !gaps
                .iter()
                .any(|&(a, b)| *content >= 1e8 + a * 1e7 && *content < 1e8 + b * 1e7)
        });
        let mut clock = ContentClock::default();
        clock.set_refresh(refresh);
        let mut timeline = Timeline::new(refresh);
        if let Some(extra) = extra {
            timeline.extra = extra;
        }
        // Each frame's own capture lag: `lag` plus up to `jitter`, plus any hiccup.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let lags: Vec<f64> = (0..frames.len())
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let hiccup: f64 = hiccups.iter().filter(|h| h.0 == i).map(|h| h.1).sum();
                lag + jitter * (seed % 1000) as f64 / 1000.0 + hiccup
            })
            .collect();
        let mut arrivals: Vec<(f64, usize)> = frames
            .iter()
            .enumerate()
            .map(|(i, f)| (f.1 as f64 + lags[i], i))
            .collect();
        // Frames are delivered in order: one held up holds up those behind it.
        for i in 1..arrivals.len() {
            arrivals[i].0 = arrivals[i].0.max(arrivals[i - 1].0);
        }
        let mut next = 0;
        let mut picks = Vec::new();
        let mut shown = Vec::new();
        let mut late_at_settle = None;
        let end = frames.last().unwrap().1 as f64 + 1e7;
        let mut now = 1e8;
        while now < end {
            while next < frames.len() && arrivals[next].0 <= now {
                let admit = clock.on_frame(frames[next].1);
                if admit != Admit::Ignore {
                    let slot = timeline.claim();
                    timeline.push(slot, admit);
                }
                next += 1;
            }
            // One frame queued: what is rendered now shows on the vblank after next.
            let display = (now + refresh).round() as i64;
            let pick = timeline.pick(display, clock.period());
            if let Some((_, at)) = timeline.shown {
                shown.push(at);
            }
            picks.push((display, pick));
            if late_at_settle.is_none() && now > 1e8 + 2e7 {
                late_at_settle = Some(timeline.late());
            }
            now += refresh;
        }
        Run {
            picks,
            shown,
            late_after_settle: timeline.late() - late_at_settle.unwrap_or(0),
            timeline,
        }
    }

    #[test]
    fn film_on_60hz_steps_one_refresh_per_refresh() {
        for (fps, lag_ms) in [(24.0, 4.0), (24_000.0 / 1001.0, 12.0), (30.0, 9.0)] {
            let run = simulate(fps, 60.0, 12.0, lag_ms * MS, &[]);
            let refresh = TICKS_PER_SECOND as f64 / 60.0;
            // After two seconds: every step of the shown content time is one refresh.
            let steps: Vec<f64> = run.shown.windows(2).map(|w| w[1] - w[0]).collect();
            let settled = &steps[150..steps.len() - 30];
            let worst = settled
                .iter()
                .map(|s| (s - refresh).abs())
                .fold(0.0, f64::max);
            assert!(
                worst < 0.05 * MS,
                "{fps} fps, lag {lag_ms} ms: step off by {:.3} ms",
                worst / MS
            );
            assert_eq!(run.late_after_settle, 0, "{fps} fps lag {lag_ms}");
            let blended = run.picks[150..run.picks.len() - 30]
                .iter()
                .filter(|(_, p)| matches!(p, Pick::Blend { .. }))
                .count();
            // Most refreshes fall between two frames.
            assert!(
                blended * 10 > (run.picks.len() - 180) * 4,
                "{fps} fps: {blended} of {} blended, late {}",
                run.picks.len() - 180,
                run.timeline.late()
            );
        }
    }

    #[test]
    fn a_late_source_grows_the_delay_once() {
        // 100 ms of capture lag is more than the starting delay covers.
        let run = simulate(24.0, 60.0, 10.0, 100.0 * MS, &[]);
        assert!(run.timeline.late() >= 1);
        assert_eq!(run.late_after_settle, 0);
        let refresh = TICKS_PER_SECOND as f64 / 60.0;
        assert!(run.timeline.extra > start_extra(refresh));
    }

    #[test]
    fn a_jittery_capture_grows_the_delay_until_steps_are_even() {
        // Capture lag of 1 to 4 refreshes on 60 Hz, and 2 to 4 on 144 Hz: more than the
        // starting delay covers, but never more than the frame itself (adversary C's case).
        for (fps, hz, lag, jitter) in [
            (24.0, 60.0, 16.7, 50.0),
            (24.0, 60.0, 33.3, 33.3),
            (24.0, 144.0, 13.9, 13.9),
            (30.0, 60.0, 16.7, 33.3),
        ] {
            let run = simulate_from(fps, hz, 30.0, lag * MS, &[], None, jitter * MS, &[]);
            let refresh = TICKS_PER_SECOND as f64 / hz;
            let steps: Vec<f64> = run.shown.windows(2).map(|w| w[1] - w[0]).collect();
            let tail = &steps[steps.len() / 3..steps.len() - 30];
            // Steps within 1% of a refresh are even: easing the delay back moves them 0.5%.
            let uneven = tail
                .iter()
                .filter(|s| (*s - refresh).abs() > refresh * 0.01)
                .count();
            // A late frame is a hitch of its own; once the delay has grown, none remain.
            assert!(
                uneven <= 2 && run.timeline.late() <= 3,
                "{fps} on {hz}, lag {lag}+{jitter} ms: {uneven} uneven steps, {} late, delay {:.1} ms",
                run.timeline.late(),
                run.timeline.extra / MS
            );
            let held_past = run.picks[run.picks.len() / 3..run.picks.len() - 30]
                .iter()
                .filter(|(_, p)| matches!(p, Pick::Hold(_)))
                .count();
            // Holds remain only where the content time falls on a frame (30 on 60).
            if fps == 24.0 {
                assert!(held_past * 20 < run.picks.len(), "{held_past} holds");
            }
        }
    }

    #[test]
    fn the_delay_eases_back_after_one_hiccup() {
        let refresh = TICKS_PER_SECOND as f64 / 60.0;
        // Frame 200 is held up 90 ms once, at about 8 s; the run lasts 80 s.
        let run = simulate_from(
            24.0,
            60.0,
            80.0,
            4.0 * MS,
            &[],
            None,
            0.0,
            &[(200, 90.0 * MS)],
        );
        assert_eq!(run.timeline.late(), 1);
        assert_eq!(run.timeline.extra, start_extra(refresh));
        // Easing back is invisible: no step more than 1% off a refresh after the hiccup.
        let steps: Vec<f64> = run.shown.windows(2).map(|w| w[1] - w[0]).collect();
        let worst = steps[1000..steps.len() - 30]
            .iter()
            .map(|s| (s - refresh).abs())
            .fold(0.0, f64::max);
        assert!(worst <= refresh * 0.01, "{:.3} ms", worst / MS);
    }

    #[test]
    fn after_a_pause_the_old_frame_stays_until_the_new_one_is_due() {
        let refresh = 166_667.0;
        let period = 416_667.0;
        let mut timeline = Timeline::new(refresh);
        let frame = |generation, index, time| {
            Admit::Timed(ContentFrame {
                generation,
                index,
                time,
            })
        };
        for (i, slot) in (0..3).zip([0, 1, 2]) {
            timeline.push(slot, frame(1, i, i as f64 * period));
        }
        // Resumed: the new generation's first frame is at 10 s.
        timeline.push(3, frame(2, 0, 1e8));
        let delay = timeline.delay(period);
        // Shortly before it is due, the last frame of the old generation is still shown.
        assert_eq!(
            timeline.pick((1e8 + delay - refresh) as i64, Some(period)),
            Pick::Hold(2)
        );
        assert_eq!(
            timeline.pick((1e8 + delay + 1.0) as i64, Some(period)),
            Pick::Hold(3)
        );
    }

    #[test]
    fn a_pause_does_not_grow_the_delay() {
        let run = simulate(24.0, 60.0, 12.0, 4.0 * MS, &[(5.0, 7.0)]);
        let refresh = TICKS_PER_SECOND as f64 / 60.0;
        assert_eq!(run.timeline.late(), 0);
        assert_eq!(run.timeline.extra, start_extra(refresh));
    }

    #[test]
    fn no_blend_crosses_a_generation() {
        let run = simulate(24.0, 60.0, 12.0, 4.0 * MS, &[(5.0, 7.0)]);
        let generations: std::collections::HashSet<u64> = run
            .picks
            .iter()
            .filter_map(|(_, p)| match p {
                Pick::Blend { pair, .. } => Some(pair.generation),
                _ => None,
            })
            .collect();
        assert_eq!(generations.len(), 2);
    }

    #[test]
    fn a_source_as_fast_as_the_display_is_shown_as_it_comes() {
        let run = simulate(60.0, 60.0, 4.0, 4.0 * MS, &[]);
        assert!(
            run.picks
                .iter()
                .all(|(_, p)| matches!(p, Pick::Hold(_) | Pick::Nothing))
        );
    }

    #[test]
    fn the_largest_delay_still_finds_its_frames_in_the_slots() {
        // 30 fps on 60 Hz with the delay at its cap: the frames the timeline asks for are
        // still held, so it blends every other refresh as usual.
        let refresh = TICKS_PER_SECOND as f64 / 60.0;
        let cap = Timeline::new(refresh).largest_extra();
        let run = simulate_from(30.0, 60.0, 10.0, 4.0 * MS, &[], Some(cap), 0.0, &[]);
        assert_eq!(run.timeline.extra, cap);
        assert_eq!(run.timeline.late(), 0);
        let tail = &run.picks[150..run.picks.len() - 30];
        let blended = tail
            .iter()
            .filter(|(_, p)| matches!(p, Pick::Blend { .. }))
            .count();
        assert!(
            blended * 10 >= tail.len() * 4,
            "{blended} of {}",
            tail.len()
        );
        // Every pick is a blend or a frame at its own content time, never the oldest held
        // frame standing in for a missing one.
        let steps: Vec<f64> = run.shown.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(
            steps[150..steps.len() - 30]
                .iter()
                .all(|s| (s - refresh).abs() < 0.05 * MS)
        );
    }

    #[test]
    fn slots_are_reused_oldest_first() {
        let mut timeline = Timeline::new(166_667.0);
        let mut clock = ContentClock::default();
        let mut slots = Vec::new();
        for (_, t) in quantised(24.0, 60.0, 20, 0.0) {
            let admit = clock.on_frame(t);
            let slot = timeline.claim();
            timeline.push(slot, admit);
            slots.push(slot);
        }
        assert_eq!(&slots[..SLOTS], &(0..SLOTS).collect::<Vec<_>>()[..]);
        assert_eq!(&slots[SLOTS..SLOTS + 3], &[0, 1, 2]);
        assert_eq!(timeline.held.len(), SLOTS);
    }

    #[test]
    fn nearest_rounds_a_blend_to_a_held_frame() {
        let pair = Pair {
            generation: 1,
            previous: 0,
            next: 1,
        };
        let blend = |t| Pick::Blend {
            previous: 3,
            next: 4,
            t,
            pair,
        };
        assert_eq!(blend(0.2).nearest(), Pick::Hold(3));
        assert_eq!(blend(0.7).nearest(), Pick::Hold(4));
        assert_eq!(Pick::Hold(2).nearest(), Pick::Hold(2));
    }

    #[test]
    fn display_clock_learns_a_59_94_hz_display() {
        let nominal = TICKS_PER_SECOND / 60;
        let real = TICKS_PER_SECOND as f64 * 1001.0 / 60_000.0;
        let mut clock = DisplayClock::new(nominal);
        // Present n is shown on vblank n + 2; statistics report the one before it.
        let mut worst_late: f64 = 0.0;
        for n in 1u32..400 {
            let now = (f64::from(n) * real) as i64;
            clock.on_stats(FrameStats {
                present_count: n - 1,
                refresh_count: n + 1,
                vblank: (f64::from(n + 1) * real).round() as i64,
            });
            let predicted = clock.next_vblank(n, now);
            let truth = f64::from(n + 2) * real;
            if n > 200 {
                worst_late = worst_late.max((predicted as f64 - truth).abs());
            }
        }
        assert!(
            worst_late < 0.1 * MS,
            "prediction off by {:.3} ms",
            worst_late / MS
        );
        assert!((clock.period() / real - 1.0).abs() < 1e-4);
    }

    #[test]
    fn display_times_always_increase() {
        let mut clock = DisplayClock::new(166_667);
        let mut last = 0;
        for now in [0i64, 10, 20, 5_000_000, 5_000_001, 4_000_000] {
            let at = clock.next_vblank(0, now);
            assert!(at > last, "{at} after {last}");
            last = at;
        }
        // Statistics that put the predicted vblank in the past snap to the grid ahead.
        clock.on_stats(FrameStats {
            present_count: 0,
            refresh_count: 0,
            vblank: 0,
        });
        let at = clock.next_vblank(1, 9_000_000);
        assert!(at >= 9_000_000 && at % 166_667 == 0, "{at}");
    }
}
