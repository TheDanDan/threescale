# PR 16: Keep captured frames on the GPU

## Problem

Every captured frame makes a round trip through the CPU before the GPU can use it:

1. WGC hands us a D3D11 texture.
2. We copy it to a staging texture, map it, and wait for the GPU.
3. The CPU swizzles BGRA to RGBA, row by row, into a `Vec` (8 MB at 1080p, 33 MB at 4K).
4. `Gpu::upload_into` creates a fresh upload heap, command allocator and command list, copies the bytes in,
   and waits again.

At 1080p that is a few milliseconds per frame, and at 4K it is much more. It adds straight to latency (frame
arrival to present) and it eats into the x2 budget. The CPU also touches every pixel twice.

## Change

### The capture runs on the GPU's adapter

`WindowCapture::for_gpu(window, &Gpu)` creates the capture's D3D11 device on the same adapter as the D3D12
device. The adapter is found by LUID (`ID3D12Device::GetAdapterLuid` and `IDXGIFactory4::EnumAdapterByLuid`),
and the device is created with `D3D_DRIVER_TYPE_UNKNOWN`.

`WindowCapture::new` and `WindowCapture::monitor` keep the CPU path. The `capture` command and the tests use
them.

### A shared texture and a shared fence

The bridge between the two APIs has two parts:

- **The texture.** A D3D11 texture created with `SHARED | SHARED_NTHANDLE`, B8G8R8A8, at the content size. It is
  opened in D3D12 with `OpenSharedHandle`, and recreated when the content size changes.
- **The fence.** An `ID3D11Fence` created with `D3D11_FENCE_FLAG_SHARED` (this needs `ID3D11Device5`), and opened
  in D3D12 as an `ID3D12Fence`.

Both NT handles are closed once D3D12 has opened them.

Per frame, D3D11 does this:

1. `CopySubresourceRegion` from the WGC surface into the shared texture. Only the content box is copied, because
   the surface can be larger than the content.
2. `ID3D11DeviceContext4::Signal(fence, n)`, then `Flush`, so the signal reaches the GPU.

The frame's `n` is its sequence number.

Per load, D3D12 does this:

1. `queue.Wait(fence, n)`, so the queue starts only after D3D11's copy.
2. Barrier on the shared texture, COMMON to COPY_SOURCE.
3. `CopyTextureRegion` into a pitched staging buffer, with the row pitch aligned to 256 bytes. The staging buffer
   is promoted to COPY_DEST implicitly.
4. Barrier on the shared texture back to COMMON. Barrier on the staging buffer from COPY_DEST to UNORDERED_ACCESS.
5. Dispatch a new `common/unpack_bgra.hlsl` kernel. It reads the pitched BGRA staging buffer (u1) and writes the
   tight RGBA buffer the rest of the pipeline already uses (u0). It sets alpha to 255, exactly as the CPU path
   does.
6. Submit and wait, as every submission does now.

The kernel's constants are width, height and pitch in words. Its thread groups are 8x8.

### Lifetime of a frame

`next_frame` returns a `CapturedFrame` with `width`, `height`, `system_time`, `arrived`, and either a CPU image
or a reference to the shared texture with its sequence number.

- `frame.load_into(&mut gpu, &buffer)`:
  - **CPU frame:** it does `upload_into`.
  - **GPU frame:** it does the steps above.
  - **Stale frame:** it refuses if a newer frame has since been copied into the shared texture, if the texture was
    recreated, or if `gpu` is not the device the capture was made for.
- `frame.to_image()` returns RGBA pixels for either kind. A GPU frame is read back through D3D11 staging. It is
  slow, and only the tests and debugging use it.

The two APIs never touch the shared texture at the same time:

- D3D11 writes it only inside `next_frame`.
- D3D12 reads it only inside `load_into`, which waits for the GPU before it returns.

Both run on the caller's one thread, so the loops never overlap them.

### Reused command objects

The GPU load reuses one command allocator, command list and pitched staging buffer. They are kept in `Gpu`, and the
staging buffer grows when a frame needs more room. Every submission waits for the GPU, so resetting them before the
next use is safe.

