# PR 15: A window to run ThreeScale without the command line

## Problem

Everything runs from a terminal: find the window title, type the flags, press Ctrl+C to stop. Most people who want
a scaler or smooth video will not do that.

## Change

`threescale` with no arguments, or a double-click on `threescale.exe`, opens a small window. `threescale gui`
does the same from a terminal. The command-line subcommands stay as they are, and `threescale --warp` still
checks the device.

- **Layout:**
  - *Window to scale*: a list of windows, with a Refresh button.
  - *Mode*, one of three:
    - "Scale only";
    - "Games: frame generation x2";
    - "Video: smooth playback (media mode)". A note explains that video mode adds a little delay, and the log
      says how much, so the same audio delay can be set in the player.
  - *Scaler*: FSR (sharp), Bilinear, Integer or Nearest.
  - *Start/Stop*.
  - A log showing the last 200 lines the run prints. These are the same lines the command line prints.
- **Shortcut.** Ctrl+Shift+F11 starts or stops from any app, through a global hotkey (`MOD_NOREPEAT`) registered
  while the window is open, so a game in the foreground needs no Alt+Tab.
  - Ctrl+Alt is AltGr on many layouts, so it is avoided.
  - If another app holds the shortcut, the log says so.
  - The button and the shortcut share one `toggle`. A press while a run is stopping does nothing.
- **Mode presets.** They map to the existing options:
  - scale only is `--framegen 1`;
  - games is `--framegen 2` with the adaptive flow scale;
  - video is `--framegen media`.

  Nothing in the engine changes.
- **Sessions on a worker thread.** The scale and x2 loop moves out of `main.rs` into `app/src/session.rs`, as
  `run(session, stop: &AtomicBool, log: &mut dyn FnMut(String))`. Media mode's `run` takes the same
  arguments.
  - **Command line:** it passes a `println!` log and a stop flag set by its own Ctrl+C handler. The x2 path now
    also prints its report on Ctrl+C. The GUI and the command line never share a flag.
  - **GUI:** it runs the session on a thread. Log lines go over a channel, and `PostMessage` wakes the UI to
    show them.
  - **Worker:** it creates the overlay, the capture and the GPU device itself, and it pumps its own messages, as
    the command line does.
  - **Threads:** handles cross threads as `isize`, because `HWND` is not `Send`. The worker catches a panic and
    always reports that it finished, so the button cannot stay stuck.
- **Stopping and closing:**
  - Stop sets the flag. The worker ends its loop, prints the report and exits. The button is disabled until it
    has.
  - Closing the window during a run stops the run first, and closes once it has ended. The UI thread never
    blocks on the worker.
  - A run also ends on its own when the target window closes or an error occurs. The log shows the error, and
    the button returns to Start.
- **No console.** The binary keeps the console subsystem, so every command-line subcommand still prints. Started
  from Explorer, the process owns a console it does not need. If no other process shares it
  (`GetConsoleProcessList` returns 1), the GUI frees it, which may flash briefly. Started from a terminal, the
  console stays.
- **Look:**
  - `app/build.rs` embeds a Common Controls 6 manifest dependency as a binary-only link argument (MSVC), and the
    app calls `InitCommonControlsEx`, so the controls look native.
  - The process is made per-monitor DPI aware before the window exists. Controls are laid out in 96-DPI units
    scaled by `GetDpiForWindow`, and laid out again with a new font on `WM_DPICHANGED`. The font is the
    system's message font.
  - `IsDialogMessage` gives Tab and Enter.
- **Window list.** It shows visible, uncloaked, non-tool windows with a title, and none of ThreeScale's own.
  Each entry keeps the window's handle, and Start checks `IsWindow` again.
- **Choices remembered.** The mode and scaler are saved to `%APPDATA%\ThreeScale\settings.txt` as `key=value`
  lines, as a best effort through a temporary file and a rename. The window is not saved, because titles change.

## Host-tested logic (`app/src/gui_model.rs`, builds everywhere)

- Which windows to list:
  - no empty titles;
  - no tool, cloaked or own-process windows;
  - no "Program Manager";
  - sorted, and de-duplicated by handle.
- The settings file round-trips, and broken files fall back to the defaults.
- Every listed scaler parses.
- The log keeps the latest 200 lines.
- The blended count is read from media mode's report.

## CI

`threescale gui --smoke "ThreeScale demo" --seconds 8 --warp` runs the real window next to `threescale demo`.
A separate thread drives it by posting messages:
1. selects the demo window from the list;
2. picks Video with bilinear scaling, because the runner renders on the CPU;
3. presses Start, using the `WM_COMMAND` notification a click sends, because `BM_CLICK` can fail on an inactive
   window;
4. after 8 s, saves a screenshot of the GUI (`PrintWindow`) to `gui.png`;
5. presses Stop.

It exits 0 only if the log shows blended refreshes and the run ended without an error. CI uploads `gui.png`
as an artifact, as a best effort.

## Not in this PR

- A tray icon, start with Windows, or per-game profiles.
- FSR sharpness, the flow scale and the adapter in the window. The command line keeps them.
- An FPS counter in the overlay.

## Plan review (Sonnet)

Folded in above:
- keep the console subsystem;
- Ctrl+C handling belongs to the command line;
- worker panics are caught, and the window closes only after the run stops;
- a hotkey that is not AltGr, and one shared toggle;
- `InitCommonControlsEx`, the message font, `WM_DPICHANGED` and `IsDialogMessage`;
- cloaked and tool windows are filtered out;
- WARP in the smoke test, and `WM_COMMAND` rather than `BM_CLICK`.

Declined: a GUI crate. egui, iced and slint would each add a second GPU stack and a large dependency tree for
seven controls.
