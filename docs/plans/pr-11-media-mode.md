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
   - **Warm-up:** the first 8 gaps. The period is their mean after dropping gaps above 1.6 times their median.
     A 3:2 cadence has a median of 2 or 3 refreshes, but its mean is the film rate.
   - **Index:** each frame gets `round((t - a) / p)` against the current line `a + p * index`. The index is at
     least the last one plus 1, so a frame the player dropped skips an index.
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
   - **Delay:** it starts at one period plus three refreshes. When a frame arrives whose content time is not
     after a `T` already shown, that frame was late. The delay then grows by the shortfall plus half a refresh,
     up to one period plus eight refreshes. Lateness is judged at arrival, so a pause does not grow the delay.
     The delay never shrinks within a run. The video then runs this far behind its audio. The app prints the
     delay each time it changes, so the user can set the same audio delay in the player.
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
