# PR 10: Choose the flow scale from measured cost

## Problem

On the RX 6600, the live x2 test used a 1266x713 source at 50 fps, which gives a 7.5 ms budget per generated frame. `auto_divisor` picked 1/2 from the size alone. At 1/2 the flow takes 5.9 ms and the renders 3 ms, which is over budget, so the pacer turned x2 off: only 9 frames were generated. At 1/4, x2 ran at 93.8 fps. Size alone can't predict the cost on an unknown GPU.

## Change

`engine::flow_scale::FlowScale` is a host-testable controller fed each generated frame's measured work and the pacer's budget (`Pacer::work_budget`).

- **Over budget:** it moves one step smaller (divisor + 1) right away. The work sample is not given to the pacer, and the pacer forgets its old cost (`Pacer::forget_work`). Without that, the pacer would stop generating and nothing more would be measured.
- **Under half the budget for 60 generated frames in a row:** it moves one step larger, unless that size was too slow recently. "Recently" means within 600 generated frames, and only while the budget hasn't grown by 25% (a source fps drop makes the budget grow).
- **Warm-up frames:** the first frame after a start or a change is a warm-up, because it reallocates scratch buffers and may compile pipelines. It is not judged and not recorded.
- **Fixed scale:** `--flow-scale N` fixes the scale. Without it, the app starts at `auto_divisor(size)` and adapts. Every change is printed, and the end-of-run stage timings are for the final scale.

## Tests

The controller is tested against a cost model taken from the RX 6600 numbers (flow cost scales with area, plus the renders). It settles on 1/3, the largest flow that fits. It also covers:
- growing back when there is room;
- recovering from a single spike;
- an earlier retry when the budget grows;
- fixed mode;
- staying put at the largest divisor;
- warm-up handling.
