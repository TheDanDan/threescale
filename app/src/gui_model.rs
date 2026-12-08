//! What the GUI shows and remembers, apart from Win32: the modes, the scalers, which
//! windows to list, the settings file and the log. Builds and tests on any host.

// The GUI that uses this is Windows-only.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::VecDeque;

use engine::scale::Scaler;

/// What a run does with the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Scale to full screen, no generated frames.
    ScaleOnly,
    /// x2 frame generation, lowest latency.
    Games,
    /// Media mode: one frame per refresh, for fixed-rate video.
    Video,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::ScaleOnly, Mode::Games, Mode::Video];

    /// The name on the mode's card.
    pub fn title(self) -> &'static str {
        match self {
            Mode::ScaleOnly => "Scale only",
            Mode::Games => "Games",
            Mode::Video => "Video",
        }
    }

    /// The line under the title on the mode's card.
    pub fn description(self) -> &'static str {
        match self {
            Mode::ScaleOnly => "Fills the screen with a sharper picture. No frames added.",
            Mode::Games => "Doubles the frame rate with generated frames.",
            Mode::Video => "Smooth playback at the screen's rate. Adds a short delay.",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Mode::ScaleOnly => "scale",
            Mode::Games => "games",
            Mode::Video => "video",
        }
    }

    fn from_key(key: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.key() == key)
    }
}

/// The scalers the GUI offers: (label, the name `Scaler` parses).
pub const SCALERS: [(&str, &str); 4] = [
    ("FSR: sharp, for most games", "fsr"),
    ("Bilinear: soft, lightest", "bilinear"),
    ("Integer: whole multiples, for pixel art", "integer"),
    ("Nearest: blocky pixels", "nearest"),
];

/// The scaler at `index` in [`SCALERS`], FSR if out of range.
pub fn scaler_at(index: usize) -> Scaler {
    SCALERS
        .get(index)
        .unwrap_or(&SCALERS[0])
        .1
        .parse()
        .expect("every listed scaler parses")
}

/// The choices kept between runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub mode: Mode,
    /// Index into [`SCALERS`].
    pub scaler: usize,
    /// Whether the log is shown.
    pub log: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Games,
            scaler: 0,
            log: false,
        }
    }
}

impl Settings {
    /// Reads `key=value` lines. Unknown keys and bad values keep the defaults.
    pub fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        // A byte-order mark, as some editors write, is not part of the first key.
        let text = text.trim_start_matches('\u{feff}');
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().to_lowercase();
            match key.trim().to_lowercase().as_str() {
                "mode" => {
                    if let Some(mode) = Mode::from_key(&value) {
                        settings.mode = mode;
                    }
                }
                "scaler" => {
                    if let Some(index) = SCALERS.iter().position(|(_, name)| *name == value) {
                        settings.scaler = index;
                    }
                }
                "log" => match value.as_str() {
                    "shown" => settings.log = true,
                    "hidden" => settings.log = false,
                    _ => {}
                },
                _ => {}
            }
        }
        settings
    }

    pub fn print(&self) -> String {
        format!(
            "mode={}\nscaler={}\nlog={}\n",
            self.mode.key(),
            SCALERS.get(self.scaler).unwrap_or(&SCALERS[0]).1,
            if self.log { "shown" } else { "hidden" }
        )
    }
}

/// A top-level window as the system reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub handle: isize,
    pub title: String,
    /// A tool window (palettes, the overlay): not something to scale.
    pub tool: bool,
    /// Hidden by the compositor (suspended Store apps, other desktops).
    pub cloaked: bool,
    /// One of this process's own windows.
    pub own: bool,
}

/// The windows worth offering, by title, each handle once.
pub fn listable(windows: Vec<WindowInfo>) -> Vec<(isize, String)> {
    let mut list: Vec<(isize, String)> = windows
        .into_iter()
        .filter(|w| !w.tool && !w.cloaked && !w.own && !w.title.trim().is_empty())
        .filter(|w| w.title != "Program Manager")
        .map(|w| (w.handle, w.title))
        .collect();
    list.sort_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then(a.0.cmp(&b.0))
    });
    list.dedup_by_key(|w| w.0);
    list
}

