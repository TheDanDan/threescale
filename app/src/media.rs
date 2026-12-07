//! `threescale scale --framegen media`: one frame per display refresh, each interpolated
//! at the right moment of a fixed-rate source such as a film. See `engine::media` and
//! `docs/plans/pr-11-media-mode.md`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use engine::capture::WindowCapture;
use engine::flow_scale::{FlowScale, Step};
use engine::framegen::gpu_flow::{Flow, MAX_DIVISOR, auto_divisor};
use engine::gpu::{AdapterChoice, Buffer, Gpu};
use engine::media::{Admit, ContentClock, DisplayClock, Pick, SLOTS, Timeline};
use engine::overlay::{Overlay, now_100ns, pump_messages, refresh_period};
use engine::pacing::{TICKS_PER_SECOND, WORK_BUDGET, displayed_frame_times};
use engine::scale::Scaler;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::core::BOOL;

/// Blending stops when the flow is at its smallest and still over budget this many pairs
/// in a row...
const OVER_AT_MAX_LIMIT: u32 = 10;
/// ...for this many refreshes, then the cost is measured again.
const NEAREST_REFRESHES: u64 = 600;

/// Check the compositor's refresh period this often, in refreshes, for a mode change.
const REFRESH_CHECK: u64 = 120;

/// Set by Ctrl+C or a closing console, so the run ends with its report.
static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn on_console_event(_event: u32) -> BOOL {
    STOP.store(true, Ordering::SeqCst);
    true.into()
}

pub struct Options {
    pub window: HWND,
    pub name: String,
    pub adapter: AdapterChoice,
    pub scaler: Scaler,
    /// `None`: choose from the frame size, then adapt to the measured cost.
    pub flow_divisor: Option<u32>,
    pub seconds: Option<f64>,
}

/// Frames for one source size: [`SLOTS`] held frames and the generated one.
struct Frames {
    size: (u32, u32),
    slots: Vec<Buffer>,
    generated: Buffer,
}

