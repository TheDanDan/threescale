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

    pub fn label(self) -> &'static str {
        match self {
            Mode::ScaleOnly => "Scale only",
            Mode::Games => "Games: frame generation x2",
            Mode::Video => "Video: smooth playback (media mode)",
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
    ("FSR (sharp)", "fsr"),
    ("Bilinear", "bilinear"),
    ("Integer", "integer"),
    ("Nearest", "nearest"),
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Games,
            scaler: 0,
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
                _ => {}
            }
        }
        settings
    }

    pub fn print(&self) -> String {
        format!(
            "mode={}\nscaler={}\n",
            self.mode.key(),
            SCALERS.get(self.scaler).unwrap_or(&SCALERS[0]).1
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
                scaler: 3
            }
        );
        assert_eq!(
            Settings::parse(" mode = scale \r\nscaler=nearest\r\n"),
            Settings {
                mode: Mode::ScaleOnly,
                scaler: 3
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
}
