# PR 7: a faster GPU block matcher

## Why

On Danny's RX 6600, `flow-gpu` took about 47 ms per 960x540 frame. Live x2 at 30 fps needs it under about 16 ms
(the pacer's work budget), so in the live tests on Ori and on a video, generation stayed off: 5 frames generated
out of about 605.

## Cause

The matcher ran one thread per 8x8 block. Each thread costed every candidate itself, reading every pixel from
global memory:
- 1 + 81 + 289 candidates;
- 64 pixels each;
- both directions, at every level.

At 960x540 that is only 8160 threads, each doing about 24k reads and about 24k dependent adds.

## Change

Now there is one thread group of 64 threads per block (`shaders/framegen/flow_match.hlsl`):
- **Shared copies.** The block, the 18x18 window around the guess and the 26x26 window around zero are copied
  into groupshared memory once.
- **Candidates.** The 64 threads take the candidates in turn. Each candidate's cost is summed in the same order
  as `flow.rs`, so every cost is the same float as before.
- **Reduction.** The winner is reduced by (cost, position in the reference's search order). That reproduces the
  sequential "first strictly lower cost wins" rule exactly, including zero winning ties.
- **Sub-pixel.** Four threads fit the sub-pixel parabolas.

The output is meant to be bit-identical to the old kernel. `gpu_matches_the_cpu_reference_on_warp` and the live-path
test hold it to the CPU reference.

CI's bench step now also runs `flow-gpu`, so its WARP timing shows up in every run.

## Verification

- CI on WARP: the existing GPU-vs-CPU flow tests.
- Real hardware: rerun `fgbench run corpus --only blend,flow-cpu,flow-gpu` on the RX 6600. The goal is under
  16 ms at 960x540.
