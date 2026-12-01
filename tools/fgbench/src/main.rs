//! fgbench: score frame generation backends on clips with known in-between frames.
//!
//! A clip is a folder of same-size PNG frames, sorted by file name. With factor k the
//! bench keeps every k-th frame, asks each backend to rebuild the k-1 frames between,
//! and compares them with the real ones.
//!
//!   fgbench synth <out_dir>                       write the synthetic corpus
//!   fgbench run <corpus_dir> [--factor 2] [--runs 3] [--csv <file>] [--only flow-cpu,blend]

mod bench;
mod synth;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("synth") => {
            let out = PathBuf::from(args.get(1).context("usage: fgbench synth <out_dir>")?);
            synth::write_corpus(&out)?;
            println!("wrote synthetic corpus to {}", out.display());
        }
        Some("run") => {
            let corpus = PathBuf::from(args.get(1).context("usage: fgbench run <corpus_dir>")?);
            let options = bench::Options {
                factor: flag(&args, "--factor")?.unwrap_or(2),
                runs: flag(&args, "--runs")?.unwrap_or(3),
                csv: flag::<PathBuf>(&args, "--csv")?,
                only: flag::<String>(&args, "--only")?
                    .map(|names| names.split(',').map(str::to_owned).collect()),
            };
            if cfg!(debug_assertions) {
                eprintln!("warning: debug build; timings are meaningless. Use --release.");
            }
            let rows = bench::run(&corpus, &options)?;
            print!("{}", bench::markdown(&rows));
            if let Some(path) = &options.csv {
                std::fs::write(path, bench::csv(&rows))?;
            }
        }
        _ => bail!(
            "usage: fgbench synth <out_dir> | fgbench run <corpus_dir> [--factor 2] [--runs 3] [--csv <file>] [--only a,b]"
        ),
    }
    Ok(())
}

fn flag<T: std::str::FromStr>(args: &[String], name: &str) -> Result<Option<T>> {
    let Some(index) = args.iter().position(|a| a == name) else {
        return Ok(None);
    };
    let value = args
        .get(index + 1)
        .with_context(|| format!("{name} needs a value"))?;
    value
        .parse()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("invalid value for {name}: {value}"))
}
