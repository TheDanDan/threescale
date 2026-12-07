# PR 17: A clearer, better-looking app window

## Problem

The window from PR 15 works but reads like a 1998 dialog, and its state is hard to follow:

- The only status is a raw log, the biggest thing in the window. Errors, "No window selected" and the shortcut
  warning are buried in it, and it is not keyboard-reachable (no tab stop), so screen readers cannot get to them.
- Nothing is selected at startup and Start is enabled anyway. When the shortcut is taken the log says "Start stays
  off", but Start stays enabled.
- The mode names carry command-line jargon ("x2", "(media mode)"). The video note always shows, even for games.
- Plain white system colours, unlabelled radio buttons, no focus on open, no access keys.

Two reviews shaped this plan: a UI/UX critique and a visual design proposal, each guided by design skills from
GitHub (Anthropic's `frontend-design` and `ui-ux-pro-max`), used as guidance only.

## Change

### Look

- **Follows the system theme.** `AppsUseLightTheme` under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize` picks dark or light (missing value: light,
  as Windows does). `WM_SETTINGCHANGE` with `"ImmersiveColorSet"` re-reads it. The title bar follows with
  `DWMWA_USE_IMMERSIVE_DARK_MODE`. In dark mode the combos, edit and scrollbars get `SetWindowTheme`
  (`DarkMode_CFD`, `DarkMode_Explorer`); if Windows ignores that, they stay light and still work.
- **High contrast wins.** With `SPI_GETHIGHCONTRAST` on, every token maps to a system colour (`COLOR_WINDOW`,
  `COLOR_WINDOWTEXT`, `COLOR_HIGHLIGHT`, `COLOR_GRAYTEXT`), and `WM_SYSCOLORCHANGE` re-reads them.
- **Tokens** (dark / light), every text pair at least 4.5:1:

  | Token | Dark | Light |
  |---|---|---|
  | `bg` | #1C1F26 | #F6F7F9 |
  | `surface` (cards) | #262A33 | #FFFFFF |
  | `line` (borders only) | #3B414D | #C4CAD3 |
  | `text` | #E9ECF1 | #1A1C20 |
  | `muted` | #A4ACB9 | #5B6270 |
  | `accent` (amber) | #F0B443 | #8A5A00 |
  | `error` | #FF8A80 | #B42318 |

  Amber points at the CRT and retro-scaling world, and stays clear of Windows-blue focus visuals. It is the only
  strong colour, used for the selected mode and the run bar.
- **Type** is the system message font (Segoe UI), at three sizes derived from it: body (the message font), card
  titles and labels in semibold, and the run bar at 14 pt semibold. The run bar draws its Play triangle and Stop
  square with GDI, so no icon font is needed.
- **Spacing** on a 4 px grid with 20 px margins. Radius 6 on cards and 8 on the run bar. No gradients, shadows or
  animation. Painting goes through a memory DC, and the window gets `WS_CLIPCHILDREN`, so nothing flickers.

### Layout (480 wide at 96 DPI)

```
 Window to scale
 [ Choose a window...                  v][ Refresh ]
 Mode
 +----------------------------------------------+
 | o Scale only                                 |
 |   Sharper picture, no frames added           |
 +----------------------------------------------+
 #==============================================#   amber 2 px: selected
 # * Games                                      #
 #   Doubles the frame rate with new frames     #
 #==============================================#
 +----------------------------------------------+
 | o Video                                      |
 |   Smooth playback. Adds a short delay        |
 +----------------------------------------------+
 Scaler [ FSR: sharp, for most games      v]
 ################################################
 #  > Start                1280x720 to 2560x1440 #   run bar
 ################################################
 Or press Ctrl+Shift+F11 in any app, and again to stop.
 * Ready                                Show log
 (log, 156 tall, only when shown)
```

- **Mode cards** stay `BS_AUTORADIOBUTTON`s, painted through `NM_CUSTOMDRAW` (`CDRF_SKIPDEFAULT`), so arrow
  keys, `WS_GROUP` and the radio role still work. Selected: 2 px amber border and a filled dot. Focus: a dotted
  rectangle inset 4 px, shown per the system's keyboard-cue state. Hover (`CDIS_HOT`, tracked by the button itself): `muted` border. Disabled during a run: `muted` text.
- **Run bar** is the Start button, still `BS_DEFPUSHBUTTON` with the same id and painted through
  `NM_CUSTOMDRAW`, so `--smoke`, Enter and the default-button behaviour work as before. Its right side
  says what a run will do: the selected window's client size and the size of the screen it will fill. It updates
  on selection, Refresh and activation. States:
  - Idle: amber fill, `bg` text, "Start".
  - No window picked, or shortcut unavailable: disabled, `line` fill, `muted` text.
  - Running: `surface` fill, amber border, amber "Stop", the target's title on the right, cut with an ellipsis.
  - Stopping: disabled, "Stopping…".
- **Scaler** items describe themselves: "FSR: sharp, for most games", "Bilinear: soft, lightest", "Integer:
  whole multiples, for pixel art", "Nearest: blocky pixels". Settings keep the same keys.

### State and feedback

- **A status line** (a dot and one sentence) replaces the log as the main feedback. Its text comes from
  `gui_model::status` (host-tested), from the state and the last event:
  - "Choose a window to scale." / "No windows found. Open your game or player, then Refresh."
  - "Ready." (idle, window picked)
  - "Running Games on "mpv - film.mkv"."
  - "Stopping…"
  - "Stopped." For a video run that reported it: "Stopped. Set the audio delay to +42 ms in your player."
    While running, Video shows the delay as soon as it is known. The number comes from
    `gui_model::audio_delay_ms`, which reads media mode's own line.
  - "Couldn't start: \<reason\>" or "Stopped with an error: \<first line\>", in `error` colour; the log opens.
  - "Ctrl+Shift+F11 is in use by another app. ThreeScale needs it to stop a run." Start is disabled.
  The dot colour (muted, amber, error) always comes with words, so colour is never the only signal.
  Screen readers: the status is a STATIC whose name is its text, and each change raises
  `EVENT_OBJECT_NAMECHANGE` and `EVENT_OBJECT_LIVEREGIONCHANGED`.
- **The shortcut is retried** on every activation of the window, so closing the app that held it is enough; no
  restart.
- **Start needs a window.** A cue banner says "Choose a window…". Start is disabled until one is picked.
- **The log is secondary.** "Show log" / "Hide log" grows or shrinks the window. It opens on its own on an
  error. The choice is remembered (`log=shown`). The log gets a tab stop and a "Details" label for its
  accessible name. The run's instructions move out of the log's first line into the hint under the run bar.
- **Keyboard.** Focus starts on the window list. Access keys: `&Window to scale`, `&Mode`, `S&caler`,
  `&Refresh`, `Show &log`. Esc does nothing on purpose (it must not silently stop or close). The window title
  reads "ThreeScale - Running" during a run, so Alt+Tab shows it.

## Host-tested logic (`gui_model.rs`)

- `status(state)` for every state above, including the video delay and errors cut to their first line.
- `audio_delay_ms` reads "+N ms" only from media mode's line, not from a window title.
- `Theme::tokens(dark, high_contrast)`: every text/background pair meets 4.5:1 (computed with the WCAG formula
  in the test).
- Settings: `log=shown|hidden` round-trips; old files without it still load.

## CI

- `--smoke` also saves `gui-idle-light.png` and `gui-idle-dark.png` (forcing each theme) before Start, besides
  `gui.png` during the run.
- The proxy here blocks artifact downloads, so the smoke step prints each PNG as base64 between marker lines in
  the job log. The review reads them from there.

## Not in this PR

- A configurable shortcut, a tray icon, process names or icons in the window list, a "Copy log" button.
- Layout from measured text height under the Windows "Text size" setting. Sizes scale with DPI only.

## Plan review (Sonnet)

Folded in above or in the code:
- Start keeps `BS_DEFPUSHBUTTON` and is custom drawn, rather than `BS_OWNERDRAW`, which would lose Enter. The
  IDOK path (Enter) is ignored while Start is disabled. The "needs a window" and "needs the shortcut" checks stay
  in `start_run` too, with the smoke bypass for the shortcut kept.
- Painting never borrows the app state: colours, fonts and the run bar's text live in a separate `Look`, because
  buttons repaint synchronously inside handlers that hold the app state.
- Before Start is disabled for "Stopping...", focus moves to Show log, so keyboard focus is not lost.
- Labels sit on `bg` only. `WM_CTLCOLORSTATIC` covers the read-only log, which sends it instead of
  `WM_CTLCOLOREDIT`. Brushes and fonts are cached and freed on theme change, DPI change and destroy.
- The shortcut retry on activation runs only when no run is going and the shortcut is not already held.
- A Closing state, so closing during a run does not read "Running". A run that ends because the target closed says
  "The window closed.", not "Stopped.".
- `audio_delay_ms` anchors on media mode's own two delay lines, and the latest value wins.
- Showing the log keeps the window's top-left corner and keeps it inside the work area.
- Smoke screenshots are taken after the list is filled. The base64 dump is for review only.

Cut as over-scoped: `IAccPropServices` (COM for a property many readers ignore), the icon-font fallback chain,
hover tracking with `TrackMouseEvent`.

Declined: dropping the cue banner. `CB_SETCUEBANNER` works on a drop-down list with Common Controls 6, and the
status line says the same thing anyway.
