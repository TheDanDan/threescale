//! ThreeScale command line:
//! - `threescale [--warp]` checks the GPU.
//! - `threescale capture --window <title>` records a window to PNGs (debug tool).
//! - `threescale scale --window <title>` shows the window full screen through the
//!   click-through overlay, optionally with x2 frame generation (`--framegen 2`), and
//!   reports latency and output frame times. `--framegen media` shows one frame per
//!   display refresh instead, for video (see `media.rs`).
//! - `threescale demo [--fps N]` opens a window with a moving test pattern at a fixed rate.

#[cfg(windows)]
mod demo;
#[cfg(windows)]
mod media;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("capture") => capture(&args[1..]),
        Some("scale") => scale(&args[1..]),
        Some("demo") => demo::run(&args[1..]),
        _ => device_check(&args),
    }
}

#[cfg(windows)]
fn device_check(args: &[String]) -> anyhow::Result<()> {
    use engine::gpu::{AdapterChoice, Gpu};

    let choice = if args.iter().any(|arg| arg == "--warp") {
        AdapterChoice::Warp
    } else {
        AdapterChoice::Hardware
    };
    let gpu = Gpu::new(choice)?;
    println!(
        "ThreeScale {}: Direct3D 12 device ready on {}",
        env!("CARGO_PKG_VERSION"),
        gpu.adapter_name
    );
    Ok(())
}

/// `threescale capture --window <title> [--frames N] [--out DIR]`
#[cfg(windows)]
fn capture(args: &[String]) -> anyhow::Result<()> {
    use anyhow::{Context, bail};
    use engine::capture::{WindowCapture, check_timestamps};
    use std::time::Duration;

    let mut title = None;
    let mut frames = 60usize;
    let mut out = std::path::PathBuf::from("capture-out");
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = || iter.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--window" => title = Some(value()?.clone()),
            "--frames" => frames = value()?.parse().context("--frames must be a number")?,
            "--out" => out = value()?.into(),
            other => bail!("unknown argument {other}"),
        }
    }
    let title =
        title.context("usage: threescale capture --window <title> [--frames N] [--out DIR]")?;
    if frames == 0 {
        bail!("--frames must be at least 1");
    }
    let (window, name) = pick_window(&title)?;
    println!("capturing {name:?}");
    std::fs::create_dir_all(&out)?;
    let mut capture = WindowCapture::new(window)?;
    let mut captured = Vec::with_capacity(frames);
    while captured.len() < frames {
        match capture.next_frame(Duration::from_secs(2))? {
            Some(frame) => captured.push(frame),
            None => bail!("no frame for 2 s; is the window minimised or not redrawing?"),
        }
    }
    check_timestamps(&captured)?;
    let mut log = String::from("frame,system_time_100ns,delta_ms\n");
    for (i, frame) in captured.iter().enumerate() {
        frame.image.save_png(&out.join(format!("{i:04}.png")))?;
        let delta = i
            .checked_sub(1)
            .map(|p| (frame.system_time - captured[p].system_time) as f64 / 10_000.0)
            .unwrap_or(0.0);
        log.push_str(&format!("{i},{},{delta:.3}\n", frame.system_time));
    }
    std::fs::write(out.join("timestamps.csv"), log)?;
    let span = (captured.last().unwrap().system_time - captured[0].system_time) as f64 / 1e7;
    if span > 0.0 {
        println!(
            "{} frames in {span:.2} s ({:.1} fps) written to {}",
            frames,
            (frames - 1) as f64 / span,
            out.display()
        );
    }
    Ok(())
}

/// Picks the one visible window whose title contains `title`.
#[cfg(windows)]
fn pick_window(title: &str) -> anyhow::Result<(windows::Win32::Foundation::HWND, String)> {
    let matches = engine::capture::find_windows(title);
    match matches.as_slice() {
        [] => anyhow::bail!("no visible window title contains {title:?}"),
        [only] => Ok(only.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|(_, name)| name.as_str()).collect();
            anyhow::bail!(
                "{} windows match {title:?}: {names:?}; be more specific",
                many.len()
            )
        }
    }
}

