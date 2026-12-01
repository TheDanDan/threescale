# PR 5: scalers

Goal: choose how the game image is resized onto the overlay: `--scaler nearest|integer|bilinear|fsr[:stops]`.

## Design

- `scale::Scaler` (cross-platform) handles parsing, placement and the effective scaler. `scale::Scaling` (Windows) owns the
  kernels and builds the dispatches into any pitched RGBA8 target. The overlay uses it, and so do the tests,
  which read back into a buffer.
- **Nearest** and **bilinear** run in one shader (`scale/blit.hlsl`, mode constant).
- **Integer** uses `layout::fit_integer`: the largest whole factor that fits, centred, with nearest sampling, so it is
  pixel-perfect. It falls back to the aspect fit when even 1x does not fit.
- **FSR 1** uses AMD's MIT headers, vendored unmodified in `shaders/third_party/fsr1`:
  - EASU (`scale/fsr_easu.hlsl`) upscales into a rect-sized intermediate. Our frames are buffers, not textures, so
    the gather callbacks emulate `Texture2D.Gather*` with clamped loads.
  - RCAS (`scale/fsr_rcas.hlsl`) sharpens into the output. Sharpness is in stops (0 is the strongest; the default is 0.2).
  - FSR only upscales; when shrinking it falls back to bilinear.
  - Vendored shaders compile with HLSL 2018 and without `-WX`. Ours keep HLSL 2021 and `-WX`.
- The default for `threescale scale` is FSR.

## Tests (WARP in CI)

- Nearest and integer replicate source pixels exactly, including the black bars.
- Every scaler keeps a flat colour flat (within 1).
- A 2x box-downscaled synthetic scene is upscaled back. Bilinear and FSR must beat nearest, and FSR must be within
  1 dB of bilinear or better. The PSNRs are printed.

## Deferred

- NVIDIA Image Scaling (NIS): next, if FSR alone is not enough. It needs its coefficient tables vendored.
- Cursor drawing and clipping: a follow-up PR (5b), because it touches system cursor state.

## Interrogate review

3 adversaries (2 Sonnet, 1 Opus).

| Finding | Found by | Proof | Fix |
| --- | --- | --- | --- |
| FSR ran at 1:1 (a game at monitor resolution, with FSR as the default) and changed the image | C | host test: `effective` returned FSR at 1920x1080 → 1920x1080; a numpy port changed 10333 of 15360 pixels (34.4 dB) | 1:1 is a plain copy for every scaler (`one_to_one_leaves_the_image_unchanged` on WARP) |
| Nearest sampled at pixel corners, not centres, so a 3-to-5 mapping was lopsided | B | transliteration: 2→3 gave `[0,0,1]` instead of `[0,1,1]` | centre mapping `(2o+1)·src / (2·rect)`; WARP test for 3→5 |
| No test placed bilinear or FSR with bars, odd sizes, or a reused intermediate | C | probe: every bilinear and FSR test case had rect (0, 0) and filled the target | C's `bars_and_intermediate_reuse_match_an_exact_target` added |

Also: `fit_integer` falls back to `fit` for a 0-sized source (B noted it; it was not counted as a finding).
No findings in the FSR gather emulation: A and C each compared it with clamped `Texture2D.Gather` in float32 (0 mismatches over 86752 and 7 size pairs). C showed the PSNR test fails for all 23 wrong gather orders.
