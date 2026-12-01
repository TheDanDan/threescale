# PR 4: overlay output and latency probe

Goal: show the captured window full screen without stealing input from the game.

## Design

- `engine::overlay::Overlay` is a `WS_POPUP` window with `WS_EX_LAYERED | WS_EX_TRANSPARENT |
  WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP`, alpha 255.
  `WM_NCHITTEST` answers `HTTRANSPARENT`, so clicks and keys go to the game underneath.
- It covers the monitor the target window is on, in physical pixels (per-monitor DPI aware v2).
- Present: a flip-discard swap chain (2 buffers, RGBA8) on the engine's D3D12 queue. A compute
  blit writes a 256-byte-pitched buffer, which is copied into the back buffer
  (`Finish::CopyToTexture` in `gpu.rs`), then `Present(1)`.
- Placement keeps the aspect ratio and letterboxes (`layout::fit`). The blit is nearest
  neighbour; PR 5 brings the real scalers.
- `threescale scale --window <title> [--seconds N]` runs capture → overlay and prints p50/p95/max
  capture-to-present latency. Both timestamps use the QPC clock in 100 ns units. This leaves out
  the vblank wait and scan-out; a hardware probe (photodiode or a high-speed camera) is out of scope.

## Perf debt, tracked for PR 6

- Every frame goes GPU → CPU (capture) → GPU (upload). PR 6 moves capture to a shared texture.
- Each submission waits for the GPU to go idle. Fine for one frame in flight; pacing needs better.

## Tests

- `presented_frames_reach_the_screen_letterboxed`: presents a 2x1 red/blue frame on a 256x256
  overlay and reads it back through Windows.Graphics.Capture, checking both halves and the bars.
- `the_overlay_does_not_take_mouse_clicks`: the styles are set and hit-testing is transparent.
- `layout` tests for fit and pitch run on every platform.
