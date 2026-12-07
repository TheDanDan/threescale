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

## Interrogate (3 adversaries: A and B on Sonnet, C on Opus)

Round 1 read the whole change. B compared the run lifecycle with PR 15 statement by statement and found no
regression. A traced every message that can arrive while the app state or `Look` is borrowed and found no
panic or deadlock path.

| # | Finding | Found by | Fix |
|---|---|---|---|
| 1 | The status line was one line with an ellipsis, so it cut off the audio delay and the shortcut message's instruction. | C | Two lines, wrapped. The failure reason is cut to 90 characters. |
| 2 | `DrawFocusRect` inverts, so the focus ring vanished on light cards, the amber bar and high contrast. | C | A dotted pen in the text colour. |
| 3 | 1 px borders lost their right and bottom edges; thicker ones were uneven. | C | `PS_INSIDEFRAME` pens, no inset. |
| 4 | After Alt+Tab no control had focus. | A, C | Focus is saved on deactivation and given back on activation (else the window list, or Stop during a run). |
| 5 | The end of a run called `SetFocus`, which can activate the window from behind a game. | A | Only when the window is already active. |
| 6 | Starting from the keyboard disabled the focused control. | A | Focus moves to Stop first. |
| 7 | A `WM_DPICHANGED` that arrives while the app state is borrowed was dropped. | A | It posts a relayout for later. |
| 8 | Resizing a minimized window (an error opening the log) used its minimized position. | A | The restore size is changed through the window placement. |
| 9 | Refresh kept a stale "The window closed." when the selection went away; a failed start kept the last delay. | B | Refresh treats a changed selection like a new pick; the delay is cleared. |
| 10 | An error opened the log and saved it as the person's choice. | B | `log_chosen` is saved; an error only shows it. |
| 11 | Live region: a name change alone is ignored by Narrator. | C | `IAccPropServices` sets the UIA LiveSetting (polite) on the status. |
| 12 | Dark mode: the drop-down lists' scrollbars and the push buttons' corners stayed light; the log's black border. | C | `DarkMode_Explorer` on each combo's list, `WM_CTLCOLORBTN`, and a painted `line` frame around the log. The dark title bar falls back to attribute 19 on older Windows 10. |
| 13 | High contrast drew disabled text like enabled text. | C | A `disabled` token (`COLOR_GRAYTEXT` there). |
| 14 | The hint named the shortcut while another app held it; the log kept the old instructions and mode jargon. | C | The hint hides then; the log says "Starting Video with bilinear". |

CI then caught two real problems that reading did not: a startup crash (`0xC000041D`) from `DrawTextW` on an
empty string, fixed by skipping empty text, and cards and run bar that drew nothing because returning
`CDRF_SKIPDEFAULT` at `CDDS_PREERASE` makes a button skip its prepaint too. Both were confirmed fixed by the CI
screenshots (decoded from the job log).

Round 2 read the fixes and the screenshots:

| # | Finding | Found by | Fix |
|---|---|---|---|
| 1 | Show log never set `log_chosen`, so the person's toggle was not saved. | B | The button sets it. |
| 2 | The activation fallback could pick the disabled window list during a run. | A | Stop then; Windows' default if focus still fails. |
| 3 | The chosen card's border during a run was the loudest thing after Stop. | C | `line` border while disabled; the filled ring shows the choice. |
| 4 | The log text touched its frame; Show log and Refresh heights differed; the dot sat 2 px right of the left edge; the Scaler row's spacing was uneven. | C | Edit margins, matched heights, aligned dot, Scaler row moved down 3 px. |
| 5 | A white border on Stop when hovered. | C | Hover changes the fill; the amber border stays. |

Accepted:
- Refresh's disabled look in dark mode is faint (the system's dark button theme). It does nothing during a run.
- For a DPI-unaware target, the run bar shows the app's own size, which can differ from its size on screen.
- The minimized-window restore size is not clamped to the work area.
