use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use engine::framegen::{self, Interpolator};
use engine::image::RgbaImage;
use engine::metrics;

pub struct Options {
    pub factor: usize,
    pub runs: usize,
    pub csv: Option<PathBuf>,
    /// Backend names to run; all when `None`.
    pub only: Option<Vec<String>>,
}

/// One backend's result on one clip.
pub struct Row {
    pub clip: String,
    pub backend: String,
    pub frames: usize,
    pub psnr_mean: f64,
    pub psnr_worst: f64,
    pub ssim_mean: f64,
    pub ms_mean: f64,
    pub ms_p95: f64,
}

/// PSNR of identical frames is infinite. Cap it so a mean stays meaningful.
const PSNR_CAP: f64 = 100.0;

pub fn run(corpus: &Path, options: &Options) -> Result<Vec<Row>> {
    ensure!(options.factor >= 2, "--factor must be at least 2");
    ensure!(options.runs >= 1, "--runs must be at least 1");
    if let Some(only) = &options.only {
        let known: Vec<String> = framegen::backends()
            .iter()
            .map(|b| b.name().to_string())
            .collect();
        for name in only {
            ensure!(
                known.contains(name),
                "unknown backend {name:?} in --only; known: {}",
                known.join(", ")
            );
        }
    }
    let mut rows = Vec::new();
    let mut skipped = 0;
    for clip in clips(corpus)? {
        let name = clip.file_name().unwrap().to_string_lossy().into_owned();
        // One bad clip must not throw away the results of all the others.
        match score_clip(&name, &clip, options) {
            Ok(clip_rows) => rows.extend(clip_rows),
            Err(error) => {
                eprintln!("skipping clip {name}: {error:#}");
                skipped += 1;
            }
        }
    }
    ensure!(
        !rows.is_empty(),
        "no clip could be scored ({skipped} skipped)"
    );
    Ok(rows)
}

fn score_clip(name: &str, clip: &Path, options: &Options) -> Result<Vec<Row>> {
    let frames = load_frames(clip)?;
    ensure!(
        frames.len() > options.factor,
        "needs more than {} frames, found {}",
        options.factor,
        frames.len()
    );
    framegen::backends()
        .into_iter()
        .filter(|b| {
            options
                .only
                .as_ref()
                .is_none_or(|only| only.iter().any(|n| n == b.name()))
        })
        .map(|mut backend| score(name, backend.as_mut(), &frames, options))
        .collect()
}

fn score(
    clip: &str,
    backend: &mut dyn Interpolator,
    frames: &[RgbaImage],
    options: &Options,
) -> Result<Row> {
    let k = options.factor;
    let mut psnrs = Vec::new();
    let mut ssims = Vec::new();
    let mut times = Vec::new();
    for base in (0..frames.len() - k).step_by(k) {
        let (previous, next) = (&frames[base], &frames[base + k]);
        for j in 1..k {
            let t = j as f32 / k as f32;
            let mut output = None;
            for _ in 0..options.runs {
                let start = Instant::now();
                let frame = backend.interpolate(previous, next, t)?;
                times.push(start.elapsed().as_secs_f64() * 1000.0);
                output = Some(frame);
            }
            let output = output.unwrap();
            let truth = &frames[base + j];
            psnrs.push(metrics::psnr(truth, &output)?.min(PSNR_CAP));
            ssims.push(metrics::ssim(truth, &output)?);
        }
    }
    times.sort_by(f64::total_cmp);
    Ok(Row {
        clip: clip.to_owned(),
        backend: backend.name().to_owned(),
        frames: psnrs.len(),
        psnr_mean: mean(&psnrs),
        psnr_worst: psnrs.iter().copied().fold(f64::INFINITY, f64::min),
        ssim_mean: mean(&ssims),
        ms_mean: mean(&times),
        ms_p95: times[((times.len() - 1) as f64 * 0.95).round() as usize],
    })
}

fn clips(corpus: &Path) -> Result<Vec<PathBuf>> {
    let mut clips: Vec<PathBuf> = std::fs::read_dir(corpus)
        .with_context(|| format!("reading {}", corpus.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .collect();
    clips.sort_by_cached_key(|p| natural_key(&p.file_name().unwrap().to_string_lossy()));
    ensure!(
        !clips.is_empty(),
        "{} has no clip folders",
        corpus.display()
    );
    Ok(clips)
}

fn load_frames(clip: &Path) -> Result<Vec<RgbaImage>> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(clip)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        })
        .collect();
    // ffmpeg's frame_%d writes frame_1, frame_10, frame_2..., so sort numbers by value.
    paths.sort_by_cached_key(|p| natural_key(&p.file_name().unwrap().to_string_lossy()));
    let frames = paths
        .iter()
        .map(|p| RgbaImage::load_png(p))
        .collect::<Result<Vec<_>>>()?;
    if let Some(first) = frames.first() {
        ensure!(
            frames
                .iter()
                .all(|f| (f.width, f.height) == (first.width, first.height)),
            "{}: frames differ in size",
            clip.display()
        );
    }
    Ok(frames)
}

