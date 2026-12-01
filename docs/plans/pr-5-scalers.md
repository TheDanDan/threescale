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