/// Which entry of a fresh `listed` to select, given the window selected before: the same
/// window if it is still there, else one with the same title (a restarted game gets a new
/// handle), else none, so a Start never picks an unrelated window.
pub fn reselect(listed: &[(isize, String)], previous: Option<&(isize, String)>) -> Option<usize> {
    let (handle, title) = previous?;
    listed
        .iter()
        .position(|(h, _)| h == handle)
        .or_else(|| listed.iter().position(|(_, t)| t == title))
}

/// The run log the GUI shows: the latest lines only.
#[derive(Debug, Default)]
pub struct Log {
    lines: VecDeque<String>,
}

/// Lines the GUI keeps.
pub const LOG_LINES: usize = 200;

impl Log {
    pub fn push(&mut self, line: String) {
        for part in line.lines() {
            self.lines.push_back(part.to_string());
        }
        while self.lines.len() > LOG_LINES {
            self.lines.pop_front();
        }
    }

    /// The lines with Windows line breaks, for an edit control.
    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }
}

/// The blended-refresh count from media mode's end-of-run report line.
pub fn blended_count(line: &str) -> Option<u64> {
    // Only the report line: a window title could contain "blended" too.
    let line = line.strip_prefix("media: ")?;
    let before = line.split(" blended").next()?;
    if before.len() == line.len() {
        return None;
    }
    before.rsplit(' ').next()?.parse().ok()
}

/// The picture delay media mode reports, in ms, from its own delay lines only (a window
/// title in another line could contain the same words).
pub fn audio_delay_ms(line: &str) -> Option<u32> {
    let rest = if line.starts_with("source at ") {
        line.split_once("set the player's audio delay to +")?.1
    } else {
        line.strip_prefix("a frame arrived late: media mode now delays the picture by ")?
    };
    let number = rest.split(" ms").next()?;
    if number.len() == rest.len() {
        return None;
    }
    number.parse().ok()
}

/// How the last run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Stopped,
    /// The scaled window closed, which ends a run on its own.
    WindowClosed,
    Failed(String),
}

/// Where the window is between runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// No run; how the last one ended, until another window is chosen.
    Idle(Option<Ended>),
    Running,
    Stopping,
    /// Stopping because the window is closing.
    Closing,
}

/// How the status line is coloured. The words always say the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Quiet,
    Active,
    Error,
}

/// What the status line reads from.
pub struct View<'a> {
    pub phase: &'a Phase,
    /// Whether the stop shortcut is ours.
    pub hotkey: bool,
    pub windows: usize,
    pub selected: bool,
    pub mode: Mode,
    /// The window being scaled, or the one selected.
    pub target: &'a str,
    pub delay_ms: Option<u32>,
    pub shortcut: &'a str,
}

/// `text` cut to `max` characters, with "..." when cut.
pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{}...", kept.trim_end())
}

/// The status line: one sentence on what is happening and what to do next.
pub fn status(view: &View) -> (String, Tone) {
    let target = shorten(view.target, 40);
    let delay = match (view.mode, view.delay_ms) {
        (Mode::Video, Some(ms)) => format!(" Set the audio delay to +{ms} ms in your player."),
        _ => String::new(),
    };
    match view.phase {
        Phase::Running => (
            format!("Running {} on \"{target}\".{delay}", view.mode.title()),
            Tone::Active,
        ),
        Phase::Stopping => ("Stopping...".into(), Tone::Active),
        Phase::Closing => ("Closing once the run has stopped...".into(), Tone::Active),
        Phase::Idle(Some(Ended::Failed(error))) => {
            let first = error.lines().next().unwrap_or("").trim();
            (
                format!("The run failed: {}", shorten(first, 90)),
                Tone::Error,
            )
        }
        Phase::Idle(_) if !view.hotkey => (
            format!(
                "{} is in use by another app, so Start is off. Close that app, then come back here.",
                view.shortcut
            ),
            Tone::Error,
        ),
        Phase::Idle(Some(Ended::Stopped)) => (format!("Stopped.{delay}"), Tone::Quiet),
        Phase::Idle(Some(Ended::WindowClosed)) => {
            (format!("The window closed.{delay}"), Tone::Quiet)
        }
        Phase::Idle(None) if view.windows == 0 => (
            "No windows found. Open your game or player, then press Refresh.".into(),
            Tone::Quiet,
        ),
        Phase::Idle(None) if !view.selected => ("Choose a window to scale.".into(), Tone::Quiet),
        Phase::Idle(None) => ("Ready.".into(), Tone::Quiet),
    }
}

