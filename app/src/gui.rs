//! The ThreeScale window: pick a window, a mode and a scaler, then Start. A run goes on a
//! worker thread through `session::run`, exactly as on the command line; its log lines come
//! back over a channel. Plain Win32 controls, per-monitor DPI aware.
//!
//! `threescale gui --smoke <title>` drives the same window for CI: it selects `<title>`,
//! picks Video, presses Start, saves a screenshot, presses Stop, and exits 0 only if the
//! run blended frames and ended cleanly.

use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use engine::gpu::AdapterChoice;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLOR_WINDOW, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateFontIndirectW, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetSysColor,
    GetSysColorBrush, HDC, HFONT, ReleaseDC, SelectObject, SetBkColor,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Console::{GetConsoleWindow, SetConsoleCtrlHandler};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Controls::{
    BST_CHECKED, EM_SCROLLCARET, EM_SETSEL, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetProcessDpiAwarenessContext, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, SetFocus, UnregisterHotKey,
    VK_F11,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use crate::gui_model::{
    Log, Mode, SCALERS, Settings, WindowInfo, blended_count, listable, reselect, scaler_at,
};
use crate::session::{self, Session};

const ID_WINDOWS: i32 = 101;
const ID_REFRESH: i32 = 102;
const ID_MODE: i32 = 110; // ..=112, in Mode::ALL order
const ID_SCALER: i32 = 120;
const ID_START: i32 = 130;
const ID_LOG: i32 = 140;
const HOTKEY: i32 = 1;
/// A worker posts this when it has sent events.
const WM_EVENTS: u32 = WM_APP + 1;
/// The smoke driver posts this with the step number in WPARAM.
const WM_SMOKE: u32 = WM_APP + 2;
const TITLE: &str = "ThreeScale";
const SHORTCUT: &str = "Ctrl+Shift+F11";

enum Event {
    Line(String),
    Finished(Result<(), String>),
}

struct Worker {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// What a `--smoke` run checks.
struct Smoke {
    title: String,
    seconds: f64,
    exit_code: i32,
}

struct App {
    window: HWND,
    dpi: u32,
    font: HFONT,
    controls: Vec<(HWND, Rect96)>,
    windows_list: HWND,
    modes: [HWND; 3],
    scalers: HWND,
    start: HWND,
    log_view: HWND,
    listed: Vec<(isize, String)>,
    log: Log,
    events: Receiver<Event>,
    sender: Sender<Event>,
    worker: Option<Worker>,
    closing: bool,
    adapter: AdapterChoice,
    smoke: Option<Smoke>,
    saw_error: bool,
    /// Whether the stop shortcut is ours: a run covers the screen, so without it there may
    /// be no way back to the Stop button.
    hotkey: bool,
    /// The window chosen last, kept across a Refresh.
    chosen: Option<(isize, String)>,
    /// While draining a batch of log lines, the log view is updated once at the end.
    batching: bool,
}

/// A control's place in 96-DPI units.
#[derive(Clone, Copy)]
struct Rect96 {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

static GUI_WINDOW: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn on_console_event(_event: u32) -> BOOL {
    let window = GUI_WINDOW.load(Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(Some(HWND(window as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    true.into()
}

/// Shows an error in a message box, for when there is no console to print it to.
pub fn show_error(text: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(format!("ThreeScale could not start:\n\n{text}")),
            &HSTRING::from(TITLE),
            MB_OK | MB_ICONERROR,
        );
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state unless it is already borrowed (a message sent while handling
/// another), in which case it returns `None`.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Opens the window and runs until it closes. Returns the process exit code.
pub fn run(args: &[String]) -> Result<i32> {
    let mut adapter = AdapterChoice::Hardware;
    let mut smoke = None;
    let mut seconds = 8.0;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--warp" => adapter = AdapterChoice::Warp,
            "--smoke" => smoke = Some(iter.next().context("--smoke needs a window title")?.clone()),
            "--seconds" => {
                seconds = iter
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|s: &f64| s.is_finite() && *s > 0.0)
                    .context("--seconds must be a positive number")?
            }
            other => bail!("unknown argument {other}"),
        }
    }
    unsafe {
        // Before any window exists, or the GUI is created at system DPI and blurs.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        });
    }
    let window = create_main_window()?;
    let (sender, events) = channel();
    let dpi = unsafe { GetDpiForWindow(window) }.max(96);
    let mut app = App {
        window,
        dpi,
        font: HFONT::default(),
        controls: Vec::new(),
        windows_list: HWND::default(),
        modes: [HWND::default(); 3],
        scalers: HWND::default(),
        start: HWND::default(),
        log_view: HWND::default(),
        listed: Vec::new(),
        log: Log::default(),
        events,
        sender,
        worker: None,
        closing: false,
        adapter,
        smoke: smoke.map(|title| Smoke {
            title,
            seconds,
            exit_code: 1,
        }),
        saw_error: false,
        hotkey: false,
        chosen: None,
        batching: false,
    };
    app.build()?;
    app.apply(&load_settings());
    app.refresh_windows();
    let registered = unsafe {
        RegisterHotKey(
            Some(window),
            HOTKEY,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            VK_F11.0.into(),
        )
    }
    .is_ok();
    app.hotkey = registered;
    app.push_log(if registered {
        format!(
            "Pick a window and a mode, then press Start or {SHORTCUT}. A run covers the screen the window is on: press {SHORTCUT} again to stop."
        )
    } else {
        format!(
            "{SHORTCUT} is taken by another app. A run covers the screen and {SHORTCUT} is the way to stop it, so Start stays off until that app lets it go and ThreeScale is restarted."
        )
    });
    // From a terminal, Ctrl+C closes the window the normal way: the run stops and reports.
    GUI_WINDOW.store(window.0 as isize, Ordering::SeqCst);
    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) };
    let smoke_seconds = app.smoke.as_ref().map(|s| s.seconds);
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    unsafe {
        let _ = ShowWindow(window, SW_SHOW);
    }
    if let Some(seconds) = smoke_seconds {
        let target = window.0 as isize;
        std::thread::spawn(move || {
            let post = |step: usize| unsafe {
                let _ = PostMessageW(Some(HWND(target as _)), WM_SMOKE, WPARAM(step), LPARAM(0));
            };
            std::thread::sleep(Duration::from_millis(1500));
            post(1);
            std::thread::sleep(Duration::from_secs_f64(seconds));
            post(2);
            // A watchdog: the run must have ended well before this.
            std::thread::sleep(Duration::from_secs(60));
            post(3);
        });
    }

    let mut message = MSG::default();
    unsafe {
        // GetMessage returns -1 on error: stop then too.
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            // Tab between controls, Enter presses the default button.
            if IsDialogMessageW(window, &message).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    let code = APP.with(|cell| {
        cell.borrow_mut()
            .take()
            .map_or(0, |app| app.smoke.map_or(0, |s| s.exit_code))
    });
    Ok(code)
}

impl App {
    fn scale(&self, v: i32) -> i32 {
        v * self.dpi as i32 / 96
    }

    fn build(&mut self) -> Result<()> {
        let instance = unsafe { GetModuleHandleW(None) }?;
        let add = |app: &mut App,
                   class: PCWSTR,
                   text: &str,
                   style: u32,
                   id: i32,
                   rect: Rect96|
         -> Result<HWND> {
            let control = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class,
                    &HSTRING::from(text),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                    0,
                    0,
                    0,
                    0,
                    Some(app.window),
                    Some(HMENU(id as isize as _)),
                    Some(instance.into()),
                    None,
                )
            }
            .with_context(|| format!("creating the {text:?} control"))?;
            app.controls.push((control, rect));
            Ok(control)
        };
        let label = |app: &mut App, text: &str, rect| add(app, w!("STATIC"), text, 0, -1, rect);
        let tab = WS_TABSTOP.0;

        label(
            self,
            "Window to scale",
            Rect96 {
                x: 12,
                y: 12,
                w: 300,
                h: 18,
            },
        )?;
        self.windows_list = add(
            self,
            w!("COMBOBOX"),
            "",
            CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | tab | WS_GROUP.0,
            ID_WINDOWS,
            // The height includes the drop-down list.
            Rect96 {
                x: 12,
                y: 32,
                w: 340,
                h: 300,
            },
        )?;
        add(
            self,
            w!("BUTTON"),
            "Refresh",
            BS_PUSHBUTTON as u32 | tab,
            ID_REFRESH,
            Rect96 {
                x: 360,
                y: 31,
                w: 88,
                h: 26,
            },
        )?;
        label(
            self,
            "Mode",
            Rect96 {
                x: 12,
                y: 68,
                w: 300,
                h: 18,
            },
        )?;
        for (i, mode) in Mode::ALL.into_iter().enumerate() {
            let first = if i == 0 { WS_GROUP.0 | tab } else { 0 };
            self.modes[i] = add(
                self,
                w!("BUTTON"),
                mode.label(),
                BS_AUTORADIOBUTTON as u32 | first,
                ID_MODE + i as i32,
                Rect96 {
                    x: 20,
                    y: 88 + 24 * i as i32,
                    w: 420,
                    h: 22,
                },
            )?;
        }
        label(
            self,
            "Video mode adds a little delay to the picture. The log below says how much, so you can set the same audio delay in your player.",
            Rect96 {
                x: 38,
                y: 162,
                w: 410,
                h: 34,
            },
        )?;
        label(
            self,
            "Scaler",
            Rect96 {
                x: 12,
                y: 208,
                w: 60,
                h: 18,
            },
        )?;
        self.scalers = add(
            self,
            w!("COMBOBOX"),
            "",
            CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | tab | WS_GROUP.0,
            ID_SCALER,
            Rect96 {
                x: 80,
                y: 204,
                w: 200,
                h: 200,
            },
        )?;
        self.start = add(
            self,
            w!("BUTTON"),
            "Start",
            BS_DEFPUSHBUTTON as u32 | tab | WS_GROUP.0,
            ID_START,
            Rect96 {
                x: 12,
                y: 244,
                w: 120,
                h: 32,
            },
        )?;
        label(
            self,
            &format!("or {SHORTCUT} from any app"),
            Rect96 {
                x: 144,
                y: 252,
                w: 300,
                h: 18,
            },
        )?;
        self.log_view = add(
            self,
            w!("EDIT"),
            "",
            // Want-return, so Enter in the log does not press Start.
            (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_WANTRETURN) as u32
                | WS_VSCROLL.0
                | WS_BORDER.0,
            ID_LOG,
            Rect96 {
                x: 12,
                y: 290,
                w: 436,
                h: 170,
            },
        )?;
        for (label, _) in SCALERS {
            send(
                self.scalers,
                CB_ADDSTRING,
                0,
                HSTRING::from(label).as_ptr() as isize,
            );
        }
        self.relayout();
        Ok(())
    }

    /// Places every control and sets the font for the current DPI.
    fn relayout(&mut self) {
        let font = message_font(self.dpi);
        for &(control, r) in &self.controls {
            unsafe {
                let _ = SetWindowPos(
                    control,
                    None,
                    self.scale(r.x),
                    self.scale(r.y),
                    self.scale(r.w),
                    self.scale(r.h),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            send(control, WM_SETFONT, font.0 as usize, 1);
        }
        if !self.font.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.font.into());
            }
        }
        self.font = font;
    }

    fn apply(&self, settings: &Settings) {
        let index = Mode::ALL
            .iter()
            .position(|m| *m == settings.mode)
            .unwrap_or(1);
        for (i, radio) in self.modes.iter().enumerate() {
            let state = if i == index { BST_CHECKED.0 } else { 0 };
            send(*radio, BM_SETCHECK, state as usize, 0);
        }
        send(self.scalers, CB_SETCURSEL, settings.scaler, 0);
    }

    fn settings(&self) -> Settings {
        let mode = self
            .modes
            .iter()
            .position(|radio| send(*radio, BM_GETCHECK, 0, 0) == BST_CHECKED.0 as isize)
            .map_or(Mode::Games, |i| Mode::ALL[i]);
        let scaler = usize::try_from(send(self.scalers, CB_GETCURSEL, 0, 0)).unwrap_or(0);
        Settings { mode, scaler }
    }

    fn refresh_windows(&mut self) {
        let previous = self.selected_window().or_else(|| self.chosen.clone());
        self.listed = listable(top_level_windows());
        send(self.windows_list, CB_RESETCONTENT, 0, 0);
        for (_, title) in &self.listed {
            send(
                self.windows_list,
                CB_ADDSTRING,
                0,
                HSTRING::from(title.as_str()).as_ptr() as isize,
            );
        }
        // The same window, or one with its title; never a guess.
        let keep = reselect(&self.listed, previous.as_ref());
        send(
            self.windows_list,
            CB_SETCURSEL,
            keep.unwrap_or(usize::MAX),
            0,
        );
    }

    fn selected_window(&self) -> Option<(isize, String)> {
        let index = usize::try_from(send(self.windows_list, CB_GETCURSEL, 0, 0)).ok()?;
        self.listed.get(index).cloned()
    }

    fn push_log(&mut self, line: String) {
        if self.smoke.is_some() {
            println!("{line}");
        }
        self.log.push(line);
        if !self.batching {
            self.show_log();
        }
    }

    fn show_log(&self) {
        unsafe {
            let _ = SetWindowTextW(self.log_view, &HSTRING::from(self.log.text()));
        }
        // Scroll to the end.
        send(
            self.log_view,
            EM_SETSEL,
            usize::MAX >> 1,
            (usize::MAX >> 1) as isize,
        );
        send(self.log_view, EM_SCROLLCARET, 0, 0);
    }

    /// Start or Stop, from the button.
    fn toggle(&mut self) {
        self.toggle_from(false);
    }

    /// Start or Stop. From the shortcut, a Start that cannot go ahead brings this window to
    /// the front, since its log says why.
    fn toggle_from(&mut self, shortcut: bool) {
        if let Some(worker) = &self.worker {
            // A second press while stopping does nothing.
            if !worker.stop.swap(true, Ordering::SeqCst) {
                self.set_start("Stopping...", false);
            }
            return;
        }
        if !self.start_run() && shortcut {
            unsafe {
                let _ = SetForegroundWindow(self.window);
            }
        }
    }

    /// The choices cannot change during a run: they would not apply to it.
    fn set_choices_enabled(&self, enabled: bool) {
        let refresh = unsafe { GetDlgItem(Some(self.window), ID_REFRESH) }.unwrap_or_default();
        for control in [self.windows_list, self.scalers, refresh]
            .into_iter()
            .chain(self.modes)
        {
            unsafe {
                let _ = EnableWindow(control, enabled);
            }
        }
    }

    /// Starts a run on the chosen window. Returns whether it started.
    fn start_run(&mut self) -> bool {
        if !self.hotkey && self.smoke.is_none() {
            self.push_log(format!(
                "Start is off: without {SHORTCUT} there would be no way to stop a run that covers the screen."
            ));
            return false;
        }
        let Some((handle, title)) = self.selected_window() else {
            self.push_log(
                "No window selected. Pick one, or press Refresh to list them again.".into(),
            );
            return false;
        };
        if !unsafe { IsWindow(Some(HWND(handle as _))) }.as_bool() {
            self.push_log(format!(
                "{title:?} has closed. Press Refresh to list the windows again."
            ));
            return false;
        }
        self.chosen = Some((handle, title.clone()));
        let settings = self.settings();
        if self.smoke.is_none() {
            save_settings(&settings);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let sender = self.sender.clone();
        let gui = self.window.0 as isize;
        let adapter = self.adapter;
        let worker_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            let wake = || unsafe {
                let _ = PostMessageW(Some(HWND(gui as _)), WM_EVENTS, WPARAM(0), LPARAM(0));
            };
            let session = Session {
                window: HWND(handle as _),
                name: title,
                mode: settings.mode,
                scaler: scaler_at(settings.scaler),
                flow_divisor: None,
                seconds: None,
                adapter,
                stop_hint: "press Stop or Ctrl+Shift+F11 to stop",
            };
            let line_sender = sender.clone();
            let mut log = |line: String| {
                let _ = line_sender.send(Event::Line(line));
                wake();
            };
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                session::run(session, &worker_stop, &mut log)
            }));
            let outcome = match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(format!("{error:#}")),
                Err(_) => Err("the run stopped unexpectedly (a panic)".to_string()),
            };
            let _ = sender.send(Event::Finished(outcome));
            wake();
        });
        self.worker = Some(Worker { stop, thread });
        self.set_start("Stop", true);
        self.set_choices_enabled(false);
        self.push_log(format!("Starting: {}", settings.mode.label()));
        true
    }

    fn set_start(&self, text: &str, enabled: bool) {
        unsafe {
            let _ = SetWindowTextW(self.start, &HSTRING::from(text));
            let _ = EnableWindow(self.start, enabled);
        }
    }

    /// Takes the worker's events. Returns true if the window should now close.
    fn drain_events(&mut self) -> bool {
        self.batching = true;
        let close = self.drain_batch();
        self.batching = false;
        self.show_log();
        close
    }

    fn drain_batch(&mut self) -> bool {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Line(line) => self.push_log(line),
                Event::Finished(outcome) => {
                    if let Some(worker) = self.worker.take() {
                        let _ = worker.thread.join();
                    }
                    match outcome {
                        Ok(()) => self.push_log("Stopped.".into()),
                        Err(error) => {
                            self.saw_error = true;
                            self.push_log(format!("Error: {error}"));
                        }
                    }
                    self.set_start("Start", true);
                    self.set_choices_enabled(true);
                    unsafe {
                        let _ = SetFocus(Some(self.start));
                    }
                    if let Some(smoke) = self.smoke.as_mut() {
                        let blended = self
                            .log
                            .lines()
                            .filter_map(blended_count)
                            .max()
                            .unwrap_or(0);
                        smoke.exit_code = i32::from(self.saw_error || blended == 0);
                        println!("smoke: {blended} blended, error: {}", self.saw_error);
                        return true;
                    }
                    if self.closing {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// One step of the `--smoke` run. Returns a control to click, done outside the borrow.
    fn smoke_step(&mut self, step: usize) -> Option<HWND> {
        let title = self.smoke.as_ref()?.title.clone();
        match step {
            1 => {
                self.refresh_windows();
                let Some(index) = self.listed.iter().position(|(_, t)| *t == title) else {
                    println!(
                        "smoke: {title:?} is not in the window list: {:?}",
                        self.listed
                    );
                    unsafe {
                        let _ = DestroyWindow(self.window);
                    }
                    return None;
                };
                send(self.windows_list, CB_SETCURSEL, index, 0);
                // Video, with the cheapest scaler: the runner renders on the CPU.
                self.apply(&Settings {
                    mode: Mode::Video,
                    scaler: 1,
                });
                Some(self.start)
            }
            2 => {
                match screenshot(self.window, std::path::Path::new("gui.png")) {
                    Ok(()) => println!("smoke: saved gui.png"),
                    Err(error) => println!("smoke: no screenshot: {error:#}"),
                }
                if self.worker.is_none() {
                    // Start did not take: pressing the button now would start, not stop.
                    println!("smoke: no run is going");
                    unsafe {
                        let _ = DestroyWindow(self.window);
                    }
                    return None;
                }
                Some(self.start)
            }
            3 => {
                println!("smoke: the run did not end within 60 s of Stop");
                std::process::exit(1);
            }
            _ => None,
        }
    }
}

fn send(control: HWND, message: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(control, message, Some(WPARAM(w)), Some(LPARAM(l))) }.0
}

/// The system's message font at `dpi`.
fn message_font(dpi: u32) -> HFONT {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(&mut metrics as *mut _ as *mut _),
            0,
            dpi,
        );
        CreateFontIndirectW(&metrics.lfMessageFont)
    }
}