/// Sort key that orders runs of digits by their numeric value: f2 < f10.
fn natural_key(name: &str) -> Vec<(u8, u128, String)> {
    let mut key = Vec::new();
    let mut chars = name.chars().peekable();
    while let Some(&c) = chars.peek() {
        let digits = c.is_ascii_digit();
        let mut run = String::new();
        while let Some(&c) = chars.peek().filter(|c| c.is_ascii_digit() == digits) {
            run.push(c);
            chars.next();
        }
        key.push(if digits {
            (1, run.parse().unwrap_or(u128::MAX), run)
        } else {
            (0, 0, run)
        });
    }
    key
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

pub fn markdown(rows: &[Row]) -> String {
    let mut out = String::from(
        "| clip | backend | frames | PSNR mean (dB) | PSNR worst (dB) | SSIM mean | ms mean | ms p95 |\n|---|---|---|---|---|---|---|---|\n",
    );
    for r in rows {
        writeln!(
            out,
            "| {} | {} | {} | {:.2} | {:.2} | {:.4} | {:.2} | {:.2} |",
            r.clip,
            r.backend,
            r.frames,
            r.psnr_mean,
            r.psnr_worst,
            r.ssim_mean,
            r.ms_mean,
            r.ms_p95
        )
        .unwrap();
    }
    out
}

pub fn csv(rows: &[Row]) -> String {
    let mut out =
        String::from("clip,backend,frames,psnr_mean,psnr_worst,ssim_mean,ms_mean,ms_p95\n");
    for r in rows {
        writeln!(
            out,
            "{},{},{},{:.4},{:.4},{:.6},{:.4},{:.4}",
            r.clip,
            r.backend,
            r.frames,
            r.psnr_mean,
            r.psnr_worst,
            r.ssim_mean,
            r.ms_mean,
            r.ms_p95
        )
        .unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> RgbaImage {
        RgbaImage::new(8, 8, vec![value; 256]).unwrap()
    }

    #[test]
    fn static_clip_is_perfect_for_every_baseline() {
        let frames = vec![frame(50); 5];
        let options = Options {
            factor: 2,
            runs: 1,
            csv: None,
            only: None,
        };
        for mut backend in framegen::backends() {
            let row = score("static", backend.as_mut(), &frames, &options).unwrap();
            assert_eq!(row.frames, 2);
            assert_eq!(row.psnr_mean, PSNR_CAP);
        }
    }

    #[test]
    fn linear_fade_is_perfect_for_blend_and_not_for_repeat() {
        let frames: Vec<_> = (0..5).map(|i| frame(i * 40)).collect();
        let options = Options {
            factor: 2,
            runs: 1,
            csv: None,
            only: None,
        };
        let blend = score("fade", &mut framegen::LinearBlend, &frames, &options).unwrap();
        let repeat = score("fade", &mut framegen::RepeatPrevious, &frames, &options).unwrap();
        assert_eq!(blend.psnr_mean, PSNR_CAP);
        assert!(repeat.psnr_mean < 30.0);
    }

    #[test]
    fn frame_numbers_sort_by_value_not_by_text() {
        let mut names = vec!["f10.png", "f2.png", "f1.png", "f11.png", "f3.png"];
        names.sort_by_key(|n| natural_key(n));
        assert_eq!(names, ["f1.png", "f2.png", "f3.png", "f10.png", "f11.png"]);
    }

    #[test]
    fn a_bad_clip_is_skipped_and_the_rest_still_score() {
        let corpus = std::env::temp_dir().join(format!("fgbench-skip-{}", std::process::id()));
        let good = corpus.join("good");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(corpus.join("empty")).unwrap();
        for i in 0..3 {
            frame(i * 40)
                .save_png(&good.join(format!("f{i}.png")))
                .unwrap();
        }
        let options = Options {
            factor: 2,
            runs: 1,
            csv: None,
            only: None,
        };
        let rows = run(&corpus, &options).unwrap();
        assert!(!rows.is_empty() && rows.iter().all(|r| r.clip == "good"));
        std::fs::remove_dir_all(&corpus).unwrap();
    }

    #[test]
    fn factor_three_rebuilds_two_frames_per_gap() {
        let frames = vec![frame(0); 7];
        let options = Options {
            factor: 3,
            runs: 1,
            csv: None,
            only: None,
        };
        let row = score("static", &mut framegen::LinearBlend, &frames, &options).unwrap();
        assert_eq!(row.frames, 4);
    }

    #[test]
    fn an_unknown_only_name_is_an_error() {
        let dir = std::env::temp_dir().join("fgbench-unknown-only");
        let _ = std::fs::create_dir_all(&dir);
        let options = Options {
            factor: 2,
            runs: 1,
            csv: None,
            only: Some(vec!["flow-cpu".into(), "flwo-cpu".into()]),
        };
        let Err(error) = run(&dir, &options) else {
            panic!("a misspelled backend name was accepted");
        };
        let error = error.to_string();
        assert!(error.contains("flwo-cpu"), "{error}");
    }
}
