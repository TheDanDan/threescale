//! A scaling run on one window: scale only, x2 frame generation, or media mode. The
//! command line and the GUI both start runs here; `stop` ends one, and every line of its
//! report goes to `log`.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use engine::capture::WindowCapture;
use engine::flow_scale::{FlowScale, Step};
use engine::framegen::gpu_flow::{Flow, MAX_DIVISOR, auto_divisor};
use engine::gpu::{AdapterChoice, Gpu};
use engine::overlay::{Overlay, now_100ns, pump_messages, refresh_period};
use engine::pacing::{Pacer, TICKS_PER_SECOND, displayed_frame_times, frame_times};
use engine::scale::Scaler;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::gui_model::Mode;

pub struct Session {
    pub window: HWND,
    pub name: String,
    pub mode: Mode,
    pub scaler: Scaler,
    /// `None`: choose from the frame size, then adapt to the measured cost.
    pub flow_divisor: Option<u32>,
    pub seconds: Option<f64>,
    pub adapter: AdapterChoice,
    /// How the user stops the run, for the first line of the log.
    pub stop_hint: &'static str,
}

/// Runs until the window closes, `seconds` pass, `stop` is set, or an error.
pub fn run(session: Session, stop: &AtomicBool, log: &mut dyn FnMut(String)) -> Result<()> {
    if session.mode == Mode::Video {
        return crate::media::run(session, stop, log);
    }
    let Session {
        window,
        name,
        mode,
        scaler,
        flow_divisor,
        seconds,
        adapter,
        stop_hint,
    } = session;
    let framegen = if mode == Mode::Games { 2u32 } else { 1 };
    let mut flow_changes = 0usize;
    let mut gpu = Gpu::new(adapter)?;
    let mut overlay = Overlay::over_monitor_of(&gpu, window)?;
    let mut capture = WindowCapture::for_gpu(window, &mut gpu)?;
    let mut flow = Flow::new(&gpu)?;
    let refresh = refresh_period().unwrap_or(TICKS_PER_SECOND / 60);
    let (w, h) = overlay.size();
    log(format!(
        "scaling {name:?} to {w}x{h} at {:.1} Hz with {scaler:?}, frame generation x{framegen}, on {}; {stop_hint}",
        TICKS_PER_SECOND as f64 / refresh as f64,
        gpu.adapter_name
    ));
    log(format!("capture: {}", capture.path()));

    // Two frame buffers that swap roles: the previous source frame and the newest one.
    let mut frames: Option<((u32, u32), [engine::gpu::Buffer; 2])> = None;
    let mut generated = None;
    let mut newest = 0usize;
    let mut have_previous = false;
    let mut pacer = Pacer::default();
    let mut flow_scale = FlowScale::new(1, MAX_DIVISOR, flow_divisor.is_none());
    let started = Instant::now();
    let mut latencies_ms = Vec::new();
    // From a frame's arrival until it is in GPU memory: the capture's own cost.
    let mut load_ms = Vec::new();
    let mut presents = Vec::new();
    // (present count, vblank time) as the display reports them.
    let mut displayed: Vec<(u32, i64)> = Vec::new();
    let mut generated_count = 0usize;
    // Where the x2 work goes, per generated frame, in ms.
    let mut flow_ms = Vec::new();
    let mut render_ms = Vec::new();
    let mut flip_ms = Vec::new();
    while seconds.is_none_or(|limit| started.elapsed().as_secs_f64() < limit) {
        if stop.load(Ordering::SeqCst) {
            log("stopping".to_string());
            break;
        }
        pump_messages();
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            log("the window closed".to_string());
            break;
        }
        let Some(frame) = capture.next_frame(Duration::from_millis(100))? else {
            continue;
        };
        if let Some(notice) = capture.take_notice() {
            log(notice);
            // The cost report is for the path in use at the end.
            load_ms.clear();
        }
        let size = (frame.width, frame.height);
        if size.0 == 0 || size.1 == 0 {
            continue;
        }
        if frames.as_ref().is_none_or(|(s, _)| *s != size) {
            // New size: fresh buffers, and no interpolation across the change.
            let bytes = frame.bytes();
            frames = Some((size, [gpu.buffer(bytes)?, gpu.buffer(bytes)?]));
            generated = Some(gpu.buffer(bytes)?);
            have_previous = false;
            pacer.reset();
            if framegen == 2 {
                flow_scale.restart(flow_divisor.unwrap_or_else(|| auto_divisor(size)));
                // The cost measured at the old size and scale says nothing about the new one.
                pacer.forget_work();
                flow_ms.clear();
                render_ms.clear();
                flip_ms.clear();
                let divisor = flow_scale.divisor();
                flow.set_divisor(divisor)?;
                log(format!(
                    "{}x{} source: optical flow starts at {}x{} (1/{divisor}){}",
                    size.0,
                    size.1,
                    size.0.div_ceil(divisor),
                    size.1.div_ceil(divisor),
                    if flow_divisor.is_some() {
                        ", fixed"
                    } else {
                        ", adapts to the measured cost"
                    }
                ));
            }
        }
        let buffers = &frames.as_ref().unwrap().1;
        newest ^= 1;
        capture.load(&frame, &mut gpu, &buffers[newest])?;
        load_ms.push((now_100ns() - frame.arrived) as f64 / 10_000.0);
        pacer.on_capture(frame.system_time);
        if framegen == 2
            && have_previous
            && pacer.work_over_budget()
            && let Step::Change(divisor) =
                flow_scale.on_skipped_for_cost(pacer.work_budget().unwrap_or(f64::INFINITY))
        {
            // The source sped up and the measured cost no longer fits: shrink the flow now
            // rather than stop generating until the pacer measures again.
            flow.set_divisor(divisor)?;
            pacer.forget_work();
            flow_changes += 1;
            flow_ms.clear();
            render_ms.clear();
            flip_ms.clear();
            log(format!(
                "the work no longer fits the budget: optical flow now at 1/{divisor}"
            ));
        }

        let presented = if framegen == 2 && have_previous && pacer.should_generate(refresh) {
            // Generate and show the midpoint now, render the real frame ahead, then show it
            // half an interval later: the wait is the only thing between the two flips.
            let work_started = now_100ns();
            let middle = generated.as_ref().unwrap();
            flow.interpolate(
                &mut gpu,
                &buffers[newest ^ 1],
                &buffers[newest],
                size,
                0.5,
                middle,
            )?;
            let flowed = now_100ns();
            overlay.render(&mut gpu, middle, size, scaler)?;
            let rendered = now_100ns();
            let at = overlay.flip()?;
            let flipped = now_100ns();
            if let Some(sample) = overlay.last_displayed()
                && displayed.last().is_none_or(|(count, _)| *count != sample.0)
            {
                displayed.push(sample);
            }
            overlay.render(&mut gpu, &buffers[newest], size, scaler)?;
            let done = now_100ns();
            let work = done - work_started;
            let budget = pacer.work_budget().unwrap_or(f64::INFINITY);
            match flow_scale.on_work(work as f64, budget) {
                Step::Ignore => {}
                Step::Keep => {
                    pacer.on_work(work);
                    // Only steady frames at the scale in use: not warm-ups, not the frame
                    // that made the scale change.
                    flow_ms.push((flowed - work_started) as f64 / 10_000.0);
                    render_ms.push(((rendered - flowed) + (done - flipped)) as f64 / 10_000.0);
                    flip_ms.push((flipped - rendered) as f64 / 10_000.0);
                }
                Step::Change(divisor) => {
                    flow.set_divisor(divisor)?;
                    pacer.forget_work();
                    flow_changes += 1;
                    flow_ms.clear();
                    render_ms.clear();
                    flip_ms.clear();
                    log(format!(
                        "generating took {:.2} ms against a {:.2} ms budget: optical flow now at 1/{divisor}",
                        work as f64 / 10_000.0,
                        budget / 10_000.0
                    ));
                }
            }
            presents.push(at);
            generated_count += 1;
            wait_until(pacer.real_frame_at(at), now_100ns);
            overlay.flip()?
        } else {
            overlay.present(&mut gpu, &buffers[newest], size, scaler)?
        };
        presents.push(presented);
        if let Some(sample) = overlay.last_displayed()
            && displayed.last().is_none_or(|(count, _)| *count != sample.0)
        {
            displayed.push(sample);
        }
        have_previous = true;
        latencies_ms.push((presented - frame.arrived) as f64 / 10_000.0);
    }
    report_latency(&latencies_ms, started.elapsed().as_secs_f64(), log);
    report_load(&load_ms, capture.path(), log);
    // What the display showed, from DXGI; the present calls only say when we handed frames over.
    let (source, stats) = match displayed_frame_times(&displayed) {
        Some(stats) => ("displayed", Some(stats)),
        None => ("present calls", frame_times(&presents)),
    };
    if let Some(stats) = stats {
        log(format!(
            "output {:.1} fps ({} generated of {} presents); frame time ({source}) p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms",
            stats.fps,
            generated_count,
            presents.len(),
            stats.p50_ms,
            stats.p95_ms,
            stats.p99_ms
        ));
    }
    if framegen == 2 {
        let p50 = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
        };
        let budget = pacer.interval().map_or(f64::NAN, |i| {
            i as f64 / 20_000.0 * engine::pacing::WORK_BUDGET
        });
        log(format!(
            "x2 work per generated frame at 1/{} flow (p50): flow {:.2} ms, two renders {:.2} ms, flip {:.2} ms; budget {budget:.2} ms; {flow_changes} flow scale changes",
            flow_scale.divisor(),
            p50(&mut flow_ms),
            p50(&mut render_ms),
            p50(&mut flip_ms),
        ));
    }
    Ok(())
}