`upload_into`, the CPU fallback, also stops creating a new upload heap for every call. It keeps one, and grows it
when needed.

### Fallback

`for_gpu` falls back to the CPU path when any GPU step fails:

- no adapter with that LUID;
- D3D11 device creation on it;
- `ID3D11Device5` or a shared fence;
- sharing the texture, or opening it in D3D12.

When it falls back, it uses today's device choice (hardware, else WARP). `capture.path()` says which path is in use
and why, and the run's first log lines print it, so a report shows "capture: on the GPU" or "capture: through the
CPU (reason)".

A failure during a run moves the capture to the CPU path for the rest of the run, and the log says so. That covers
a shared texture that cannot be recreated after a resize, and a GPU load that fails or times out: that frame is read
through D3D11 and uploaded instead (`WindowCapture::load`), so the run goes on. A load that times out first
releases the D3D12 queue by signalling the shared fence from the CPU, so later submissions do not hang behind it.

### Measured cost

Both loops (x2/scale and media) record how long each frame takes from arrival to the end of its load, including
the CPU path's readback. The end-of-run report prints it as "capture to GPU p50/p95". This is what the change
should shrink, and on real hardware it gives a number to compare.

### Force the old path

`THREESCALE_CPU_CAPTURE=1` keeps the CPU path, for the command line and the GUI alike, for comparing paths or
working around a driver that misbehaves.

## Tests

- **D3D12 only:** `unpack_bgra` runs on a known pitched buffer (13 pixels wide, rows 16 words apart) and every
  output byte is checked, alpha included.
- **Windows CI (WARP):**
  - Capture a test window painted with eight vertical stripes in distinct colours. The window width is odd, so the
    row pitch is not a multiple of 256 bytes.
  - Take one frame through `for_gpu`, assert that it is on the GPU path, `load_into` a buffer and read the buffer
    back. It must equal `to_image()` of the same frame byte for byte, and its centre stripe must have the
    expected colour.
  - Loading a frame after a newer one has arrived fails.
  - If WARP cannot share the fence or texture, the test fails with the reason, so we find out instead of
    silently testing the fallback.
- **The existing CI steps** (live x2 on the demo source, media mode, and the GUI smoke test) now run through
  `for_gpu`. Their reports show the path and the capture-to-GPU time.

## Risks

- **WARP sharing.** Sharing between WARP D3D11 and WARP D3D12 should work, but is unproven here. If it fails on
  CI, the GPU path cannot be checked there, and the plan becomes: keep the fallback, and mark the GPU path as
  needing a hardware check by Danny.
- **WGC on the WARP adapter.** On CI, WGC with a D3D11 device on the WARP adapter is a cross-adapter capture,
  because the display is on the Basic Render Driver. WGC is documented to accept any D3D11 device.
- **Implicit state.** COMMON promotion and decay rules for a shared texture. Explicit barriers avoid relying on
  them.

## Review (Sonnet), and what changed in the plan