/// The window's colours, as 0xRRGGBB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: u32,
    /// Cards and the log.
    pub surface: u32,
    /// The selected mode card's fill.
    pub select: u32,
    /// Borders only, never text.
    pub line: u32,
    pub text: u32,
    pub muted: u32,
    /// The selected mode and the run bar.
    pub accent: u32,
    /// The accent as text or a mark on `bg`, `surface` or `select`. The same as `accent`
    /// except in high contrast.
    pub accent_ink: u32,
    /// Text on an accent fill.
    pub on_accent: u32,
    pub error: u32,
    /// Text on a control that is off (exempt from the contrast minimum).
    pub disabled: u32,
}

impl Palette {
    /// A deep indigo panel with a cyan signal colour.
    pub const DARK: Palette = Palette {
        bg: 0x161A2E,
        surface: 0x1F2440,
        select: 0x173843,
        line: 0x3A4066,
        text: 0xECEEF8,
        muted: 0xA5AACA,
        accent: 0x52D3DC,
        accent_ink: 0x52D3DC,
        on_accent: 0x0E1224,
        error: 0xFF8F86,
        disabled: 0x7F84A3,
    };
    /// Cool paper with deep teal.
    pub const LIGHT: Palette = Palette {
        bg: 0xEDEFF6,
        surface: 0xFFFFFF,
        select: 0xE1F3F4,
        line: 0xBCC2D8,
        text: 0x161A2E,
        muted: 0x4F5679,
        accent: 0x006D77,
        accent_ink: 0x006D77,
        on_accent: 0xFFFFFF,
        error: 0xB42318,
        disabled: 0x8A8FA8,
    };

    /// Every (text, background) pair the window draws.
    #[cfg(test)]
    pub fn text_pairs(&self) -> [(u32, u32); 14] {
        [
            (self.text, self.bg),
            (self.text, self.surface),
            (self.text, self.select),
            (self.muted, self.bg),
            (self.muted, self.surface),
            (self.muted, self.select),
            (self.accent, self.surface),
            (self.accent, self.select),
            (self.accent_ink, self.surface),
            (self.accent_ink, self.select),
            (self.accent_ink, self.bg),
            (self.accent, self.bg),
            (self.on_accent, self.accent),
            (self.error, self.bg),
        ]
    }
}

/// The run bar's picture of a run: the screen as an outline at its aspect ratio, fitted in a
/// `box_w` x `box_h` box, and the source window inside it at its true size relative to the
/// screen. Returns (outer, inner) sizes, or `None` when a size is unknown or too small to draw.
pub fn scale_diagram(
    source: (i32, i32),
    screen: (i32, i32),
    box_w: i32,
    box_h: i32,
) -> Option<((i32, i32), (i32, i32))> {
    let ((sw, sh), (dw, dh)) = (source, screen);
    if sw <= 0 || sh <= 0 || dw <= 0 || dh <= 0 || box_w < 4 || box_h < 4 {
        return None;
    }
    let (dw, dh, box_w, box_h) = (dw as i64, dh as i64, box_w as i64, box_h as i64);
    // The largest outline with the screen's aspect that fits the box.
    let (ow, oh) = if dw * box_h > dh * box_w {
        (box_w, (dh * box_w / dw).max(1))
    } else {
        ((dw * box_h / dh).max(1), box_h)
    };
    if ow < 4 || oh < 4 {
        return None;
    }
    // A source bigger than the screen still fits inside the outline; 2 px is the smallest
    // that reads as a shape.
    let iw = (sw as i64 * ow / dw).clamp(2, ow);
    let ih = (sh as i64 * oh / dh).clamp(2, oh);
    Some(((ow as i32, oh as i32), (iw as i32, ih as i32)))
}

