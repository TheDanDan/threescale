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