| # | Finding | Decision |
|---|---------|----------|
| 1 | A frame cannot borrow the capture across `next_frame` | The frame owns an `Rc` of the bridge plus its sequence number; `Pixels` is an enum (CPU image or GPU). Loops size buffers from `width * height * 4`. |
| 2 | A sharing failure mid-run (resize) would end the run | The capture downgrades itself to the CPU path for good, logs why, and `path()` changes. A GPU frame whose load fails is read through D3D11 and uploaded, so no frame is lost; the first frame is the probe. |
| 3 | A fence value that is never signalled hangs the queue and `wait_idle` | One counter for the capture's life, never reset; the value is handed out only after `Signal` succeeded. The GPU load waits on the CPU with an event and a 2 s timeout and reports an error instead of hanging. |
| 4 | WARP JIT hazard with a second device | `SetMultithreadProtected(true)` on the D3D11 device. On WARP, `next_frame` waits for its own D3D11 copy before returning, so the two devices never run at once. The unpack kernel is built and run once when `for_gpu` starts. |
| 5, 6, 7 | Texture flags, copy box, footprint and pitch | Shared texture has `BIND_SHADER_RESOURCE`, no keyed mutex; copy box is `min(surface, content)`; footprint is B8G8R8A8 at the content width, pitch `align(w*4, 256)`; the kernel steps rows by `pitch / 4` words. Buffer state reliance is the one `record_and_wait` already documents. |
| 8 | Same-device and stale checks | Same device means the same `ID3D12Device` pointer. `to_image()` refuses a frame from a replaced texture. |
| 9 | Media mode drains several frames per tick | Documented: each frame is loaded before the next `next_frame`; an ignored frame is never loaded. A ring of textures is left for later. |
| 10 | A Rust swizzle test does not test the HLSL | A D3D12-only test runs `unpack_bgra` on a known pitched buffer with `pitch != w*4` and checks every pixel, alpha included. |
| 11 | Window width is not controlled | The test sizes the client area with `AdjustWindowRect`, then resizes the window mid-test to check recreation and the monotonic fence, and checks the stale-frame refusal. (A wrong-device test needs two adapters: D3D12 returns one device per adapter, so the check compares adapter LUIDs.) |
| 12 | Failing on WARP contradicts the risk section | CI sets `THREESCALE_EXPECT_GPU_CAPTURE=1`; with it set, the test fails unless the GPU path is in use. Without it (a developer machine), a fallback is allowed. |
| 13 | Multi-GPU laptops | Logged: the path line names the adapter. |
| 14 | Unpack pass costs memory traffic | Accepted; it replaces a CPU pass and an upload. |
| 15 | GUI has no escape hatch | `THREESCALE_CPU_CAPTURE=1` forces the CPU path for the GUI and the command line, instead of a `--cpu-capture` flag. |

## Interrogate

Three adversaries read the pushed change: A (Sonnet) on D3D11/D3D12 interop, B (Sonnet) on the API, loops, tests
and CI, and C (Opus) as the skeptic on real hardware.

| # | Who | Finding | Fix |
|---|-----|---------|-----|
| 1 | A, C | A load timeout leaves the queue waiting on the shared fence forever, so later submissions hang and the allocator is reset while in use | On timeout, signal the shared fence from the CPU to release the queue, then wait for the queue to drain before reporting |
| 2 | C | An event that timed out was closed while still registered with a fence, so a reused handle could be signalled | Close the event only once it has fired, in the GPU load and in the capture's CPU wait |
| 3 | C, B | The plan said a failed GPU load falls back to the CPU, but the loops ended the run | `WindowCapture::load` reads that frame through D3D11, uploads it, and moves the capture to the CPU path with a notice; both loops use it |
| 4 | A | A list left open by a recording error was reset, which D3D12 forbids | `command_list` closes the list before resetting it |
| 5 | B, C | D3D11 work on WARP ran outside the process-wide WARP turn | `copy_in` and `to_image` on WARP take `gpu::warp_turn()` |
| 6 | C, B | The wrong-device check compares device pointers, which are the same for every `Gpu` on an adapter, and the plan promised a test for it | Compare adapter LUIDs; the plan says why there is no test |
| 7 | A | The probe's 7-pixel width always had a 256-byte pitch | The probe copies 70x3 out of 80x4, a 512-byte pitch |
| 8 | B | The resize step could take a frame from before the repaint | `frame_at_least` waits for a frame with all eight stripes at mid-height |
| 9 | B | The CI cost step did not check which path each run used | It requires "on the GPU" for the default run and the CPU path for `THREESCALE_CPU_CAPTURE=1` |
| 10 | B | After a mid-run fallback, the cost report mixed both paths | The loops clear the samples when the path changes |
| 11 | B | `THREESCALE_EXPECT_GPU_CAPTURE=0` counted as set | Only `1` counts |
| 12 | B | A panicking test leaked its window | The window is destroyed by a drop guard |

Not changed:

- **Ignored frames in media mode still pay for the D3D11 copy (B).** It costs one copy and a signal, and skipping it
  would need the decision before the copy.
- **The probe never tests a full-size texture (C).** A large texture that fails to share now falls back mid-run
  (finding 3) instead of ending the run.
- **An event per frame (C).** This is a small cost.
- **Buffer state decay after an explicit transition (B).** Buffers always decay to COMMON when
  `ExecuteCommandLists` completes; `record_and_wait` already relies on this.
