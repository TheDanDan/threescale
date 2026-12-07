# PR 12: A window to run ThreeScale without the command line

## Problem

Everything runs from a terminal: find the window title, type the flags, press Ctrl+C to stop. Most people who want
a scaler or smooth video will not do that.

## Change

`threescale` with no arguments opens a small window. The command-line subcommands stay exactly as they are,
and `threescale --warp` still checks the device.

- **Layout.** The controls are, in order:
  - *Window*: a list of visible top-level windows by title, with a Refresh button. ThreeScale's own windows
    are left out.
  - *Mode*, three choices:
    - "Scale only";
    - "Games: frame generation x2" (lowest latency);
    - "Video: smooth playback (media mode)", with one line underneath: "Adds a little delay; the app shows how
      much, so you can match your player's audio delay."
  - *Scaler*: FSR (sharp), Bilinear, Integer, Nearest.
  - A *Start/Stop* button.
  - A status area that shows the latest lines of the run log. These are the same lines the command line
    prints, including the video delay to set in the player.
- **Shortcut.** Ctrl+Alt+S starts or stops from anywhere, through a global hotkey registered while the window is
  open. A game in the foreground then needs no Alt+Tab.
- **Mode presets.** Each mode maps to existing options: scale only is `--framegen 1`, games is
  `--framegen 2 --flow-scale auto`, video is `--framegen media`. Nothing in the engine changes.
- **Sessions on a worker thread.** The x2/scale loop moves out of `main.rs` into `app/src/session.rs`. That
  module defines:
  - `Session { window, mode, scaler, flow_divisor, seconds, adapter }`;
  - `run(session, stop: &AtomicBool, log: &mut dyn FnMut(String))`.

  Media mode's `run` gets the same `stop` and `log` parameters. The command line passes a `println!` log and a
  stop flag set by Ctrl+C, so the x2 path now also prints its report on Ctrl+C. The GUI runs the session on a
  thread. Log lines go over a channel, and `PostMessage` wakes the UI to show them. The worker creates the
  overlay, the capture and the GPU device itself, and it pumps its own messages, as the CLI does. Stop sets
  the flag, and the worker ends its loop, prints the report and exits. The button stays disabled until the
  worker finishes.
- **The run ends on its own** when the target window closes or an error occurs. The status shows the error text,
  and the button returns to Start.
- **No console.** Started from Explorer, the process owns a console window it does not need. If no other process
  shares the console (`GetConsoleProcessList` returns 1), the GUI frees it. Started from a terminal, the console
  stays and the log also goes there.
- **Look.** The app embeds a Common Controls v6 manifest dependency (a link argument in `app/build.rs`, MSVC only),
  so the controls look native. The window is per-monitor DPI aware, and it lays out in units scaled by
  `GetDpiForWindow`.
- **Choices remembered.** The mode and scaler are saved to `%APPDATA%\ThreeScale\settings.txt`, one `key=value`
  per line, and loaded at start. The window choice is not saved, because titles change.

## Host-tested logic (`app/src/gui_model.rs`, builds everywhere)

- Which windows to list: no empty titles, none of ThreeScale's own windows (the overlay, the GUI, the demo is
  allowed), sorted, de-duplicated by handle.
- The mapping from mode to session options. The settings file parse and print round-trip, and unknown or broken
  lines fall back to the defaults.
- The status area keeps the last 200 lines.

## CI

`threescale gui --smoke "ThreeScale demo"` runs the real GUI on the runner, next to `threescale demo`. It:
1. builds the window;
2. checks that the demo window is in the list and selects it;
3. picks Video, presses Start through the button's own message, waits 8 s, and presses Stop;
4. saves a screenshot of the GUI (PrintWindow) to `gui.png`;
5. exits 0 only if the log shows blended refreshes and the worker ended cleanly.

CI uploads `gui.png` as an artifact, so the layout can be seen without a Windows PC.

## Not in this PR

- A tray icon, start with Windows, or per-game profiles.
- FSR sharpness, flow scale and adapter choices in the window (the command line keeps them).
- An in-overlay FPS counter.
