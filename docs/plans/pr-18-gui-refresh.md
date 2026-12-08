# PR 18: A fresh look for the app window

## Problem

PR 17 made the window clear and accessible, but its look is the generic "settings card kit": identical rounded
cards with a radio ring, one radius everywhere, Segoe UI throughout, and an amber accent on slate grey. Nothing in
it says what the app does. Danny asked for a refresh with Anthropic's `frontend-design` skill.

The behaviour, layout grid, accessibility work and control types from PR 17 stay as they are. This PR changes
only how things are painted, the palette and the type.

## Design plan

**Subject.** ThreeScale takes a small picture and fills the screen with it, and adds frames in between. The people
using it are PC players and video watchers who want to pick a window, pick a mode and press Start.

**Idea: pixels and frames.** The look borrows from what the app does to a picture, and spends its boldness on one
place, the run bar.

- **Chamfered corners** (45 degree cut corners, drawn as polygons) replace round corners. A cut corner is a step on
  a pixel grid, which is what scaling works on. Hierarchy shows in the size of the cut: run bar 10 px, cards 6 px,
  buttons and log none.
- **A pictogram per mode** replaces the radio ring, so each card shows what the mode does, drawn in GDI on a 2 px
  grid:
  - Scale only: a small square anchored in the corner of a large square outline (small picture, big screen).
  - Games: three frame bars, the middle one hollow (the generated frame between two real ones).
  - Video: a frame over a row of evenly spaced ticks (frames paced to the screen).
  Selected: the pictogram fills in the accent, the card fill turns `select`, the border is 2 px accent. Shape,
  fill and border all change, so colour is never the only sign. Unselected pictograms are drawn in `muted`.
- **The run bar shows the scale.** On Start, its right side draws the target screen as an outline at its real
  aspect ratio, with the source window filled inside it at its real proportion, next to "640x360 to 1024x768". So
  the size change is visible before the run starts. With no sizes known (minimized, nothing picked) it draws only
  the text, as now. Stop and Stopping keep PR 17's content.

**Colour.** A deep indigo panel with a cyan signal colour in dark, and cool paper with deep teal in light. Cyan is
the colour of a calibration signal, it stays clear of Windows' focus blue, and it is a full break from PR 17's
amber. A new `select` token is the selected card's fill.

| Token | Dark | Light |
|---|---|---|
| `bg` | #161A2E | #EDEFF6 |
| `surface` | #1F2440 | #FFFFFF |
| `select` | #173843 | #E1F3F4 |
| `line` | #3A4066 | #BCC2D8 |
| `text` | #ECEEF8 | #161A2E |
| `muted` | #A5AACA | #4F5679 |
| `accent` | #52D3DC | #006D77 |
| `on_accent` | #0E1224 | #FFFFFF |
| `error` | #FF8F86 | #B42318 |

Every text pair, including the new ones on `select`, stays at least 4.5:1 (the lowest is muted on select, dark,
5.47:1); the host test covers them. High contrast still maps every token to system colours, with `select` =
`COLOR_WINDOW`.

**Type.** Bahnschrift, the DIN-style face that ships with Windows 10 (1709) and later, for the section labels, the
mode titles and the run bar's "Start"/"Stop" (16 pt SemiBold). DIN is the type of signs and instrument panels, and
its narrow, even figures suit the size readout. Body text, descriptions, the status line and the combos stay in
the system message font (Segoe UI), so the two faces are clearly different jobs. If Bahnschrift is missing (checked
with `EnumFontFamiliesExW`), those roles fall back to the message font in semibold, as in PR 17. Labels stay sentence
case.

**Layout.** Unchanged from PR 17 (480 wide, 20 px margins, 4 px grid). The pictogram takes the radio's place, 28 x
20 px, 16 px from the card's left edge; titles start at 56 px.

**Review against the brief and against defaults.** First draft used a bright mint accent on near-black: that is
the "near-black plus one acid colour" default, so the background moved to a clearly blue indigo and the accent to
cyan. A first idea of tinting every card and adding a header wordmark was cut: the window title already names the
app, and one bold element (the run bar) is enough. No gradients, shadows, all-caps labels or animation.

