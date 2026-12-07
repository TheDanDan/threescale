//! ThreeScale command line:
//! - `threescale [--warp]` checks the GPU.
//! - `threescale capture --window <title>` records a window to PNGs (debug tool).
//! - `threescale scale --window <title>` shows the window full screen through the
//!   click-through overlay, optionally with x2 frame generation (`--framegen 2`), and
//!   reports latency and output frame times. `--framegen media` shows one frame per
//!   display refresh instead, for video (see `media.rs`).
//! - `threescale demo [--fps N]` opens a window with a moving test pattern at a fixed rate.
//! - `threescale` with no arguments (or `threescale gui`) opens the window (see `gui.rs`).
//!
//! Scaling runs keep captured frames on the GPU when the adapter can share them; set
//! `THREESCALE_CPU_CAPTURE=1` to send them through the CPU instead. The report's
//! "capture to GPU" line says which way frames went and what it cost.

#[cfg(windows)]
mod demo;
#[cfg(windows)]
mod gui;
mod gui_model;
#[cfg(windows)]
mod media;
#[cfg(windows)]
mod session;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {
            free_console_if_own();
            match gui::run(&[]) {
                Ok(code) => std::process::exit(code),
                Err(error) => {
                    // Started from Explorer there is no console to print to.
                    gui::show_error(&format!("{error:#}"));
                    std::process::exit(1)
                }
            }
        }
        Some("gui") => std::process::exit(gui::run(&args[1..])?),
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
        frame
            .to_image()?
            .save_png(&out.join(format!("{i:04}.png")))?;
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
    use engine::framegen::gpu_flow::MAX_DIVISOR;
    use engine::gpu::AdapterChoice;
    use gui_model::Mode;

    let mut title = None;
    let mut seconds = None;
    let mut adapter = AdapterChoice::Hardware;
    let mut framegen = 1u32;
    let mut media = false;
    // None: pick from the frame size.
    let mut flow_divisor: Option<u32> = None;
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
    let mode = match (media, framegen) {
        (true, _) => Mode::Video,
        (false, 2) => Mode::Games,
        _ => Mode::ScaleOnly,
    };
    session::run(
        session::Session {
            window,
            name,
            mode,
            scaler,
            flow_divisor,
            seconds,
            adapter,
            stop_hint: "close the window or press Ctrl+C to stop",
        },
        stop_on_ctrl_c(),
        &mut |line| println!("{line}"),
    )
}

/// Started from Explorer, the process has a console window of its own that the GUI does not
/// need: free it. From a terminal, the console is shared and stays. (The binary keeps the
/// console subsystem on purpose, so the command line still prints.)
#[cfg(windows)]
fn free_console_if_own() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut processes = [0u32; 2];
    if unsafe { GetConsoleProcessList(&mut processes) } == 1 {
        let _ = unsafe { FreeConsole() };
    }
}

/// A stop flag that Ctrl+C (or closing the console) sets, so a run ends with its report.
#[cfg(windows)]
fn stop_on_ctrl_c() -> &'static std::sync::atomic::AtomicBool {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    use windows::core::BOOL;

    static STOP: AtomicBool = AtomicBool::new(false);
    unsafe extern "system" fn on_console_event(_event: u32) -> BOOL {
        STOP.store(true, Ordering::SeqCst);
        true.into()
    }
    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) };
    &STOP
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ThreeScale runs on Windows only.");
    std::process::exit(1);
}