pub fn run(options: Options) -> Result<()> {
    let Options {
        window,
        name,
        adapter,
        scaler,
        flow_divisor,
        seconds,
    } = options;
    let mut gpu = Gpu::new(adapter)?;
    let mut overlay = Overlay::over_monitor_of_paced(&gpu, window)?;
    let mut capture = WindowCapture::new(window)?;
    let mut flow = Flow::new(&gpu)?;
    let nominal = refresh_period().unwrap_or(TICKS_PER_SECOND / 60);
    let mut nominal = nominal;
    let mut display = DisplayClock::new(nominal);
    let mut clock = ContentClock::default();
    clock.set_refresh(nominal as f64);
    // Ctrl+C stops the loop rather than the process, so the report still prints.
    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) };
    let mut timeline = Timeline::new(nominal as f64);
    let mut flow_scale = FlowScale::new(1, MAX_DIVISOR, flow_divisor.is_none());
    let (w, h) = overlay.size();
    println!(
        "media mode: showing {name:?} at {w}x{h}, one frame per refresh at {:.2} Hz, with {scaler:?}, on {}; close the window or press Ctrl+C to stop",
        TICKS_PER_SECOND as f64 / nominal as f64,
        gpu.adapter_name
    );

    let mut frames: Option<Frames> = None;
    let started = Instant::now();
    let mut refreshes = 0u64;
    let (mut blended, mut held, mut pairs) = (0u64, 0u64, 0u64);
    let mut flow_changes = 0usize;
    let mut over_at_max = 0u32;
    let mut nearest_until = 0u64;
    let mut cost_fallbacks = 0u32;
    let mut reported_delay_ms: Option<f64> = None;
    let mut displayed: Vec<(u32, i64)> = Vec::new();
    let mut pair_ms = Vec::new();
    // The swap chain signals once per present; only wait when the last pass presented.
    let mut presented = false;
    while seconds.is_none_or(|limit| started.elapsed().as_secs_f64() < limit) {
        if STOP.load(Ordering::SeqCst) {
            println!("stopping");
            break;
        }
        pump_messages();
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            println!("the window closed");
            break;
        }
        // One frame queued: this returns once a refresh has taken the previous one.
        if std::mem::take(&mut presented) {
            overlay.wait_for_frame(100);
        }
        let work_started = now_100ns();

        // Take every frame the capture has, oldest first.
        while let Some(frame) = capture.next_frame(Duration::ZERO)? {
            let size = (frame.image.width, frame.image.height);
            if size.0 == 0 || size.1 == 0 {
                continue;
            }
            if frames.as_ref().is_none_or(|f| f.size != size) {
                let bytes = frame.image.pixels.len() as u64;
                frames = Some(Frames {
                    size,
                    slots: (0..SLOTS)
                        .map(|_| gpu.buffer(bytes))
                        .collect::<Result<_>>()?,
                    generated: gpu.buffer(bytes)?,
                });
                // A new size is a new source: learn its rate again, and its cost.
                clock.restart();
                timeline.clear();
                let divisor = flow_divisor.unwrap_or_else(|| auto_divisor(size));
                flow_scale.restart(divisor);
                flow.set_divisor(divisor)?;
                over_at_max = 0;
                pair_ms.clear();
                println!(
                    "{}x{} source: optical flow at 1/{divisor}{}",
                    size.0,
                    size.1,
                    if flow_divisor.is_some() {
                        ", fixed"
                    } else {
                        ", adapts to the measured cost"
                    }
                );
            }
            let admit = clock.on_frame(frame.system_time);
            if admit == Admit::Ignore {
                continue;
            }
            let slot = timeline.claim();
            let buffers = frames.as_ref().unwrap();
            gpu.upload_into(&buffers.slots[slot], &frame.image.pixels)?;
            if timeline.push(slot, admit).is_some() {
                let period = clock.period().unwrap_or(0.0);
                println!(
                    "a frame arrived late: media mode now delays the picture by {:.0} ms",
                    timeline.delay(period) / 10_000.0
                );
                reported_delay_ms = Some(timeline.delay(period) / 10_000.0);
            }
        }
        let Some(buffers) = frames.as_ref() else {
            // Nothing captured yet; nothing presented, so the swap chain will not wait.
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        if let Some(period) = clock.period() {
            let delay_ms = timeline.delay(period) / 10_000.0;
            if reported_delay_ms.is_none_or(|ms| (ms - delay_ms).abs() >= 5.0) {
                println!(
                    "source at {:.3} fps; media mode delays the picture by {delay_ms:.0} ms, so set the player's audio delay to +{delay_ms:.0} ms to keep lip sync",
                    TICKS_PER_SECOND as f64 / period
                );
                reported_delay_ms = Some(delay_ms);
            }
        }

        if refreshes.is_multiple_of(REFRESH_CHECK)
            && let Some(period) = refresh_period()
            && (period as f64 / nominal as f64 - 1.0).abs() > 0.05
        {
            // The display mode changed: measure the new refresh from scratch.
            nominal = period;
            display = DisplayClock::new(nominal);
            println!(
                "the display now runs at {:.2} Hz",
                TICKS_PER_SECOND as f64 / nominal as f64
            );
        }
        if let Some(stats) = overlay.frame_statistics() {
            display.on_stats(stats);
            timeline.set_refresh(display.period());
            clock.set_refresh(display.period());
            if displayed
                .last()
                .is_none_or(|(count, _)| *count != stats.present_count)
            {
                displayed.push((stats.present_count, stats.vblank));
            }
        }
        let next_present = overlay.next_present_count().unwrap_or(0);
        let at = display.next_vblank(next_present, now_100ns());
        let mut pick = timeline.pick(at, clock.period());
        if refreshes < nearest_until {
            pick = pick.nearest();
        }
        let mut pair_started = false;
        match pick {
            Pick::Nothing => {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            Pick::Hold(slot) => {
                overlay.render(&mut gpu, &buffers.slots[slot], buffers.size, scaler)?;
                held += 1;
            }
            Pick::Blend {
                previous,
                next,
                t,
                pair,
            } => {
                let key = pair.key();
                let (previous, next) = (&buffers.slots[previous], &buffers.slots[next]);
                if flow.estimated() != Some(key) {
                    flow.estimate(&mut gpu, previous, next, buffers.size, key)?;
                    pair_started = true;
                    pairs += 1;
                }
                flow.warp(
                    &mut gpu,
                    previous,
                    next,
                    buffers.size,
                    t,
                    &buffers.generated,
                    key,
                )?;
                overlay.render(&mut gpu, &buffers.generated, buffers.size, scaler)?;
                blended += 1;
            }
        }
        overlay.flip()?;
        presented = true;
        refreshes += 1;

        if pair_started {
            // The heaviest refresh: uploads, the flow, a warp and a render.
            let work = (now_100ns() - work_started) as f64;
            let budget = display.period() * WORK_BUDGET;
            match flow_scale.on_work(work, budget) {
                Step::Ignore => {}
                Step::Keep => {
                    pair_ms.push(work / 10_000.0);
                    if work > budget
                        && (flow_scale.divisor() >= MAX_DIVISOR || flow_divisor.is_some())
                    {
                        over_at_max += 1;
                        if over_at_max >= OVER_AT_MAX_LIMIT {
                            over_at_max = 0;
                            cost_fallbacks += 1;
                            nearest_until = refreshes + NEAREST_REFRESHES;
                            println!(
                                "interpolating takes {:.2} ms against a {:.2} ms budget even at the smallest flow: showing whole frames for {NEAREST_REFRESHES} refreshes",
                                work / 10_000.0,
                                budget / 10_000.0
                            );
                        }
                    } else {
                        over_at_max = 0;
                    }
                }
                Step::Change(divisor) => {
                    flow.set_divisor(divisor)?;
                    flow_changes += 1;
                    pair_ms.clear();
                    println!(
                        "a new pair took {:.2} ms against a {:.2} ms budget: optical flow now at 1/{divisor}",
                        work / 10_000.0,
                        budget / 10_000.0
                    );
                }
            }
        }
    }

    if let Some(stats) = displayed_frame_times(&displayed) {
        println!(
            "output {:.1} fps; frame time (displayed) p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms",
            stats.fps, stats.p50_ms, stats.p95_ms, stats.p99_ms
        );
    }
    pair_ms.sort_by(f64::total_cmp);
    let period = clock.period();
    println!(
        "media: {refreshes} refreshes, {blended} blended, {held} held; {pairs} pairs, {} late frames, {cost_fallbacks} cost fallbacks; source {}; {} restarts; video delay {}; flow at 1/{} ({flow_changes} changes), new-pair refresh p50 {:.2} ms",
        timeline.late(),
        period.map_or("rate unknown".to_string(), |p| format!(
            "{:.3} fps",
            TICKS_PER_SECOND as f64 / p
        )),
        clock.restarts(),
        period.map_or("unknown".to_string(), |p| format!(
            "{:.0} ms",
            timeline.delay(p) / 10_000.0
        )),
        flow_scale.divisor(),
        pair_ms.get(pair_ms.len() / 2).copied().unwrap_or(f64::NAN),
    );
    Ok(())
}
