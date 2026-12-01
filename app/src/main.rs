//! ThreeScale command line:
//! - `threescale [--warp]` checks the GPU.
//! - `threescale capture --window <title>` records a window to PNGs (debug tool).
//! - `threescale scale --window <title>` shows the window full screen through the
//!   click-through overlay and reports capture-to-present latency.

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("capture") => capture(&args[1..]),
        Some("scale") => scale(&args[1..]),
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

/// `threescale scale --window <title> [--seconds N] [--scaler nearest|integer|bilinear|fsr[:stops]] [--warp]`
#[cfg(windows)]
fn scale(args: &[String]) -> anyhow::Result<()> {
    use anyhow::{Context, bail};
    use engine::capture::WindowCapture;
    use engine::gpu::{AdapterChoice, Gpu};
    use engine::overlay::{Overlay, pump_messages};
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let mut title = None;
    let mut seconds = None;
    let mut adapter = AdapterChoice::Hardware;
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
            "--scaler" => scaler = value()?.parse()?,
            other => bail!("unknown argument {other}"),
        }
    }
    let title = title.context("usage: threescale scale --window <title> [--seconds N] [--scaler nearest|integer|bilinear|fsr[:stops]] [--warp]")?;
    let (window, name) = pick_window(&title)?;
    let mut gpu = Gpu::new(adapter)?;
    let mut overlay = Overlay::over_monitor_of(&gpu, window)?;
    let mut capture = WindowCapture::new(window)?;
    let (w, h) = overlay.size();
    println!(
        "scaling {name:?} to {w}x{h} with {scaler:?} on {}; close the window or press Ctrl+C to stop",
        gpu.adapter_name
    );

    let started = Instant::now();
    let mut latencies_ms = Vec::new();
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
        let input = gpu.input(&frame.image.pixels)?;
        let presented = overlay.present(&mut gpu, &input, size, scaler)?;
        latencies_ms.push((presented - frame.system_time) as f64 / 10_000.0);
    }
    report_latency(&latencies_ms, started.elapsed().as_secs_f64());
    Ok(())
}

/// Latency here is from the compositor handing us a frame to our Present call.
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
        "{} frames, {:.1} fps; capture to present: p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms",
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
