# PR 9: Flow scale and where the x2 time goes

## Problem
I tested live on the RX 6600 with a 50 fps source, using `threescale scale --framegen 2`. It generated 9 of 1012 frames. Each generated frame has to fit in 0.75 × half of the 20 ms interval, which is 7.5 ms. The bench measures the flow at about 25 ms for 960x540, and that includes uploads and readback. The live window is bigger than that, so the pacer is right to turn generation off.

## Change
1. **Flow scale.** `Flow::set_divisor(d)`, with d from 1 to 4, computes the optical flow on the frames shrunk by d in each direction. The warp still runs on the full frames.
   - **`luma.hlsl`** now writes the mean luma of a d×d box of source pixels, clamped at the edges. With d = 1 it is the same per-pixel luma as before.
   - **`flow_warp.hlsl`** looks up the fields at `position / d` and scales vectors by `d`. With d = 1 this is exact, so the GPU-vs-CPU agreement test is unchanged.
   - **Cost.** The matching cost scales with the number of flow pixels: d = 2 does about ¼ of it, and d = 3 about ⅑.
   - **`auto_divisor(size)`** keeps the flow at or under about 960x540, the size the matcher was measured at. That gives 1080p → 2, 2560x1080 → 3, and 4K → 4. The app uses it unless `--flow-scale 1..4` is given.
2. **Where the time goes.** With `--framegen 2`, the app prints p50 times per generated frame for the flow, the two renders and the flip, next to the budget. The next test on hardware then shows which stage to attack if it still doesn't fit.
3. **Bench.** fgbench adds `flow-gpu-d2`, so CI and local benches show the quality cost of half-size flow.

## Tests
- d = 2..4 on a moving texture: PSNR against the true midpoint beats a linear blend by at least 3 dB and stays within 4 dB of full-size flow. This includes odd sizes (101x67).
- Out-of-range divisors are refused.
- Host-side table for `auto_divisor`.

## Not in this PR
- Asynchronous generation, so that x2 is allowed the whole interval instead of half of it.
- Capture straight into a GPU texture, with no CPU staging copy.

## Interrogate (3 adversaries: A and B on Sonnet, C on Opus)

No findings. Adversary C ported the shrink, `flow_at` and the warp to the host and checked them against the CPU reference:
- **d = 1 is bit-identical** at 192x128 and 101x67.
- **Bounds hold** at every size from 1x1 to 20x20 for d = 1..4.
- **Uniform-shift vectors are right.** They line up to within 0.01 px when the shrunk shift is a whole number.
- **The PSNR test passes** in the port: 192x128 gives d2 52.5 dB against full 48.6 dB.

Noted quality cost, not a bug: at sizes not divisible by d, the last flow column covers a clamped box. At 257x193 with d = 4, the right edge loses about 3.8 dB.
