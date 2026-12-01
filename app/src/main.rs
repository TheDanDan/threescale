//! ThreeScale command line. Today: `threescale [--warp]` checks the GPU, and
//! `threescale capture` records a window to PNGs (a debug tool for the capture stage).
//! The overlay, scaling and frame generation arrive in later PRs.

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("capture") => capture(&args[1..]),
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
    use engine::capture::{WindowCapture, check_timestamps, find_windows};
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
    let matches = find_windows(&title);
    let (window, name) = match matches.as_slice() {
        [] => bail!("no visible window title contains {title:?}"),
        [only] => only.clone(),
        many => {
            let names: Vec<&str> = many.iter().map(|(_, name)| name.as_str()).collect();
            bail!(
                "{} windows match {title:?}: {names:?}; be more specific",
                many.len()
            )
        }
    };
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

#[cfg(not(windows))]
fn main() {
    eprintln!("ThreeScale runs on Windows only.");
    std::process::exit(1);
}
