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

## Interrogate (3 adversaries: A and B on Sonnet, C on Opus)

| # | Finding | Found by | Verified | Fix |
|---|---|---|---|---|
| 1 | After a resize the pacer kept the old size's over-budget cost, so x2 stayed off for about 120 source frames at the new size. | A, B, C | Yes (host ports of the loop: 115–125 frames) | The size change calls `pacer.forget_work()` next to `flow_scale.restart()`. |
| 2 | When the source sped up and the budget shrank, the pacer refused for cost, so the controller got no samples and x2 stopped for 120 frames. | C | Yes (30→60 fps: 120 frames off) | Added `Pacer::work_over_budget` and `FlowScale::on_skipped_for_cost`. The loop now shrinks the flow as soon as the pacer rejects the cost. Test `a_faster_source_shrinks_the_flow_without_stopping_x2` simulates pacer plus controller. It fails with 119 frames off without the hook and passes with it. |
| 3 | The printed stage timings included the frame that triggered a change, the warm-up frames, and samples from before a resize. | A, B, C | Yes | Timings are recorded only on `Step::Keep`, and cleared on every change and resize. |
| 4 | After one spike, it stayed at the smaller flow for 659 frames, longer than the 600-frame retry window. The room counter only started once the window ended. | C | Yes | The room counter runs during the window, so the larger flow is tried as soon as the window ends. Test `a_spike_is_undone_as_soon_as_the_retry_window_ends`. |
| 5 | `FlowScale::new(_, u32::MAX, _)` tried to allocate about 100 GB and aborted. | A, C | Yes | `max` is clamped to 16. Test `any_largest_divisor_is_accepted`. |
