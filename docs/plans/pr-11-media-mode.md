# PR 11: Media mode (smooth video at the display's refresh rate)

## Problem

x2 frame generation is built for games. It cuts the gap between real frames and accepts whatever output rate
results, twice the source. Video needs something different:

- **The output rate does not fit the display.** 24 fps film becomes 48 fps on a 60 Hz display, so frames are
  still shown for 1 or 2 refreshes in an uneven pattern, and the judder stays.
- **The capture times carry the display's cadence, not the film's.** A player shows 24 fps on 60 Hz in a 3:2
  pattern, so captured frames arrive 50, 33, 50, 33 ms apart. Pacing to those times reproduces the judder.
- **Latency matters less and pacing matters more.** Video can wait a few frames, but it must not stutter.

## Change

`threescale scale --window <title> --framegen media` shows a frame on every display refresh, each one taken at
the right moment of the film.

1. **Content clock (`engine::media::ContentClock`, host-tested).** It gives each captured frame a *content time*
   that lies on a straight line, without the display cadence.
   - **Warm-up:** the first 8 gaps. The period is their mean after dropping gaps above 2.5 times their median
     (a pause). A 3:2 cadence has a median of 2 or 3 refreshes, but its mean is the film rate. The 9 frames are
     numbered consecutively if that fits a line within half a period, else by rounded gaps (a drop in warm-up).
   - **Index:** each frame gets `round((t - a) / p)` against the current line `a + p * index`. The index is at
     least the last one plus 1, so a frame the player dropped skips an index. A frame within half a refresh
     (plus 10% of a period) of the next index's place is the next frame, not a drop: at 50 fps on 60 Hz, vblank
     snapping moves frames by most of a period.
   - **Fit:** with 24 or more points, a least-squares line through the last 120 `(index, time)` points.
     Before that, the warm-up period is kept and only the phase is fitted.
   - The content time is fixed when the frame is admitted, and it is always at least half a period after the
     previous one. Later refits never move a frame that is already held.
   - **Restart, keeping the period:** after a gap over 4 periods or 250 ms (pause, seek or buffering). The next
     frame starts a new line at once, with no warm-up.
   - **Full restart (warm-up again):** after 3 frames in a row more than half a period off the line, which
     means the rate changed or the index slipped, and after a frame-size change.
   - Each restart starts a new *generation*. Frames are never blended across generations.
2. **Timeline (`engine::media::Timeline`, host-tested).** It holds up to 8 frames in GPU slots, with their
   generation, index and content time.
   - **Slots:** an incoming frame takes a free slot, or else the slot of the oldest held frame. At the largest
     delay, a 30 fps source on 60 Hz needs 7 slots.
   - **Picking a frame:** for the display time `v` of the frame being queued, the content time is
     `T = v - delay`, never less than the previous `T`. The timeline returns one of:
     - `Blend { previous, next, t, pair }` when two held frames bracket `T`;
     - `Hold(newest)` during warm-up, when the source is not slower than the display (period under 1.05
       refreshes, so there is nothing to add), or when `T` is past the newest frame (a pause, or a late frame);
     - `Hold(oldest)` when `T` is before every held frame.
   - **Delay:** it starts at one period plus three refreshes or 30 ms, whichever is longer. When a frame
     arrives after `T` has already passed the frame before it, the blend it was needed for was shown as a hold:
     the frame was late. The delay then grows by the shortfall plus half a refresh, up to five refreshes past
     the start. Lateness is judged at arrival, so a pause does not grow the delay, and frames held up together
     count once. After 30 s with no late frame the delay eases back towards the start by 0.5% of a refresh per
     refresh, too little to see. Each late frame after easing doubles the quiet time needed, up to 8 minutes.
     The app prints the delay each time it changes, so the user can set the same audio delay in the player.
   - **After a pause or seek,** the last frame before it stays on screen until the new generation's first
     frame is due.
3. **Display clock (`engine::media::DisplayClock`, host-tested).** Media mode opens the overlay with a
   frame-latency waitable swap chain and a maximum frame latency of 1. The x2 path does not change.
   - Each refresh, the loop waits on the swap chain, so it runs at the display's rate with one frame queued.
   - The vblank of the next present is predicted from DXGI frame statistics: the last displayed present and its
     vblank time, plus the presents in between times the measured refresh period. The period is measured from
     vblank times over at least 120 refreshes, so a 59.94 Hz display is not treated as 60.
   - Display times always increase. When there are no statistics, or the prediction is less than half a refresh
     from now, the display time is now plus one refresh.
4. **Flow once per source pair.** `Flow::interpolate` is split into `Flow::estimate(previous, next, key)`, which
   runs the pyramid, matching and median (the expensive part), and `Flow::warp(previous, next, t, output, key)`.
   `warp` refuses a key other than the one last estimated, so a stale flow is an error, not a wrong frame.
   `interpolate` stays as one submission. At 24 fps on 60 Hz, flow runs 24 times a second, not 60.
5. **Cost control.** A refresh that starts a new pair does upload, estimate, warp and render. That time, from the
   end of the swap-chain wait, goes to the existing `FlowScale` with 75% of a refresh as the budget, so the flow
   shrinks on a slow GPU just as in x2.
   - If the flow is at its smallest and still over budget 10 times in a row, blending stops for 600 refreshes.
     Instead, the held frame nearest `T` is shown, which is ordinary pulldown, and the cost is then measured
     again.
6. **Demo source.** `threescale demo [--fps 24] [--size 640x360]` opens a window that draws moving bars and a
   binary frame counter at an exact frame rate with GDI. Anyone can try media mode without a video, and CI uses
   it as the source.