/// `threescale scale --window <title> [--seconds N] [--scaler nearest|integer|bilinear|fsr[:stops]] [--framegen 1|2|media] [--flow-scale auto|1|2|3|4] [--warp]`
#[cfg(windows)]
fn scale(args: &[String]) -> anyhow::Result<()> {
    use anyhow::{Context, bail};
    use engine::capture::WindowCapture;
    use engine::flow_scale::{FlowScale, Step};
    use engine::framegen::gpu_flow::{Flow, MAX_DIVISOR, auto_divisor};
    use engine::gpu::{AdapterChoice, Gpu};
    use engine::overlay::{Overlay, now_100ns, pump_messages, refresh_period};
    use engine::pacing::{Pacer, TICKS_PER_SECOND, displayed_frame_times, frame_times};
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let mut title = None;
    let mut seconds = None;
    let mut adapter = AdapterChoice::Hardware;
    let mut framegen = 1u32;
    let mut media = false;
    // None: pick from the frame size.
    let mut flow_divisor: Option<u32> = None;
    let mut flow_changes = 0usize;
    let mut scaler = engine::scale::Scaler::Fsr {
        sharpness: engine::scale::Scaler::DEFAULT_FSR_SHARPNESS,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = || iter.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--window" => title = Some(value()?.clone()),
            "--seconds" => {
                seconds = Some(
                    value()?
                        .parse::<f64>()
                        .context("--seconds must be a number")?,
                )
            }
            "--warp" => adapter = AdapterChoice::Warp,
            "--flow-scale" => {
                let text = value()?;
                flow_divisor = match text.as_str() {
                    "auto" => None,
                    n => Some(n.parse().ok().filter(|d| (1..=MAX_DIVISOR).contains(d)).with_context(|| {
                        format!("--flow-scale must be auto or 1 to {MAX_DIVISOR} (the flow runs at 1/N size), got {n}")
                    })?),
                };
            }
            "--scaler" => scaler = value()?.parse()?,
            "--framegen" => {
                let text = value()?;
                media = text == "media";
                if !media {
                    framegen = text
                        .parse()
                        .ok()
                        .filter(|n| (1..=2).contains(n))
                        .with_context(|| format!("--framegen must be 1 (off), 2, or media (one frame per refresh, for video); got {text}"))?;
                }
            }
            other => bail!("unknown argument {other}"),
        }
    }
    let title = title.context("usage: threescale scale --window <title> [--seconds N] [--scaler nearest|integer|bilinear|fsr[:stops]] [--framegen 1|2|media] [--flow-scale auto|1|2|3|4] [--warp]")?;
    let (window, name) = pick_window(&title)?;
    if media {
        return media::run(media::Options {
            window,
            name,
            adapter,
            scaler,
            flow_divisor,
            seconds,
        });
    }
    let mut gpu = Gpu::new(adapter)?;
    let mut overlay = Overlay::over_monitor_of(&gpu, window)?;
    let mut capture = WindowCapture::new(window)?;
    let mut flow = Flow::new(&gpu)?;
    let refresh = refresh_period().unwrap_or(TICKS_PER_SECOND / 60);
    let (w, h) = overlay.size();
    println!(
        "scaling {name:?} to {w}x{h} at {:.1} Hz with {scaler:?}, frame generation x{framegen}, on {}; close the window or press Ctrl+C to stop",
        TICKS_PER_SECOND as f64 / refresh as f64,
        gpu.adapter_name
    );

    // Two frame buffers that swap roles: the previous source frame and the newest one.
    let mut frames: Option<((u32, u32), [engine::gpu::Buffer; 2])> = None;
    let mut generated = None;
    let mut newest = 0usize;
    let mut have_previous = false;
    let mut pacer = Pacer::default();
    let mut flow_scale = FlowScale::new(1, MAX_DIVISOR, flow_divisor.is_none());
    let started = Instant::now();
    let mut latencies_ms = Vec::new();
    let mut presents = Vec::new();
    // (present count, vblank time) as the display reports them.
    let mut displayed: Vec<(u32, i64)> = Vec::new();
    let mut generated_count = 0usize;
    // Where the x2 work goes, per generated frame, in ms.
    let mut flow_ms = Vec::new();
    let mut render_ms = Vec::new();
    let mut flip_ms = Vec::new();
    while seconds.is_none_or(|limit| started.elapsed().as_secs_f64() < limit) {
        pump_messages();
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            println!("the window closed");
            break;
        }
        let Some(frame) = capture.next_frame(Duration::from_millis(100))? else {
            continue;
        };
        let size = (frame.image.width, frame.image.height);
        if size.0 == 0 || size.1 == 0 {
            continue;
        }
        if frames.as_ref().is_none_or(|(s, _)| *s != size) {
            // New size: fresh buffers, and no interpolation across the change.
            let bytes = frame.image.pixels.len() as u64;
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
                println!(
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
                );
            }
        }
        let buffers = &frames.as_ref().unwrap().1;
        newest ^= 1;
        gpu.upload_into(&buffers[newest], &frame.image.pixels)?;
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
            println!("the work no longer fits the budget: optical flow now at 1/{divisor}");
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
                    println!(
                        "generating took {:.2} ms against a {:.2} ms budget: optical flow now at 1/{divisor}",
                        work as f64 / 10_000.0,
                        budget / 10_000.0
                    );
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
    report_latency(&latencies_ms, started.elapsed().as_secs_f64());
    // What the display showed, from DXGI; the present calls only say when we handed frames over.
    let (source, stats) = match displayed_frame_times(&displayed) {
        Some(stats) => ("displayed", Some(stats)),
        None => ("present calls", frame_times(&presents)),
    };
    if let Some(stats) = stats {
        println!(
            "output {:.1} fps ({} generated of {} presents); frame time ({source}) p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms",
            stats.fps,
            generated_count,
            presents.len(),
            stats.p50_ms,
            stats.p95_ms,
            stats.p99_ms
        );
    }
    if framegen == 2 {
        let p50 = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
        };
        let budget = pacer.interval().map_or(f64::NAN, |i| {
            i as f64 / 20_000.0 * engine::pacing::WORK_BUDGET
        });
        println!(
            "x2 work per generated frame at 1/{} flow (p50): flow {:.2} ms, two renders {:.2} ms, flip {:.2} ms; budget {budget:.2} ms; {flow_changes} flow scale changes",
            flow_scale.divisor(),
            p50(&mut flow_ms),
            p50(&mut render_ms),
            p50(&mut flip_ms),
        );
    }
    Ok(())
}

/// Sleeps until the capture clock reaches `target`: coarse sleep, then a short spin.
#[cfg(windows)]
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

/// Latency here is from receiving a captured frame to our Present call for it.
/// It leaves out the wait for vblank and scan-out, which a hardware probe would add.
#[cfg(windows)]
fn report_latency(latencies_ms: &[f64], seconds: f64) {
    if latencies_ms.is_empty() {
        println!("no frames presented");
        return;
    }
    let mut sorted = latencies_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    println!(
        "{} frames, {:.1} fps; frame arrival to present: p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms",
        sorted.len(),
        sorted.len() as f64 / seconds,
        at(0.5),
        at(0.95),
        at(1.0)
    );
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ThreeScale runs on Windows only.");
    std::process::exit(1);
}
