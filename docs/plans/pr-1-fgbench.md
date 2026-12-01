# PR 1: Frame generation bench

Goal: one command that scores any frame generation backend on clips where the real in-between frames are known, so PR 2's three candidates are compared on numbers, not impressions.

## Data shapes

- `engine::framegen::Interpolator`: `name()` and `interpolate(previous, next, t) -> RgbaImage`. CPU images in and out, so the bench can drive any backend; GPU backends upload and read back inside the call and add GPU timestamps in PR 2.
- Baselines: `RepeatPrevious` (the floor) and `LinearBlend` (a cross-fade with no motion).
- `engine::metrics::{psnr, ssim}`: PSNR over RGB; SSIM on BT.601 luma, 8x8 uniform windows at every position via summed-area tables. Alpha is ignored.
- Clip = folder of same-size PNGs sorted by name. Factor k keeps every k-th frame and rebuilds the k-1 frames between at t = j/k.
- Result row: clip, backend, frames, PSNR mean and worst, SSIM mean, ms mean and p95. Printed as Markdown, optionally written as CSV.

## Corpus

`fgbench synth <dir>` writes five 960x540, 25-frame clips. Each isolates one failure mode: `pan` (non-integer camera pan over fine detail), `sprite_over_hud` (motion behind a static HUD), `particles` (many small independent movers), `zoom` (motion that varies across the frame) and `scene_cut` (no correct answer across the cut).

They are generated rather than committed, so the repo stays small and holds no third-party footage. Real game clips go in the same layout. Record at 120 fps or more with a lossless codec, then `ffmpeg -i clip.mkv clip/frame_%04d.png`.

## Verification

- [x] Unit: PSNR is infinite for identical images and 48.13 dB for an off-by-one image; alpha is ignored; SSIM is 1 for identical images, stays above 0.9 for a brightness shift and drops below 0.1 for a flat image; blend is exact at t = 0, 0.5 and 1; a static clip is perfect for both baselines; a linear fade is perfect for blend and not for repeat; factor 3 rebuilds two frames per gap.
- [x] Live: `fgbench synth` then `fgbench run --runs 5` on the synthetic corpus produces the table below.
- [x] Perf: baseline CPU time recorded below. GPU time per backend arrives with the GPU backends in PR 2.

## Review (before coding)

Each finding was confirmed by running something:

1. ffmpeg writes RGB PNGs without alpha by default, and the PR 0 loader rejected them (`must be 8-bit RGBA` on a generated RGB file). The loader now accepts grey, grey+alpha, RGB, RGBA, palette and 16-bit PNGs as RGBA8, covered by a test.
2. Timings from a debug build are meaningless. The bench warns when it is not built with `--release`.
3. PSNR is infinite for a perfect frame, which breaks a mean. Per-frame PSNR is capped at 100 dB, and the static-clip test checks it.
4. Image loading would swamp the timings at 1440p. Only the `interpolate` call is timed.
5. A newer clippy (1.100) rejects `chunks_exact` with a constant size, which failed PR 0's first CI run. New code uses `as_chunks`.

## Baseline results

Synthetic corpus, factor 2, 5 timing runs per frame, release build on a 4-core Linux container (CPU only; timings are a reference, not a target):

| clip | backend | frames | PSNR mean (dB) | PSNR worst (dB) | SSIM mean | ms mean | ms p95 |
|---|---|---|---|---|---|---|---|
| pan | repeat | 12 | 17.79 | 17.79 | -0.0542 | 0.36 | 0.92 |
| pan | blend | 12 | 19.68 | 19.68 | -0.0276 | 1.54 | 2.24 |
| particles | repeat | 12 | 23.93 | 23.78 | 0.9722 | 0.35 | 0.89 |
| particles | blend | 12 | 25.70 | 25.65 | 0.9664 | 1.57 | 2.26 |
| scene_cut | repeat | 12 | 19.46 | 15.56 | 0.2101 | 0.36 | 0.97 |
| scene_cut | blend | 12 | 22.67 | 20.17 | 0.3402 | 1.55 | 2.26 |
| sprite_over_hud | repeat | 12 | 30.34 | 29.85 | 0.9931 | 0.37 | 0.96 |
| sprite_over_hud | blend | 12 | 33.16 | 32.68 | 0.9927 | 1.75 | 2.62 |
| zoom | repeat | 12 | 20.77 | 19.61 | 0.3422 | 0.38 | 1.08 |
| zoom | blend | 12 | 22.92 | 21.26 | 0.3964 | 1.62 | 2.40 |

Reading it: blend gains about 2 to 3 dB of PSNR over repeat everywhere, but SSIM barely moves or gets worse (particles), because a cross-fade turns every moving edge into two faint ones. The pan clip's negative SSIM means the shifted checker is anti-correlated with the truth, which is exactly what motion-compensated interpolation has to fix. PR 2's bar is the MVP predicate: at least 3 dB over blend, with SSIM that improves too.