fn create_main_window() -> Result<HWND> {
    let instance = unsafe { GetModuleHandleW(None) }?;
    unsafe {
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("ThreeScaleGui"),
            ..Default::default()
        });
    }
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("ThreeScaleGui"),
            &HSTRING::from(TITLE),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .context("creating the ThreeScale window")?;
    size_to_dpi(window, unsafe { GetDpiForWindow(window) }.max(96));
    Ok(window)
}

/// The client area is 460x472 at 96 DPI.
fn size_to_dpi(window: HWND, dpi: u32) {
    let scale = |v: i32| v * dpi as i32 / 96;
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: scale(460),
        bottom: scale(472),
    };
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(window, GWL_STYLE) as u32);
        let _ = AdjustWindowRectExForDpi(&mut frame, style, false, WINDOW_EX_STYLE::default(), dpi);
        let _ = SetWindowPos(
            window,
            None,
            0,
            0,
            frame.right - frame.left,
            frame.bottom - frame.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let default = || unsafe { DefWindowProcW(window, message, w, l) };
    match message {
        WM_COMMAND => {
            let id = (w.0 & 0xFFFF) as i32;
            let code = (w.0 >> 16) as u32;
            match (id, code) {
                (ID_START, BN_CLICKED) => {
                    with_app(App::toggle);
                }
                (ID_REFRESH, BN_CLICKED) => {
                    with_app(App::refresh_windows);
                }
                // Enter in the dialog-style loop presses the default button.
                (1, _) => {
                    with_app(App::toggle);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_HOTKEY if w.0 as i32 == HOTKEY => {
            with_app(|app| app.toggle_from(true));
            LRESULT(0)
        }
        WM_EVENTS => {
            if with_app(App::drain_events) == Some(true) {
                unsafe {
                    let _ = DestroyWindow(window);
                }
            }
            LRESULT(0)
        }
        WM_SMOKE => {
            if let Some(Some(button)) = with_app(|app| app.smoke_step(w.0)) {
                // The notification a click on the button sends (BM_CLICK can fail when the
                // window is not active, which a CI desktop does not promise).
                let notify = (BN_CLICKED as usize) << 16 | ID_START as usize;
                send(window, WM_COMMAND, notify, button.0 as isize);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            let dc = HDC(w.0 as _);
            unsafe {
                SetBkColor(dc, COLORREF(GetSysColor(COLOR_WINDOW)));
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
        }
        WM_DPICHANGED => {
            let dpi = (w.0 & 0xFFFF) as u32;
            let suggested = unsafe { &*(l.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(
                    window,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            with_app(|app| {
                app.dpi = dpi.max(96);
                app.relayout();
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            // With a run going, stop it first and close once it has ended.
            let running = with_app(|app| {
                if app.closing {
                    // Asked twice: the run is stuck. Leave without it.
                    std::process::exit(1);
                }
                if app.worker.is_some() {
                    app.closing = true;
                    app.push_log("Closing once the run has stopped...".into());
                    if let Some(worker) = &app.worker {
                        worker.stop.store(true, Ordering::SeqCst);
                    }
                    app.set_start("Stopping...", false);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if !running {
                unsafe {
                    let _ = DestroyWindow(window);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            with_app(|app| {
                if app.smoke.is_none() {
                    save_settings(&app.settings());
                }
                unsafe {
                    let _ = UnregisterHotKey(Some(app.window), HOTKEY);
                }
            });
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => default(),
    }
}

/// Every top-level window with what [`listable`] needs to judge it.
fn top_level_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn each(window: HWND, list: LPARAM) -> BOOL {
        let list = unsafe { &mut *(list.0 as *mut Vec<WindowInfo>) };
        unsafe {
            if !IsWindowVisible(window).as_bool() {
                return true.into();
            }
            let mut buffer = [0u16; 512];
            let length = GetWindowTextW(window, &mut buffer);
            let title = String::from_utf16_lossy(&buffer[..length.max(0) as usize]);
            let ex_style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut _,
                size_of::<u32>() as u32,
            );
            let mut process = 0u32;
            GetWindowThreadProcessId(window, Some(&mut process));
            list.push(WindowInfo {
                handle: window.0 as isize,
                title,
                tool: ex_style & WS_EX_TOOLWINDOW.0 != 0,
                cloaked: cloaked != 0,
                // The console this was started from belongs to conhost, not to us.
                own: process == GetCurrentProcessId() || window == GetConsoleWindow(),
            });
        }
        true.into()
    }
    let mut list: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut list as *mut _ as isize));
    }
    list
}

fn settings_path() -> Option<std::path::PathBuf> {
    Some(
        std::path::PathBuf::from(std::env::var_os("APPDATA")?)
            .join("ThreeScale")
            .join("settings.txt"),
    )
}

fn load_settings() -> Settings {
    settings_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map_or_else(Settings::default, |text| Settings::parse(&text))
}

/// Best effort: a settings file that cannot be written is not worth an error.
fn save_settings(settings: &Settings) {
    let Some(path) = settings_path() else {
        return;
    };
    let Some(folder) = path.parent() else {
        return;
    };
    let temporary = path.with_extension("tmp");
    let _ = std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(&temporary, settings.print()))
        .and_then(|()| std::fs::rename(&temporary, &path));
}

/// Saves the window as it is drawn to a PNG.
fn screenshot(window: HWND, path: &std::path::Path) -> Result<()> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }?;
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    anyhow::ensure!(width > 0 && height > 0, "the window has no size");
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let old = SelectObject(dc, bitmap.into());
        // PW_RENDERFULLCONTENT: include content drawn by the compositor.
        let printed = PrintWindow(window, dc, PRINT_WINDOW_FLAGS(2)).as_bool();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        SelectObject(dc, old);
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        anyhow::ensure!(printed && rows == height, "PrintWindow or GetDIBits failed");
        let pixels = bgra
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], 255])
            .collect();
        engine::image::RgbaImage::new(width as u32, height as u32, pixels)?.save_png(path)
    }
}
