# PR 6: live frame generation (x2) with pacing

Goal: `threescale scale --window <title> --framegen 2` doubles the game's frame rate on the overlay with the
optical-flow interpolator, evenly paced.

## Design

- **Frames live on the GPU.** Each captured frame is uploaded once into one of two reused buffers
  (`Gpu::upload_into`). These hold the previous and the newest frame. All shaders now read frames from UAV slots
  (`MAX_BUFFERS` 4 → 6), so flow output feeds the scaler directly. The only CPU round trip left is capture (PR 3 debt).
- **`framegen::gpu_flow::Flow`** runs the flow pipeline on the caller's `Gpu`. It caches the pyramid and field
  buffers per frame size. `GpuFlow` (the bench `Interpolator`) is now a thin wrapper around it.
- **Copy transitions** (`Finish`) only transition a buffer from UNORDERED_ACCESS when a dispatch in the same
  submission wrote it. Otherwise the buffer is still in COMMON, and the copy promotes it implicitly.
- **Pacing** (`pacing::Pacer`, host-tested). When frame N arrives:
  1. Generate the midpoint of N-1 and N, and present it at once.
  2. Wait half the smoothed source interval, then present N.

  The output runs at twice the source rate, evenly spaced, for about half a source frame of extra latency.
- **When not to generate:**
  - before the rate is known;
  - across a hitch (a gap more than 2.5 times the average, such as a pause or a load screen; the hitch also does
    not skew the average);
  - when half an interval is shorter than a display refresh (`DwmGetCompositionTimingInfo`), because the display
    could not show the extra frame;
  - on a frame-size change, which also resets the pacer.
- **Report.** On exit, `threescale scale` prints:
  - capture-to-present latency of real frames (p50/p95/max);
  - output fps;
  - how many presents were generated;
  - frame-time p50/p95/p99.

## Tests

- Pacer (host): learns the rate, does not generate before it knows the rate or on a source too fast for the
  display, skips hitches and keeps its average through them, ignores repeated timestamps; frame-time percentiles.
- WARP: `live_path_scales_the_generated_frame_without_leaving_the_gpu` runs upload → `Flow` (twice, to reuse the
  scratch buffers) → FSR at 1:1 into a pitched target. The result must match the CPU flow reference above 45 dB.
  The size is 100x60 (not a multiple of 8).
- `uploaded_buffers_read_back_unchanged`, plus a readback of a buffer no dispatch wrote, which exercises the
  implicit-promotion path.
- The existing GPU-vs-CPU flow test, the scaler tests and the overlay end-to-end test cover the shader binding changes.

## Not in this PR

- Real-hardware numbers: fps, frame-time spread and added latency on a real GPU and game. These need a run on a
  Windows PC with a game.
- x3/x4, and generating while the source runs faster than half the refresh rate (that needs tearing or a VRR present).
- Moving capture to a shared GPU texture.

## Interrogate review

3 adversaries (2 Sonnet, 1 Opus). B found nothing in the shader bindings, the `Flow` refactor or `refresh_period`. C found nothing in D3D12 state handling.

| Finding | Found by | Proof | Fix |
| --- | --- | --- | --- |
| 30 fps on 60 Hz sat exactly on the `interval/2 >= refresh` boundary, so generation ran on 0–50% of frames depending on DWM rounding and jitter | A, C | probes: 0 of 580 (refresh 166667, no jitter), 275–297 with jitter | 10% tolerance; C's probe now gives 580 of 580 in every row |
| A lasting rate drop to below 40% of the old rate was treated as a hitch forever, so generation never resumed | A, C | 100→30 fps on 144 Hz: 0 of 1000 generated | 3 consecutive anomalies that agree are adopted as the new rate (either direction); now 997 of 1000 |
| The first gap set the rate unchecked: a 1 ms burst disabled generation, and an idle second caused waits of 450 ms | A, C | probes: 0 of 300 generated; waits 451 → 37 ms | warm-up: the rate is the median of the first 5 gaps, with no generation until then; waits are now 16.7 ms from the first generated frame |
| The loop blocks: the real frame went out one scale time after its target, which made the gaps alternate, and work longer than half an interval dropped source frames and stretched the interval estimate | C (host model of the loop) | model: gaps of 17.67/15.73 ms; a heavy 60→120 case gave 91.6 fps with 140 dropped frames | the real frame is rendered before the wait, so only the flip is paced (3 back buffers); the pacer measures generate+render cost and only generates when it fits 75% of half an interval, re-measuring every 120 skipped frames |

Still open: overlapping GPU work with the wait (asynchronous submission) would let x2 run when the work is longer than half an interval. That is perf work for after real-hardware numbers exist.
