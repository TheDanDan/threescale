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

## Interrogate review (covers #5, #6 and this PR)

3 adversaries (2 Sonnet, 1 Opus) over `1b8c88a..overlay`. #5 and #6 had merged before this pass. Their fixes land here.

Verified and fixed:

| Finding | Found by | Proof | Fix |
| --- | --- | --- | --- |
| `flow-gpu` was never registered, so `fgbench --only flow-gpu` scored nothing, and an unknown `--only` name was silently ignored | A, C | `fgbench run … --only flow-gpu` → `no clip could be scored`; `--only flow-cpu,flwo-cpu` dropped the typo | registered on Windows; unknown names are an error (`an_unknown_only_name_is_an_error`) |
| `threescale capture --frames 0` panicked on `last().unwrap()` | B, C | transliterated tail panics | `--frames` must be at least 1 |
| `flow-gpu` failed on 0-sized frames, where the CPU returns an empty frame (buffers are at least 4 bytes) | C | readback arithmetic test: `0x0 RGBA needs 0 bytes, got 4` | early return (`empty_frames_give_an_empty_frame_like_the_cpu`) |
| `--window Notepad` could never pick "Notepad" when "Notepad++" was open | C | repro printed `3 windows match` | exact title wins (`an_exact_title_wins_over_longer_titles_containing_it`) |
| `layout::fit` returned a 0-pixel rect for extreme aspect ratios | B | `fit((10000,1),(1920,1080))` → height 0 | at least 1 pixel each way |

Dropped: B's "output buffer left in COPY_SOURCE" (it could not be run, because the debug layer is not on the CI runner). D3D12 buffers decay to COMMON when a submission finishes, and they are implicitly promoted to UNORDERED_ACCESS on the next dispatch, so the next frame's UAV→COPY_SOURCE transition is valid. C checked the same path and agreed. The overlay test, which presents repeatedly on WARP, also exercises it.

Also found in CI: Windows.Graphics.Capture refuses to capture the click-through overlay window (`0x80070057`). The end-to-end test now captures the monitor (`WindowCapture::monitor`) and reads the overlay's area, which is what the user sees anyway.
