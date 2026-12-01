# PR 3: window capture

Goal: get frames out of a target window, with timestamps, without injecting into it.

## Design

- `engine::capture::WindowCapture` wraps Windows.Graphics.Capture on its own D3D11 device
  (hardware, falling back to WARP). Free-threaded frame pool, 2 buffers, BGRA8.
- Cursor capture and the yellow capture border are turned off: we draw the cursor ourselves
  at output resolution (PR 5), and the border would end up in the image.
- Each frame is copied to a staging texture and converted to RGBA8 on the CPU. This is the
  simplest correct path and costs a few ms at 1080p. **Perf debt:** PR 6 replaces it with a
  shared texture opened on the D3D12 device, so frames never leave the GPU.
- Resizing the window recreates the pool at the new content size.
- `find_windows(title)` lists visible top-level windows whose title contains a substring.
- `threescale capture --window <title> [--frames N] [--out DIR]` dumps PNGs plus
  `timestamps.csv` (system time and frame-to-frame delta), the debug tool for this stage.

## Tests

- `captures_what_a_window_paints_with_increasing_timestamps`: the test creates its own window,
  paints three solid colours in turn and requires each colour to reach the capture with
  strictly increasing timestamps. Runs in CI on windows-latest.

## Not in this PR

- Monitor capture, minimised windows, HDR formats, DPI-awareness of the overlay (PR 4).