7. **Report.** At exit the app prints:
   - output fps and frame times from DXGI;
   - how many refreshes were blended or held, and how many frames were late;
   - how many pairs stopped blending for cost;
   - the fitted source rate and the restarts;
   - the final video delay.

## Not in this PR

- The GUI, which comes next and will offer media mode as a preset.
- DRM-protected video (Netflix, Disney+ and others in a browser) captures as black. A capture-based tool can't
  avoid that. Local players and most web video work.
- The user's audio delay is not changed. The app prints the delay for the user to set.
- Variable-rate sources (games) restart the fit often and mostly hold. x2 stays the mode for games.
- An index slip, where a player shows a frame more than half a period late without dropping it, costs a full
  restart (about 8 held frames). If real players do this often, the next step is to re-sync the index offset
  instead.

## Tests

- **Host, `ContentClock`:**
  - 24, 23.976, 25 and 30 fps on 60 and 144 Hz vblanks: content times are within 1 ms of the truth once fitted;
  - dropped frames skip an index;
  - a pause restarts with the period kept;
  - 24 → 30 fps restarts fully;
  - one outlier gap in warm-up is ignored;
  - duplicate timestamps are ignored.
- **Host, `Timeline`** (simulated 24 fps on 60 Hz and 30 fps on 60 Hz, with capture lag):
  - `T` steps by exactly one refresh once the delay settles;
  - no late frames after the first adjustment;
  - `Hold` when the source is as fast as the display;
  - a pause grows no delay;
  - 30 fps at the largest delay still finds its bracketing frames in 8 slots;
  - no blend across a generation.
- **Host, `DisplayClock`:** a 59.94 Hz display with a nominal 60 Hz period gives display times that match the
  real vblanks within 0.1 ms after warm-up; without statistics, times still increase.
- **WARP:**
  - estimate and then warp at several `t` is bit-identical to interpolate at the same `t`;
  - warp with a stale key is refused.
- **CI:** run `threescale demo --fps 24` with
  `threescale scale --window "ThreeScale demo" --framegen media --seconds 8 --warp --scaler bilinear`. The step
  fails unless the report shows blended refreshes. A CI VM's display timing is not a real monitor's, so evenness
  is asserted in the host simulations, not here.

## Interrogate (3 adversaries: A and B on Sonnet, C on Opus)

C built a host model of the whole loop: a player on 60 and 144 Hz, capture lag with jitter, the paced swap
chain, missed vblanks, lagging statistics, pauses, repeats, drops and a resize.

| # | Finding | Found by | Verified | Fix |
|---|---|---|---|---|
| 1 | After a flow-scale change, the same pair skipped `estimate` (the key still matched) and `warp` failed, ending the run. | B | Yes, by reading the code: `warp_refuses_a_flow_it_does_not_hold` already showed the state. | `set_divisor` drops the estimate on a real change, and `estimated()` checks the divisor. The test now covers it. |
| 2 | Lateness was counted only when `T` passed the late frame itself. The real case is `T` passing the frame before it, which holds and then jumps. With 1 to 4 refreshes of capture lag, only 30% of steps were even and the delay never grew. | C | Yes (C's model: 0 late, 713 bad holds in 30 s) | Late is judged against the previous frame. Frames held up together count once. The start delay is at least 30 ms. `a_jittery_capture_grows_the_delay_until_steps_are_even` covers 24 and 30 fps on 60 and 144 Hz. |
| 3 | 48 and 50 fps on 60 Hz: the warm-up dropped every 2-refresh gap as an outlier and locked the period to one refresh, so media mode never blended. | A | Yes (A's probe: period -16.7% and -20%) | Outliers are only gaps above 2.5x the median. Warm-up numbers frames consecutively when that fits. Snapping within half a refresh counts as the next frame. 48 and 50 fps on 60 Hz and 50 fps on 144 Hz were added to the content-clock test. |
| 4 | The delay only grew, so one hiccup stayed for the whole session, and `clear()` kept it. | A | Yes (A's probe: 21 → 52 ms for 110 s) | Slow easing after 30 quiet seconds, with doubling back-off, and `clear()` starts over. `the_delay_eases_back_after_one_hiccup` covers it. |
| 5 | The waitable object was waited on even when the last pass presented nothing, so each such pass stalled 100 ms. | B | Yes, from the documented semantics. | Wait only after a present. |
| 6 | After a pause, the new generation's first frame showed 37 ms early, then froze. | C | Yes (C's trace) | Keep the old generation's last frame until the new one is due. Test `after_a_pause_the_old_frame_stays_until_the_new_one_is_due`. |
| 7 | "Behind its audio" overstated what is measured. It is the delay media mode adds on top of the player's own picture. | C | Yes (C's model: reported delay matches the added latency within 0.1 ms) | The message now says media mode delays the picture by that much. |
| 8 | `DisplayClock` could never learn a display mode change. | A | Argued | Every 120 refreshes the loop rereads the compositor's period and starts a new clock on a change above 5%. |
| 9 | Ctrl+C killed the process before the report. | B | Yes | A console control handler stops the loop. |
| 10 | The CI step had no timeout. | B | Yes | `timeout-minutes: 5`. |

Also found in CI: the first run's demo measured 34.9 fps for a 24 fps source, because GDI drew straight to the
window and the compositor could capture half-drawn frames. The demo now draws off screen and copies once.

Held up under probing:
- every pause length from 100 ms to 2 s;
- slot eviction at the largest delay;
- generations;
- `u32` counter wrap;
- statistics that lag 3 refreshes;
- 59.94 Hz;
- missed vblanks;
- player drops and repeats;
- a resize.
