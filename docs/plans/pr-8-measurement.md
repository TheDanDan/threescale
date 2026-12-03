# PR 8: trustworthy measurements and the parallel-test crash

Follow-up to the first test on real hardware (RX 6600, 2560x1080 at 100 Hz).

## Problems

1. **Negative latency.** `capture to present` was measured from `Direct3D11CaptureFrame::SystemRelativeTime`, which is when the compositor produced the frame. That time can be ahead of the moment the frame reaches us, so latency came out at about -1.5 ms.
2. **Frame times that disagree with fps.** Frame times came from the timestamps of our Present calls. Those say when we handed a frame over, not when the display showed it.
3. **Parallel test crash.** GPU tests on many threads crashed now and then with `STATUS_ACCESS_VIOLATION`.

## Changes

- `CapturedFrame::arrived` is stamped on the capture clock right after `TryGetNextFrame`. Latency is now measured from frame arrival to the Present call. `system_time` stays and is still used for pacing, because it is steady.
- `Overlay::last_displayed` reads DXGI frame statistics: `PresentCount` and `SyncQPCTime`, converted with `qpc_to_100ns`. The app samples it after each flip. `pacing::displayed_frame_times` turns the samples into fps and percentiles, and spreads a gap evenly over the presents it covers. If there are no statistics, the app falls back to present-call frame times and labels them as such.
- **Crash root cause.** I caught a crash under cdb in CI (`engine/tests/stress.rs`, `fsr_scaling`). The faulting thread was inside `d3d10warp!ShaderJIT` / `JITRenderContext::CompileShaderInternal`, called from our `ExecuteCommandLists`. Other threads were compiling the same pipeline at the same moment.
  - WARP compiles shaders lazily at the first dispatch, and every `Gpu` on WARP shares the process's single WARP device. `D3D12CreateDevice` returns the same device for the same adapter.
  - Its JIT is not safe when several queues compile at once. Fix: `Gpu` takes a process-wide mutex around `ExecuteCommandLists` and the fence wait, but only when the adapter is a software adapter. Hardware is not serialized.
- **Verification.** Before the fix, `cargo test --release -p engine --lib -- --test-threads=16` crashed in about a third of runs. After it there were 0 crashes in 12 runs, and 0 in 30 stress runs (6 scenarios × 5).
- **CI.** CI now runs each stress scenario five times.

## Out of scope

- Live x2 frame generation still doesn't fit its budget on real hardware (it generated 9 of 1012 frames). Next PR: GPU timers per stage and computing the flow at a reduced resolution.

## Interrogate (3 adversaries: A and B on Sonnet, C on Opus)

| # | Finding | Found by | Verified | Fix |
|---|---|---|---|---|
| 1 | In `displayed_frame_times`, a sample with a time earlier than the one before it stayed in place as the baseline for the next gap. One bad sample in ten produced 48–84 fps with a 25–50 ms p95, even though the display was running steadily at 60 or 100 Hz. | A, B, C (all three) | Yes. Each adversary ran a host repro. | A sample whose count or time does not move forward is dropped, and the next gap is measured from the last good sample. A jump of more than 1000 presents rebases without counting. Test: `a_sample_that_goes_back_in_time_is_dropped`, which also covers a count going backwards and u32 wraparound. |

Checked and found no problem:
- The WARP lock covers every `ExecuteCommandLists` call and is not nested. It is skipped on hardware and survives poisoning.
- Latency can't be negative, because both ends of the measurement come from `now_100ns`.
- The CI stress step runs all six scenarios and fails the build on any failure.

Not proven, so not acted on:
- Frames queued in the capture pool would understate latency.
- `Present` on the WARP queue runs outside the lock.