/// The WCAG contrast ratio of two 0xRRGGBB colours.
#[cfg(test)]
pub fn contrast(a: u32, b: u32) -> f64 {
    fn luminance(c: u32) -> f64 {
        let channel = |shift: u32| {
            let v = ((c >> shift) & 0xFF) as f64 / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(handle: isize, title: &str) -> WindowInfo {
        WindowInfo {
            handle,
            title: title.to_string(),
            tool: false,
            cloaked: false,
            own: false,
        }
    }

    #[test]
    fn only_real_windows_are_listed_sorted_once_each() {
        let list = listable(vec![
            window(3, "mpv - film.mkv"),
            WindowInfo {
                tool: true,
                ..window(4, "Palette")
            },
            WindowInfo {
                cloaked: true,
                ..window(5, "Settings")
            },
            WindowInfo {
                own: true,
                ..window(6, "ThreeScale")
            },
            window(7, "   "),
            window(8, "Program Manager"),
            window(1, "Elden Ring"),
            window(1, "Elden Ring"),
            window(2, "elden ring"),
        ]);
        assert_eq!(
            list,
            vec![
                (1, "Elden Ring".to_string()),
                (2, "elden ring".to_string()),
                (3, "mpv - film.mkv".to_string()),
            ]
        );
    }

    #[test]
    fn settings_round_trip_and_survive_bad_files() {
        let settings = Settings {
            mode: Mode::Video,
            scaler: 2,
            log: true,
        };
        assert_eq!(Settings::parse(&settings.print()), settings);
        assert_eq!(Settings::parse(""), Settings::default());
        assert_eq!(
            Settings::parse("mode=warp9\nscaler=lanczos\ngarbage\n=\n"),
            Settings::default()
        );
        assert_eq!(
            Settings::parse("\u{feff}MODE=Video\nScaler=Nearest"),
            Settings {
                mode: Mode::Video,
                scaler: 3,
                log: false,
            }
        );
        assert_eq!(
            Settings::parse(" mode = scale \r\nscaler=nearest\r\nlog=Shown\r\n"),
            Settings {
                mode: Mode::ScaleOnly,
                scaler: 3,
                log: true,
            }
        );
    }

    #[test]
    fn every_listed_scaler_parses() {
        for index in 0..SCALERS.len() + 1 {
            scaler_at(index);
        }
        assert!(matches!(scaler_at(99), Scaler::Fsr { .. }));
    }

    #[test]
    fn a_reopened_window_is_found_by_title_and_nothing_else_is_guessed() {
        let listed = vec![(1, "Calculator".to_string()), (9, "Game".to_string())];
        assert_eq!(reselect(&listed, Some(&(9, "Game".into()))), Some(1));
        // The game restarted with a new handle.
        assert_eq!(reselect(&listed, Some(&(4, "Game".into()))), Some(1));
        assert_eq!(reselect(&listed, Some(&(4, "Gone".into()))), None);
        assert_eq!(reselect(&listed, None), None);
    }

    #[test]
    fn the_log_keeps_the_latest_lines() {
        let mut log = Log::default();
        for i in 0..LOG_LINES + 50 {
            log.push(format!("line {i}"));
        }
        log.push("two\nparts".to_string());
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), LOG_LINES);
        assert_eq!(lines[LOG_LINES - 1], "parts");
        assert_eq!(lines[0], "line 52");
        assert!(log.text().contains("two\r\nparts"));
    }

    #[test]
    fn the_blended_count_is_read_from_the_report() {
        assert_eq!(
            blended_count("media: 172 refreshes, 17 blended, 155 held; 17 pairs"),
            Some(17)
        );
        assert_eq!(blended_count("media: nothing here"), None);
        assert_eq!(blended_count("x blended"), None);
        assert_eq!(
            blended_count("media mode: showing \"clip 9 blended\" at 1920x1080"),
            None
        );
    }

    #[test]
    fn the_audio_delay_is_read_from_media_modes_lines_only() {
        assert_eq!(
            audio_delay_ms(
                "source at 23.976 fps; media mode delays the picture by 42 ms, so set the player's audio delay to +42 ms to keep lip sync"
            ),
            Some(42)
        );
        assert_eq!(
            audio_delay_ms("a frame arrived late: media mode now delays the picture by 84 ms"),
            Some(84)
        );
        assert_eq!(
            audio_delay_ms(
                "media mode: showing \"set the player's audio delay to +9 ms\" at 1920x1080"
            ),
            None
        );
        assert_eq!(audio_delay_ms("source at 30 fps; no delay"), None);
    }

    fn view(phase: &Phase) -> View<'_> {
        View {
            phase,
            hotkey: true,
            windows: 3,
            selected: true,
            mode: Mode::Video,
            target: "mpv - film.mkv",
            delay_ms: None,
            shortcut: "Ctrl+Shift+F11",
        }
    }

    #[test]
    fn the_status_says_what_is_happening_and_what_to_do() {
        let idle = Phase::Idle(None);
        assert_eq!(status(&view(&idle)), ("Ready.".into(), Tone::Quiet));
        assert_eq!(
            status(&View {
                selected: false,
                ..view(&idle)
            })
            .0,
            "Choose a window to scale."
        );
        assert!(
            status(&View {
                windows: 0,
                selected: false,
                ..view(&idle)
            })
            .0
            .starts_with("No windows found.")
        );
        let (text, tone) = status(&View {
            hotkey: false,
            ..view(&idle)
        });
        assert!(text.starts_with("Ctrl+Shift+F11 is in use by another app"));
        assert_eq!(tone, Tone::Error);
        assert_eq!(
            status(&View {
                delay_ms: Some(42),
                ..view(&Phase::Running)
            }),
            (
                "Running Video on \"mpv - film.mkv\". Set the audio delay to +42 ms in your player."
                    .into(),
                Tone::Active
            )
        );
        assert_eq!(
            status(&View {
                mode: Mode::Games,
                delay_ms: Some(42),
                ..view(&Phase::Running)
            })
            .0,
            "Running Games on \"mpv - film.mkv\"."
        );
        assert_eq!(status(&view(&Phase::Stopping)).0, "Stopping...");
        assert!(status(&view(&Phase::Closing)).0.starts_with("Closing"));
        assert_eq!(
            status(&View {
                delay_ms: Some(42),
                ..view(&Phase::Idle(Some(Ended::Stopped)))
            })
            .0,
            "Stopped. Set the audio delay to +42 ms in your player."
        );
        assert_eq!(
            status(&view(&Phase::Idle(Some(Ended::WindowClosed)))).0,
            "The window closed."
        );
        assert_eq!(
            status(&view(&Phase::Idle(Some(Ended::Failed(
                "no adapter\ncaused by: x".into()
            ))))),
            ("The run failed: no adapter".into(), Tone::Error)
        );
        let long = "x".repeat(100);
        let text = status(&View {
            target: &long,
            ..view(&Phase::Running)
        })
        .0;
        assert!(text.len() < 70 && text.contains("..."), "{text}");
    }

    #[test]
    fn scale_diagram_keeps_proportions_and_fits() {
        // 640x360 on 1920x1080 in a 54x30 box: the outline is 16:9 and the source a third.
        assert_eq!(
            scale_diagram((640, 360), (1920, 1080), 54, 30),
            Some(((53, 30), (17, 10)))
        );
        // A super-wide screen is limited by the box's width.
        let ((ow, oh), (iw, ih)) = scale_diagram((1280, 720), (5120, 1440), 54, 30).unwrap();
        assert!(
            ow == 54 && oh < 30 && iw <= ow && ih <= oh,
            "{ow}x{oh} {iw}x{ih}"
        );
        // A source bigger than the screen stays inside the outline.
        let ((ow, oh), (iw, ih)) = scale_diagram((4000, 3000), (1920, 1080), 54, 30).unwrap();
        assert_eq!((iw, ih), (ow, oh));
        // A tiny source is still drawn.
        assert_eq!(
            scale_diagram((1, 1), (1920, 1080), 54, 30).unwrap().1,
            (2, 2)
        );
        // Unknown or degenerate sizes draw nothing.
        assert_eq!(scale_diagram((0, 360), (1920, 1080), 54, 30), None);
        assert_eq!(scale_diagram((640, 360), (1920, 0), 54, 30), None);
        assert_eq!(scale_diagram((640, 360), (100_000, 10), 54, 30), None);
        assert_eq!(scale_diagram((640, 360), (1920, 1080), 0, 30), None);
    }

    #[test]
    fn every_text_colour_meets_wcag_aa() {
        for palette in [Palette::DARK, Palette::LIGHT] {
            for (text, background) in palette.text_pairs() {
                let ratio = contrast(text, background);
                assert!(
                    ratio >= 4.5,
                    "{text:06X} on {background:06X} is {ratio:.2}:1"
                );
            }
        }
        assert!((contrast(0xFFFFFF, 0x000000) - 21.0).abs() < 1e-9);
    }
}