/// Sleeps until the capture clock reaches `target`: coarse sleep, then a short spin.
fn wait_until(target: i64, now: impl Fn() -> i64) {
    loop {
        let left = target - now();
        if left <= 0 {
            return;
        }
        if left > 20_000 {
            // More than 2 ms left: sleep most of it.
            std::thread::sleep(std::time::Duration::from_micros(
                ((left - 10_000) / 10) as u64,
            ));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// How long frames took from arrival to GPU memory, and which way they went.
pub fn report_load(load_ms: &[f64], path: &str, log: &mut dyn FnMut(String)) {
    if load_ms.is_empty() {
        return;
    }
    let mut sorted = load_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    log(format!(
        "capture to GPU: p50 {:.2} ms, p95 {:.2} ms, {path}",
        at(0.5),
        at(0.95)
    ));
}

/// Latency here is from receiving a captured frame to our Present call for it.
/// It leaves out the wait for vblank and scan-out, which a hardware probe would add.
fn report_latency(latencies_ms: &[f64], seconds: f64, log: &mut dyn FnMut(String)) {
    if latencies_ms.is_empty() {
        log("no frames presented".to_string());
        return;
    }
    let mut sorted = latencies_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    log(format!(
        "{} frames, {:.1} fps; frame arrival to present: p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms",
        sorted.len(),
        sorted.len() as f64 / seconds,
        at(0.5),
        at(0.95),
        at(1.0)
    ));
}