## Code

- `gui_model.rs`: new palette values and `select`; `text_pairs` gains the `select` pairs; a pure function
  `scale_diagram(src, dst, box) -> (outer, inner)` that fits the target outline in a box and the source inside
  it, host-tested (aspect kept, inner never larger than outer, degenerate sizes give `None`).
- `gui.rs`: `chamfer(dc, rect, cut, fill, border)` replaces `round_rect` for cards and the run bar (log frame and
  the Stop square stay rectangles); `paint_card` draws the pictogram; `paint_run_bar` draws the diagram from sizes
  kept in `Look` (`target_size` returns the numbers as well as the text); a `display` font for Bahnschrift with the
  fallback; the system palette gets `select`.
- CI already prints `gui-idle-light.png`, `gui-idle-dark.png` and `gui.png`; the PR shows before and after.

## Not in this PR

Layout changes, new controls, theming the combo boxes beyond what Windows' dark theme does, a custom title bar.

## Plan review (Sonnet)

Folded in above or in the code:
- Shapes are built from one integer `unit = s(2)` and filled rectangles, so pictograms stay crisp at 125% and 150%
  and use no anti-aliased curves. The chamfer is drawn as a filled outer polygon with the fill inset over it, not
  with a pen, so diagonal borders are as even as straight ones; the cut is clamped to half the shorter side.
- The selected card differs by shape (solid versus outlined pictogram), border width and fill, so high contrast,
  where `select` equals `surface`, still shows it. During a run the chosen pictogram stays solid in `disabled`.
- The run bar diagram uses the bar's own text colour (`on_accent` on Start) for both shapes, an outline and a
  solid block, so they never merge into one blob, in high contrast too.
- Bahnschrift is detected once by selecting it into a DC and asking `GetTextFaceW` which face GDI used, since GDI
  substitutes silently. Without it (for example on Windows Server images) the window uses the message font as in
  PR 17 and nothing else changes. Its weight 600 is checked in the CI screenshots.
- `scale_diagram` returns `None` for zero, minimized and extreme sizes (host-tested), and the text alone is shown.
- `text_pairs` now covers `text` and `muted` on `select` and `accent` on `select`.
- Accepted, as in PR 17: unselected card borders (`line`) are under 3:1 against the background. A card is not the
  control's only boundary cue: its fill differs from the background and its title names it.

## Interrogate

Three adversaries per round: A (GDI and Win32 correctness, Sonnet), B (accessibility and themes, Sonnet), C (plan
fidelity and design, Opus).

| Round | Adversary | Blocking | Folded in |
|---|---|---|---|
| 1 | A | none | Chamfer inner cut uses (2 - sqrt 2) w from the clamped cut; diagram block clamped to its outline; font probe at weight 600, matching any "Bahnschrift" face name |
| 1 | B | none | Start hover border in `on_accent`; new `accent_ink` (the window's text colour in high contrast) for the Stop label, status dot and chosen pictogram; 2 px hover in high contrast; run bar focus ring clear of the cut corners |
| 1 | C | none | Games' generated frame is smaller and always hollow; pictograms of cards that are off use `disabled`; Scale only's window anchored top-left like the run bar; `round_rect` and `brush_pen` removed; stale "amber" comments |
| 2 | A | none | (no changes needed) |
| 2 | B | none | Chosen card border 3 px where hover is 2 px (high contrast) |
| 2 | C | none | Chosen card and Stop borders in `accent_ink`; card focus ring inset 5 px |
| 3 | A | none | Card focus ring inset 6 px, clear of a 3 px border; one flag for the high-contrast widths |
| 3 | B | none | (no changes needed) |
| 3 | C | none | Same focus ring fix and its comment; dead `disabled` arm of the border colour removed |
| 4 | A | none | (no changes needed) |
| 4 | B | none | (no changes needed) |
| 4 | C | none | (no changes needed) |

Before and after screenshots from CI are in `docs/plans/pr-18/`.

Left as is: disabled text stays exempt from 4.5:1 as in PR 17; the log's last line touching its frame is from PR 17;
CI's running screenshot catches the Stop bar under the pointer.
