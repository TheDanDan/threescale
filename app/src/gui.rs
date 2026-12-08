//! The ThreeScale window: pick a window, a mode and a scaler, then Start. A run goes on a
//! worker thread through `session::run`, exactly as on the command line; its log lines come
//! back over a channel. Plain Win32 controls, per-monitor DPI aware, following the system's
//! light or dark theme. The mode cards and the run bar are native buttons painted through
//! custom draw, so they keep their keyboard behaviour and accessible roles.
//!
//! `threescale gui --smoke <title>` drives the same window for CI: it selects `<title>`,
//! picks Video, saves screenshots, presses Start, presses Stop, and exits 0 only if the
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
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, COLOR_GRAYTEXT, COLOR_HIGHLIGHT,
    COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontIndirectW, CreatePen, CreateSolidBrush, DIB_RGB_COLORS,
    DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, GetDC, GetDIBits,
    GetMonitorInfoW, GetStockObject, GetSysColor, GetTextFaceW, HBRUSH, HDC, HFONT, HGDIOBJ,
    InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, NULL_BRUSH,
    NULL_PEN, PAINTSTRUCT, PS_DOT, PS_INSIDEFRAME, Polygon, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME,
    RDW_INVALIDATE, RDW_UPDATENOW, Rectangle, RedrawWindow, ReleaseDC, RoundRect, SRCCOPY,
    SYS_COLOR_INDEX, SelectObject, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Console::{GetConsoleWindow, SetConsoleCtrlHandler};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::{
    CAccPropServices, HCF_HIGHCONTRASTON, HIGHCONTRASTW, IAccPropServices,
    LiveSetting_Property_GUID, NotifyWinEvent, Polite,
};
use windows::Win32::UI::Controls::{
    BST_CHECKED, CB_SETCUEBANNER, CDDS_PREPAINT, CDIS_DISABLED, CDIS_FOCUS, CDIS_HOT,
    CDIS_SELECTED, CDIS_SHOWKEYBOARDCUES, CDRF_SKIPDEFAULT, COMBOBOXINFO, EM_SCROLLCARET,
    EM_SETMARGINS, EM_SETSEL, GetComboBoxInfo, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, NM_CUSTOMDRAW, NMCUSTOMDRAW, NMCUSTOMDRAW_DRAW_STATE_FLAGS, NMHDR,
    SetWindowTheme,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetProcessDpiAwarenessContext, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetActiveWindow, GetFocus, IsWindowEnabled, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
    RegisterHotKey, SetFocus, UnregisterHotKey, VK_F11,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use crate::gui_model::{
    Ended, Log, Mode, Palette, Phase, SCALERS, Settings, Tone, View, WindowInfo, audio_delay_ms,
    blended_count, listable, reselect, scale_diagram, scaler_at, shorten, status,
};
use crate::session::{self, Session};

const ID_WINDOWS: i32 = 101;
const ID_REFRESH: i32 = 102;
const ID_MODE: i32 = 110; // ..=112, in Mode::ALL order
const ID_SCALER: i32 = 120;
const ID_START: i32 = 130;
const ID_LOG: i32 = 140;
const ID_SHOW_LOG: i32 = 150;
const HOTKEY: i32 = 1;
/// A worker posts this when it has sent events.
const WM_EVENTS: u32 = WM_APP + 1;
/// The smoke driver posts this with the step number in WPARAM.
const WM_SMOKE: u32 = WM_APP + 2;
/// Posted when a DPI change arrived while the app state was busy: lay out again.
const WM_RELAYOUT: u32 = WM_APP + 3;
const TITLE: &str = "ThreeScale";
const SHORTCUT: &str = "Ctrl+Shift+F11";

/// The client area at 96 DPI, with the log hidden and shown.
const WIDTH: i32 = 480;
const HEIGHT: i32 = 478;
const HEIGHT_WITH_LOG: i32 = 668;
/// The status dot, left of the first line of the status, at 96 DPI.
const DOT: Rect96 = Rect96 {
    x: 20,
    y: 434,
    w: 8,
    h: 8,
};
/// The log, at 96 DPI; the window paints its frame.
const LOG: Rect96 = Rect96 {
    x: 21,
    y: 503,
    w: 438,
    h: 148,
};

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum FontRole {
    Body,
    Strong,
}

struct App {
    window: HWND,
    dpi: u32,
    controls: Vec<(HWND, Rect96, FontRole)>,
    windows_list: HWND,
    refresh: HWND,
    modes: [HWND; 3],
    scalers: HWND,
    start: HWND,
    status: HWND,
    show_log: HWND,
    log_label: HWND,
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
    phase: Phase,
    /// The picture delay the current or last video run reported.
    delay_ms: Option<u32>,
    /// Whether the current run ended because its window closed.
    window_closed: bool,
    log_shown: bool,
    /// Whether the person chose to show the log; an error opens it without changing this.
    log_chosen: bool,
    /// The run bar's hint, hidden while the shortcut is not ours.
    hint: HWND,
    /// Gives the status line a live region, so screen readers announce it.
    accessibility: Option<IAccPropServices>,
    /// Forces dark (true) or light (false), for the smoke screenshots.
    theme_override: Option<bool>,
    status_text: String,
}

/// A control's place in 96-DPI units.
#[derive(Clone, Copy)]
struct Rect96 {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

const fn r96(x: i32, y: i32, w: i32, h: i32) -> Rect96 {
    Rect96 { x, y, w, h }
}

/// What the run bar shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunState {
    Start,
    Stop,
    Stopping,
}

/// Everything painting needs. It lives apart from [`App`] because buttons repaint
/// synchronously inside handlers that hold the app state.
struct Look {
    palette: Palette,
    dpi: u32,
    bg: HBRUSH,
    surface: HBRUSH,
    body: HFONT,
    strong: HFONT,
    big: HFONT,
    tone: Tone,
    run: RunState,
    /// The run bar's right side: what a run will do, or the window being scaled.
    detail: String,
    /// The source window's and the screen's sizes, for the run bar's picture of the run.
    sizes: Option<((i32, i32), (i32, i32))>,
    hint: HWND,
    status: HWND,
    log_view: HWND,
    /// Whether the log is shown, for its painted frame.
    log_shown: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            palette: Palette::LIGHT,
            dpi: 96,
            bg: HBRUSH::default(),
            surface: HBRUSH::default(),
            body: HFONT::default(),
            strong: HFONT::default(),
            big: HFONT::default(),
            tone: Tone::Quiet,
            run: RunState::Start,
            detail: String::new(),
            sizes: None,
            hint: HWND::default(),
            status: HWND::default(),
            log_view: HWND::default(),
            log_shown: false,
        }
    }
}

impl Look {
    fn scale(&self, v: i32) -> i32 {
        v * self.dpi as i32 / 96
    }
}

thread_local! {
    static LOOK: RefCell<Look> = RefCell::new(Look::default());
}

static GUI_WINDOW: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// The control that had focus when the window was deactivated.
    static LAST_FOCUS: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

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
        // For the status line's live region. Best effort: without it the status still shows.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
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
        controls: Vec::new(),
        windows_list: HWND::default(),
        refresh: HWND::default(),
        modes: [HWND::default(); 3],
        scalers: HWND::default(),
        start: HWND::default(),
        status: HWND::default(),
        show_log: HWND::default(),
        log_label: HWND::default(),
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
        phase: Phase::Idle(None),
        delay_ms: None,
        window_closed: false,
        log_shown: false,
        log_chosen: false,
        hint: HWND::default(),
        accessibility: None,
        theme_override: None,
        status_text: String::new(),
    };
    app.build()?;
    app.apply_theme();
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
    if !registered {
        app.push_log(format!(
            "{SHORTCUT} is taken by another app. A run covers the screen and {SHORTCUT} is the way to stop it, so Start stays off until that app lets it go."
        ));
    }
    app.refresh_status();
    // From a terminal, Ctrl+C closes the window the normal way: the run stops and reports.
    GUI_WINDOW.store(window.0 as isize, Ordering::SeqCst);
    let _ = unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) };
    let smoke_seconds = app.smoke.as_ref().map(|s| s.seconds);
    let first_focus = app.windows_list;
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    unsafe {
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetFocus(Some(first_focus));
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
            // Tab between controls, Enter presses the default button, access keys.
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
    LOOK.with(|cell| {
        let mut look = cell.borrow_mut();
        delete_objects(&[
            look.bg.into(),
            look.surface.into(),
            look.body.into(),
            look.strong.into(),
            look.big.into(),
        ]);
        *look = Look::default();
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
                   rect: Rect96,
                   role: FontRole|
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
            app.controls.push((control, rect, role));
            Ok(control)
        };
        // SS_NOPREFIX: window titles can hold "&".
        const PLAIN: u32 = 0x0080;
        // WS_GROUP ends the radio group before the Scaler label.
        let label = |app: &mut App, text: &str, rect| {
            add(
                app,
                w!("STATIC"),
                text,
                WS_GROUP.0,
                -1,
                rect,
                FontRole::Strong,
            )
        };
        let tab = WS_TABSTOP.0;

        // The labels' access keys move focus to the control after them.
        label(self, "&Window to scale", r96(20, 14, 440, 20))?;
        self.windows_list = add(
            self,
            w!("COMBOBOX"),
            "",
            CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | tab | WS_GROUP.0,
            ID_WINDOWS,
            // The height includes the drop-down list.
            r96(20, 38, 352, 300),
            FontRole::Body,
        )?;
        // Its height is matched to the combo's in `relayout`.
        self.refresh = add(
            self,
            w!("BUTTON"),
            "&Refresh",
            BS_PUSHBUTTON as u32 | tab,
            ID_REFRESH,
            r96(380, 38, 80, 24),
            FontRole::Body,
        )?;
        label(self, "&Mode", r96(20, 80, 440, 20))?;
        for (i, mode) in Mode::ALL.into_iter().enumerate() {
            let first = if i == 0 { WS_GROUP.0 | tab } else { 0 };
            // Painted as a card through custom draw; still a radio button for the keyboard
            // and screen readers.
            self.modes[i] = add(
                self,
                w!("BUTTON"),
                mode.title(),
                BS_AUTORADIOBUTTON as u32 | first,
                ID_MODE + i as i32,
                r96(20, 104 + 60 * i as i32, 440, 52),
                FontRole::Body,
            )?;
        }
        label(self, "S&caler", r96(20, 293, 64, 20))?;
        self.scalers = add(
            self,
            w!("COMBOBOX"),
            "",
            CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | tab | WS_GROUP.0,
            ID_SCALER,
            r96(88, 289, 284, 200),
            FontRole::Body,
        )?;
        // The run bar: the default button, painted through custom draw.
        self.start = add(
            self,
            w!("BUTTON"),
            "Start",
            BS_DEFPUSHBUTTON as u32 | tab | WS_GROUP.0,
            ID_START,
            r96(20, 330, 440, 56),
            FontRole::Body,
        )?;
        self.hint = add(
            self,
            w!("STATIC"),
            &format!("Or press {SHORTCUT} in any app, and again to stop."),
            PLAIN,
            -1,
            r96(20, 394, 440, 20),
            FontRole::Body,
        )?;
        self.status = add(
            self,
            w!("STATIC"),
            "",
            PLAIN,
            -1,
            // Two lines: the status can be a sentence and an instruction.
            r96(36, 428, 334, 38),
            FontRole::Body,
        )?;
        self.show_log = add(
            self,
            w!("BUTTON"),
            "Show &log",
            BS_PUSHBUTTON as u32 | tab,
            ID_SHOW_LOG,
            r96(380, 427, 80, 24),
            FontRole::Body,
        )?;
        // Right before the log, so screen readers name the log after it.
        self.log_label = label(self, "Details", r96(20, 478, 440, 20))?;
        self.log_view = add(
            self,
            w!("EDIT"),
            "",
            // Want-return, so Enter in the log does not press Start.
            (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_WANTRETURN) as u32
                | WS_VSCROLL.0
                | tab,
            ID_LOG,
            LOG,
            FontRole::Body,
        )?;
        for control in [self.log_label, self.log_view] {
            unsafe {
                let _ = ShowWindow(control, SW_HIDE);
            }
        }
        for (label, _) in SCALERS {
            send(
                self.scalers,
                CB_ADDSTRING,
                0,
                HSTRING::from(label).as_ptr() as isize,
            );
        }
        self.accessibility = live_region(self.status);
        let cue = HSTRING::from("Choose a window...");
        send(self.windows_list, CB_SETCUEBANNER, 0, cue.as_ptr() as isize);
        LOOK.with(|cell| {
            let mut look = cell.borrow_mut();
            look.hint = self.hint;
            look.status = self.status;
            look.log_view = self.log_view;
        });
        self.relayout();
        Ok(())
    }

    /// Places every control and sets the fonts for the current DPI.
    fn relayout(&mut self) {
        let base = message_font_metrics(self.dpi);
        let body = unsafe { CreateFontIndirectW(&base) };
        // Labels, card titles and the run bar are set in Bahnschrift where Windows has it
        // (Windows 10 1709 and later), else in the message font, as before.
        let display = display_face().map(|face| LOGFONTW {
            lfFaceName: face,
            // Bahnschrift is smaller on the same em than Segoe UI.
            lfHeight: base.lfHeight * 11 / 10,
            ..base
        });
        let strong = unsafe {
            CreateFontIndirectW(&LOGFONTW {
                lfWeight: 600,
                ..display.unwrap_or(base)
            })
        };
        let points = if display.is_some() { 16 } else { 14 };
        let big = unsafe {
            CreateFontIndirectW(&LOGFONTW {
                lfHeight: -(points * self.dpi as i32 / 72),
                lfWeight: 600,
                ..display.unwrap_or(base)
            })
        };
        for &(control, r, role) in &self.controls {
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
            let font = if role == FontRole::Strong {
                strong
            } else {
                body
            };
            send(control, WM_SETFONT, font.0 as usize, 1);
        }
        // Refresh matches the closed combo's height, which follows the font.
        let mut combo = RECT::default();
        if unsafe { GetWindowRect(self.windows_list, &mut combo) }.is_ok() {
            unsafe {
                let _ = SetWindowPos(
                    self.refresh,
                    None,
                    self.scale(380),
                    self.scale(38),
                    self.scale(80),
                    combo.bottom - combo.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                // Show log matches, centred on the status line's first line.
                let height = combo.bottom - combo.top;
                let _ = SetWindowPos(
                    self.show_log,
                    None,
                    self.scale(380),
                    self.scale(438) - height / 2,
                    self.scale(80),
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        // The log's text keeps clear of its painted frame.
        let margin = self.scale(6) as isize;
        send(
            self.log_view,
            EM_SETMARGINS,
            (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
            margin | (margin << 16),
        );
        let old = LOOK.with(|cell| {
            let mut look = cell.borrow_mut();
            look.dpi = self.dpi;
            let old = [look.body.into(), look.strong.into(), look.big.into()];
            (look.body, look.strong, look.big) = (body, strong, big);
            old
        });
        delete_objects(&old);
        self.size_window();
    }

    /// Sizes the window for the DPI and the log, keeping its top-left corner and keeping it
    /// inside the work area.
    fn size_window(&self) {
        let height = if self.log_shown {
            HEIGHT_WITH_LOG
        } else {
            HEIGHT
        };
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: self.scale(WIDTH),
            bottom: self.scale(height),
        };
        unsafe {
            let style = WINDOW_STYLE(GetWindowLongPtrW(self.window, GWL_STYLE) as u32);
            let _ = AdjustWindowRectExForDpi(
                &mut frame,
                style,
                false,
                WINDOW_EX_STYLE::default(),
                self.dpi,
            );
            let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
            if IsIconic(self.window).as_bool() {
                // Minimized: change the size it will restore to.
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(self.window, &mut placement).is_ok() {
                    let normal = &mut placement.rcNormalPosition;
                    normal.right = normal.left + width;
                    normal.bottom = normal.top + height;
                    let _ = SetWindowPlacement(self.window, &placement);
                }
                return;
            }
            let mut now = RECT::default();
            let _ = GetWindowRect(self.window, &mut now);
            let mut top = now.top;
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let monitor = MonitorFromWindow(self.window, MONITOR_DEFAULTTONEAREST);
            if GetMonitorInfoW(monitor, &mut info).as_bool() && top + height > info.rcWork.bottom {
                top = (info.rcWork.bottom - height).max(info.rcWork.top);
            }
            let _ = SetWindowPos(
                self.window,
                None,
                now.left,
                top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// Reads the system theme (or the smoke override) and repaints everything in it.
    fn apply_theme(&mut self) {
        let high_contrast = high_contrast();
        let dark = !high_contrast && self.theme_override.unwrap_or_else(system_dark);
        let palette = if high_contrast {
            system_palette()
        } else if dark {
            Palette::DARK
        } else {
            Palette::LIGHT
        };
        let bg = unsafe { CreateSolidBrush(colorref(palette.bg)) };
        let surface = unsafe { CreateSolidBrush(colorref(palette.surface)) };
        let old = LOOK.with(|cell| {
            let mut look = cell.borrow_mut();
            look.palette = palette;
            let old = [look.bg.into(), look.surface.into()];
            (look.bg, look.surface) = (bg, surface);
            old
        });
        delete_objects(&old);
        unsafe {
            let value = BOOL::from(dark);
            let set = |attribute| {
                DwmSetWindowAttribute(
                    self.window,
                    attribute,
                    &value as *const BOOL as *const _,
                    size_of::<BOOL>() as u32,
                )
            };
            // 19 before Windows 10 20H1.
            if set(DWMWA_USE_IMMERSIVE_DARK_MODE).is_err() {
                let _ = set(windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(19));
            }
            // Windows' own dark themes for the standard controls. Without them (older
            // Windows) the controls stay light and still work. Null restores the default.
            let (combo, other) = if dark {
                (w!("DarkMode_CFD"), w!("DarkMode_Explorer"))
            } else {
                (PCWSTR::null(), PCWSTR::null())
            };
            for control in [self.windows_list, self.scalers] {
                let _ = SetWindowTheme(control, combo, PCWSTR::null());
                // The drop-down list is a window of its own, with its own scrollbar.
                let mut info = COMBOBOXINFO {
                    cbSize: size_of::<COMBOBOXINFO>() as u32,
                    ..Default::default()
                };
                if GetComboBoxInfo(control, &mut info).is_ok() {
                    let _ = SetWindowTheme(info.hwndList, other, PCWSTR::null());
                }
            }
            for control in [self.refresh, self.show_log, self.log_view] {
                let _ = SetWindowTheme(control, other, PCWSTR::null());
            }
            let _ = RedrawWindow(
                Some(self.window),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_FRAME,
            );
        }
    }

    fn apply(&mut self, settings: &Settings) {
        let index = Mode::ALL
            .iter()
            .position(|m| *m == settings.mode)
            .unwrap_or(1);
        for (i, radio) in self.modes.iter().enumerate() {
            let state = if i == index { BST_CHECKED.0 } else { 0 };
            send(*radio, BM_SETCHECK, state as usize, 0);
        }
        send(self.scalers, CB_SETCURSEL, settings.scaler, 0);
        self.log_chosen = settings.log;
        self.set_log_shown(settings.log);
    }

    fn settings(&self) -> Settings {
        let mode = self
            .modes
            .iter()
            .position(|radio| send(*radio, BM_GETCHECK, 0, 0) == BST_CHECKED.0 as isize)
            .map_or(Mode::Games, |i| Mode::ALL[i]);
        let scaler = usize::try_from(send(self.scalers, CB_GETCURSEL, 0, 0)).unwrap_or(0);
        Settings {
            mode,
            scaler,
            log: self.log_chosen,
        }
    }

    fn set_log_shown(&mut self, shown: bool) {
        if shown == self.log_shown {
            return;
        }
        self.log_shown = shown;
        LOOK.with(|cell| cell.borrow_mut().log_shown = shown);
        let show = if shown { SW_SHOW } else { SW_HIDE };
        unsafe {
            if !shown && GetFocus() == self.log_view {
                let _ = SetFocus(Some(self.show_log));
            }
            let _ = ShowWindow(self.log_label, show);
            let _ = ShowWindow(self.log_view, show);
            let _ = SetWindowTextW(
                self.show_log,
                if shown {
                    w!("Hide &log")
                } else {
                    w!("Show &log")
                },
            );
        }
        self.size_window();
        if shown {
            self.update_log_view();
        }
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
        if self.selected_window().map(|s| s.0) != previous.map(|p| p.0) {
            self.selection_changed();
        } else {
            self.refresh_status();
        }
    }

    fn selected_window(&self) -> Option<(isize, String)> {
        let index = usize::try_from(send(self.windows_list, CB_GETCURSEL, 0, 0)).ok()?;
        self.listed.get(index).cloned()
    }

    /// Brings the status line, the run bar, Start's state and the title up to date.
    fn refresh_status(&mut self) {
        let selected = self.selected_window();
        let running = !matches!(self.phase, Phase::Idle(_));
        let target = if running {
            self.chosen.as_ref().map(|c| c.1.clone())
        } else {
            selected.as_ref().map(|s| s.1.clone())
        }
        .unwrap_or_default();
        let mode = self.settings().mode;
        let (text, tone) = status(&View {
            phase: &self.phase,
            hotkey: self.hotkey || self.smoke.is_some(),
            windows: self.listed.len(),
            selected: selected.is_some(),
            mode,
            target: &target,
            delay_ms: self.delay_ms,
            shortcut: SHORTCUT,
        });
        let run = match self.phase {
            Phase::Idle(_) => RunState::Start,
            Phase::Running => RunState::Stop,
            Phase::Stopping | Phase::Closing => RunState::Stopping,
        };
        let (detail, sizes) = match run {
            RunState::Start => selected.map_or((String::new(), None), |s| target_size(s.0)),
            RunState::Stop => (shorten(&target, 36), None),
            RunState::Stopping => (String::new(), None),
        };
        let can_start = self.selected_window().is_some() && (self.hotkey || self.smoke.is_some());
        let enabled = match run {
            RunState::Start => can_start,
            RunState::Stop => true,
            RunState::Stopping => false,
        };
        LOOK.with(|cell| {
            let mut look = cell.borrow_mut();
            look.tone = tone;
            look.run = run;
            look.detail = detail;
            look.sizes = sizes;
        });
        unsafe {
            // The hint names the shortcut, which is wrong while another app holds it.
            let hint = if self.hotkey { SW_SHOW } else { SW_HIDE };
            let _ = ShowWindow(self.hint, hint);
            if !enabled && GetFocus() == self.start {
                // Disabling the focused control would leave the keyboard nowhere.
                let _ = SetFocus(Some(self.show_log));
            }
            let _ = EnableWindow(self.start, enabled);
            let label = match run {
                RunState::Start => "Start",
                RunState::Stop => "Stop",
                RunState::Stopping => "Stopping...",
            };
            let _ = SetWindowTextW(self.start, &HSTRING::from(label));
            let _ = InvalidateRect(Some(self.start), None, false);
            let _ = SetWindowTextW(
                self.window,
                &HSTRING::from(if running {
                    format!("{TITLE} - Running")
                } else {
                    TITLE.to_string()
                }),
            );
            let dot = RECT {
                left: self.scale(DOT.x),
                top: self.scale(DOT.y),
                right: self.scale(DOT.x + DOT.w),
                bottom: self.scale(DOT.y + DOT.h),
            };
            let _ = InvalidateRect(Some(self.window), Some(&dot), false);
        }
        if text != self.status_text {
            if self.smoke.is_some() {
                println!("status: {text}");
            }
            unsafe {
                let _ = SetWindowTextW(self.status, &HSTRING::from(text.as_str()));
                // Screen readers announce the new status.
                NotifyWinEvent(
                    EVENT_OBJECT_NAMECHANGE,
                    self.status,
                    OBJID_CLIENT.0,
                    CHILDID_SELF as i32,
                );
                NotifyWinEvent(
                    EVENT_OBJECT_LIVEREGIONCHANGED,
                    self.status,
                    OBJID_CLIENT.0,
                    CHILDID_SELF as i32,
                );
            }
            self.status_text = text;
        }
        // The status colour can change with the same text.
        unsafe {
            let _ = InvalidateRect(Some(self.status), None, true);
        }
    }

    /// A new window selected: the last run's ending no longer applies.
    fn selection_changed(&mut self) {
        if matches!(self.phase, Phase::Idle(_)) {
            self.phase = Phase::Idle(None);
            self.delay_ms = None;
        }
        self.refresh_status();
    }

    /// The window came to the front: take the shortcut if it has been freed, and update
    /// what the run bar says about the target.
    fn activated(&mut self) {
        if !self.hotkey && self.worker.is_none() {
            let registered = unsafe {
                RegisterHotKey(
                    Some(self.window),
                    HOTKEY,
                    MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                    VK_F11.0.into(),
                )
            }
            .is_ok();
            if registered {
                self.hotkey = true;
                self.push_log(format!("{SHORTCUT} is free now: Start is on."));
            }
        }
        self.refresh_status();
    }

    fn push_log(&mut self, line: String) {
        if self.smoke.is_some() {
            println!("{line}");
        }
        self.log.push(line);
        if !self.batching {
            self.update_log_view();
        }
    }

    fn update_log_view(&self) {
        if !self.log_shown {
            return;
        }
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
    /// the front, since its status says why.
    fn toggle_from(&mut self, shortcut: bool) {
        if let Some(worker) = &self.worker {
            // A second press while stopping does nothing.
            if !worker.stop.swap(true, Ordering::SeqCst) {
                self.phase = Phase::Stopping;
                self.refresh_status();
            }
            return;
        }
        if !self.start_run() && shortcut {
            unsafe {
                if IsIconic(self.window).as_bool() {
                    let _ = ShowWindow(self.window, SW_RESTORE);
                }
                let _ = SetForegroundWindow(self.window);
            }
        }
    }

    /// The choices cannot change during a run: they would not apply to it.
    fn set_choices_enabled(&self, enabled: bool) {
        let choices: Vec<HWND> = [self.windows_list, self.scalers, self.refresh]
            .into_iter()
            .chain(self.modes)
            .collect();
        if !enabled && choices.contains(&unsafe { GetFocus() }) {
            // Disabling the focused control would leave the keyboard nowhere: Stop is next.
            unsafe {
                let _ = SetFocus(Some(self.start));
            }
        }
        for control in choices {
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
            self.refresh_status();
            return false;
        }
        let Some((handle, title)) = self.selected_window() else {
            self.push_log(
                "No window selected. Pick one, or press Refresh to list them again.".into(),
            );
            self.refresh_status();
            return false;
        };
        if !unsafe { IsWindow(Some(HWND(handle as _))) }.as_bool() {
            self.push_log(format!(
                "{title:?} has closed. Press Refresh to list the windows again."
            ));
            self.phase = Phase::Idle(Some(Ended::WindowClosed));
            self.delay_ms = None;
            self.refresh_status();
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
        self.phase = Phase::Running;
        self.delay_ms = None;
        self.window_closed = false;
        self.set_choices_enabled(false);
        self.push_log(format!(
            "Starting {} with {}",
            settings.mode.title(),
            SCALERS[settings.scaler.min(SCALERS.len() - 1)].1
        ));
        self.refresh_status();
        true
    }

    /// Takes the worker's events. Returns true if the window should now close.
    fn drain_events(&mut self) -> bool {
        self.batching = true;
        let close = self.drain_batch();
        self.batching = false;
        self.update_log_view();
        self.refresh_status();
        close
    }

    fn drain_batch(&mut self) -> bool {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Line(line) => {
                    if let Some(ms) = audio_delay_ms(&line) {
                        self.delay_ms = Some(ms);
                    }
                    if line == "the window closed" {
                        self.window_closed = true;
                    }
                    self.push_log(line);
                }
                Event::Finished(outcome) => {
                    if let Some(worker) = self.worker.take() {
                        let _ = worker.thread.join();
                    }
                    let ended = match outcome {
                        Ok(()) => {
                            self.push_log("Stopped.".into());
                            if self.window_closed {
                                Ended::WindowClosed
                            } else {
                                Ended::Stopped
                            }
                        }
                        Err(error) => {
                            self.saw_error = true;
                            self.push_log(format!("Error: {error}"));
                            // The status has the first line; the log has the rest. This is
                            // not the person's choice, so it is not saved.
                            self.set_log_shown(true);
                            Ended::Failed(error)
                        }
                    };
                    self.phase = Phase::Idle(Some(ended));
                    self.set_choices_enabled(true);
                    self.refresh_status();
                    unsafe {
                        // Only in the foreground: SetFocus would activate the window from
                        // behind a game.
                        if GetActiveWindow() == self.window
                            && (GetFocus() == self.show_log || GetFocus().is_invalid())
                        {
                            let _ = SetFocus(Some(self.start));
                        }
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

    /// Repaints now and saves the window to `name`, for the smoke run.
    fn smoke_shot(&self, name: &str) {
        unsafe {
            let _ = RedrawWindow(
                Some(self.window),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_FRAME | RDW_UPDATENOW,
            );
        }
        match screenshot(self.window, std::path::Path::new(name)) {
            Ok(()) => println!("smoke: saved {name}"),
            Err(error) => println!("smoke: no {name}: {error:#}"),
        }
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
                    log: false,
                });
                self.selection_changed();
                for (name, dark) in [("gui-idle-light.png", false), ("gui-idle-dark.png", true)] {
                    self.theme_override = Some(dark);
                    self.apply_theme();
                    self.smoke_shot(name);
                }
                // The run's screenshot shows the log too.
                self.set_log_shown(true);
                Some(self.start)
            }
            2 => {
                self.smoke_shot("gui.png");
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

/// Makes `status` a polite live region, so screen readers announce its changes. Best
/// effort: `None` if COM is not available.
fn live_region(status: HWND) -> Option<IAccPropServices> {
    unsafe {
        let services: IAccPropServices =
            CoCreateInstance(&CAccPropServices, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut value = VARIANT::default();
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = Polite.0;
        services
            .SetHwndProp(
                status,
                OBJID_CLIENT.0 as u32,
                CHILDID_SELF,
                LiveSetting_Property_GUID,
                &value,
            )
            .ok()?;
        Some(services)
    }
}

/// The window and screen sizes, for the run bar.
type Sizes = ((i32, i32), (i32, i32));

/// What a run on `handle` will do: its size and the size of the screen it will fill, as text
/// and as numbers.
fn target_size(handle: isize) -> (String, Option<Sizes>) {
    let window = HWND(handle as _);
    unsafe {
        if !IsWindow(Some(window)).as_bool() {
            return (String::new(), None);
        }
        if IsIconic(window).as_bool() {
            return ("Window is minimized".into(), None);
        }
        let mut client = RECT::default();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        if GetClientRect(window, &mut client).is_err()
            || !GetMonitorInfoW(monitor, &mut info).as_bool()
        {
            return (String::new(), None);
        }
        let (w, h) = (client.right - client.left, client.bottom - client.top);
        let screen = info.rcMonitor;
        let (sw, sh) = (screen.right - screen.left, screen.bottom - screen.top);
        if w <= 0 || h <= 0 {
            return (String::new(), None);
        }
        (
            format!("{w}\u{d7}{h} to {sw}\u{d7}{sh}"),
            Some(((w, h), (sw, sh))),
        )
    }
}

fn delete_objects(objects: &[HGDIOBJ]) {
    for object in objects {
        if !object.is_invalid() {
            unsafe {
                let _ = DeleteObject(*object);
            }
        }
    }
}

/// 0xRRGGBB to GDI's 0x00BBGGRR.
fn colorref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF))
}

fn system_color(index: SYS_COLOR_INDEX) -> u32 {
    let c = unsafe { GetSysColor(index) };
    ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

/// High contrast: the user's own colours, and no amber.
fn system_palette() -> Palette {
    let (window, text) = (system_color(COLOR_WINDOW), system_color(COLOR_WINDOWTEXT));
    Palette {
        bg: window,
        surface: window,
        select: window,
        line: text,
        text,
        muted: text,
        accent: system_color(COLOR_HIGHLIGHT),
        on_accent: system_color(COLOR_HIGHLIGHTTEXT),
        error: text,
        disabled: system_color(COLOR_GRAYTEXT),
    }
}

fn high_contrast() -> bool {
    let mut info = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some(&mut info as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && info.dwFlags.contains(HCF_HIGHCONTRASTON)
    }
}

/// Whether apps should be dark, as set in Windows' colour settings.
fn system_dark() -> bool {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    read.is_ok() && value == 0
}

fn send(control: HWND, message: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(control, message, Some(WPARAM(w)), Some(LPARAM(l))) }.0
}

/// The system's message font at `dpi`.
fn message_font_metrics(dpi: u32) -> LOGFONTW {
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
    }
    metrics.lfMessageFont
}

/// Bahnschrift's face name, if Windows has it. GDI substitutes a missing face silently, so
/// this asks which face a DC actually selected. Checked once.
fn display_face() -> Option<[u16; 32]> {
    static FACE: std::sync::OnceLock<Option<[u16; 32]>> = std::sync::OnceLock::new();
    *FACE.get_or_init(|| {
        let mut name = [0u16; 32];
        for (slot, unit) in name.iter_mut().zip("Bahnschrift".encode_utf16()) {
            *slot = unit;
        }
        let wanted = LOGFONTW {
            lfHeight: -12,
            lfFaceName: name,
            ..Default::default()
        };
        unsafe {
            let font = CreateFontIndirectW(&wanted);
            let dc = GetDC(None);
            let old = SelectObject(dc, font.into());
            let mut got = [0u16; 32];
            let length = GetTextFaceW(dc, Some(&mut got)).max(0) as usize;
            SelectObject(dc, old);
            ReleaseDC(None, dc);
            let _ = DeleteObject(font.into());
            let got = String::from_utf16_lossy(&got[..length.min(32)]);
            got.trim_end_matches('\0')
                .eq_ignore_ascii_case("Bahnschrift")
                .then_some(name)
        }
    })
}

fn create_main_window() -> Result<HWND> {
    let instance = unsafe { GetModuleHandleW(None) }?;
    unsafe {
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // Painted in WM_PAINT, in the theme's colours.
            hbrBackground: HBRUSH::default(),
            lpszClassName: w!("ThreeScaleGui"),
            ..Default::default()
        });
    }
    // Clip children: the background painting never draws over the controls.
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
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
    Ok(window)
}

/// A memory DC the size of `rect`, drawn into and then copied to `target` in one go, so
/// nothing flickers.
struct Buffer {
    dc: HDC,
    bitmap: HGDIOBJ,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Buffer {
    fn new(target: HDC, width: i32, height: i32) -> Buffer {
        unsafe {
            let dc = CreateCompatibleDC(Some(target));
            let bitmap: HGDIOBJ = CreateCompatibleBitmap(target, width, height).into();
            let old = SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT);
            Buffer {
                dc,
                bitmap,
                old,
                width,
                height,
            }
        }
    }

    fn finish(self, target: HDC, x: i32, y: i32) {
        unsafe {
            let _ = BitBlt(
                target,
                x,
                y,
                self.width,
                self.height,
                Some(self.dc),
                0,
                0,
                SRCCOPY,
            );
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

/// A rounded rectangle filled with `fill`, with an optional border of (colour, width).
fn round_rect(dc: HDC, rect: RECT, radius: i32, fill: u32, border: Option<(u32, i32)>) {
    unsafe {
        let brush = CreateSolidBrush(colorref(fill));
        // An inside-frame pen keeps every edge of the border inside `rect`. A null pen
        // fills one pixel short on the right and bottom, so that rectangle grows by one.
        let (pen, grow) = match border {
            Some((colour, width)) => (CreatePen(PS_INSIDEFRAME, width, colorref(colour)).into(), 0),
            None => (GetStockObject(NULL_PEN), 1),
        };
        let old_brush = SelectObject(dc, brush.into());
        let old_pen = SelectObject(dc, pen);
        let _ = RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right + grow,
            rect.bottom + grow,
            radius * 2,
            radius * 2,
        );
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(brush.into());
        if border.is_some() {
            let _ = DeleteObject(pen);
        }
    }
}

/// The eight corners of `rect` with each corner cut at 45 degrees by `cut` pixels.
fn chamfer_points(rect: RECT, cut: i32) -> [POINT; 8] {
    let cut = cut
        .min((rect.right - rect.left) / 2)
        .min((rect.bottom - rect.top) / 2)
        .max(0);
    let (l, t, r, b) = (rect.left, rect.top, rect.right, rect.bottom);
    [
        POINT { x: l + cut, y: t },
        POINT { x: r - cut, y: t },
        POINT { x: r, y: t + cut },
        POINT { x: r, y: b - cut },
        POINT { x: r - cut, y: b },
        POINT { x: l + cut, y: b },
        POINT { x: l, y: b - cut },
        POINT { x: l, y: t + cut },
    ]
}

/// A filled polygon with no outline.
fn polygon(dc: HDC, points: &[POINT], fill: u32) {
    unsafe {
        let brush = CreateSolidBrush(colorref(fill));
        let old_brush = SelectObject(dc, brush.into());
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = Polygon(dc, points);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(brush.into());
    }
}

/// A rectangle with its corners cut at 45 degrees, like a step on a pixel grid. A border is
/// drawn as a filled outer shape with the fill inset over it, which keeps the diagonals as
/// even as the straight edges (a GDI pen leaves them ragged).
fn chamfer(dc: HDC, rect: RECT, cut: i32, fill: u32, border: Option<(u32, i32)>) {
    match border {
        Some((colour, width)) => {
            polygon(dc, &chamfer_points(rect, cut), colour);
            // Keeps the border's width even along the diagonals: tan(22.5 degrees) is 0.41.
            let inner_cut = cut - width * 41 / 100;
            polygon(dc, &chamfer_points(inset(rect, width), inner_cut), fill);
        }
        None => polygon(dc, &chamfer_points(rect, cut), fill),
    }
}

/// A solid rectangle.
fn block(dc: HDC, rect: RECT, colour: u32) {
    unsafe {
        let brush = CreateSolidBrush(colorref(colour));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// A rectangle's outline, `width` pixels thick, inside `rect`.
fn frame(dc: HDC, rect: RECT, width: i32, colour: u32) {
    let RECT {
        left,
        top,
        right,
        bottom,
    } = rect;
    for side in [
        RECT {
            left,
            top,
            right,
            bottom: top + width,
        },
        RECT {
            left,
            top: bottom - width,
            right,
            bottom,
        },
        RECT {
            left,
            top,
            right: left + width,
            bottom,
        },
        RECT {
            left: right - width,
            top,
            right,
            bottom,
        },
    ] {
        block(dc, side, colour);
    }
}

/// A rectangle from its top-left corner and size.
fn rect_at(x: i32, y: i32, width: i32, height: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    }
}

/// What a mode does, drawn on a grid of `unit`-pixel cells, 14 by 10 cells, from (x, y).
/// Chosen: the shapes are solid. Not chosen: outlines only. The hollow parts (the new
/// frame in Games) stay hollow either way, because they carry the meaning.
fn pictogram(dc: HDC, mode: Mode, x: i32, y: i32, unit: i32, colour: u32, chosen: bool) {
    let cell = |cx: i32, cy: i32, w: i32, h: i32| {
        rect_at(x + cx * unit, y + cy * unit, w * unit, h * unit)
    };
    let shape = |rect: RECT, solid: bool| {
        if solid {
            block(dc, rect, colour);
        } else {
            frame(dc, rect, unit, colour);
        }
    };
    match mode {
        // A small picture in the corner of a big screen.
        Mode::ScaleOnly => {
            frame(dc, cell(0, 0, 14, 10), unit, colour);
            shape(cell(2, 4, 5, 4), chosen);
        }
        // Two real frames with a generated one between them.
        Mode::Games => {
            shape(cell(0, 0, 4, 10), chosen);
            frame(dc, cell(5, 0, 4, 10), unit, colour);
            shape(cell(10, 0, 4, 10), chosen);
        }
        // A picture over evenly paced ticks.
        Mode::Video => {
            shape(cell(0, 0, 14, 6), chosen);
            for i in 0..5 {
                block(dc, cell(3 * i, 8, 2, 2), colour);
            }
        }
    }
}

fn ellipse(dc: HDC, rect: RECT, fill: Option<u32>, border: Option<(u32, i32)>) {
    unsafe {
        let brush = fill.map(|c| CreateSolidBrush(colorref(c)));
        let (pen, grow): (HGDIOBJ, i32) = match border {
            Some((colour, width)) => (CreatePen(PS_INSIDEFRAME, width, colorref(colour)).into(), 0),
            None => (GetStockObject(NULL_PEN), 1),
        };
        let old_brush = SelectObject(
            dc,
            brush.map_or_else(|| GetStockObject(NULL_BRUSH), Into::into),
        );
        let old_pen = SelectObject(dc, pen);
        let _ = Ellipse(
            dc,
            rect.left,
            rect.top,
            rect.right + grow,
            rect.bottom + grow,
        );
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        if let Some(brush) = brush {
            let _ = DeleteObject(brush.into());
        }
        if border.is_some() {
            let _ = DeleteObject(pen);
        }
    }
}

fn text(dc: HDC, font: HFONT, colour: u32, text: &str, mut rect: RECT, align: u32) {
    if text.is_empty() {
        return;
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font.into());
        SetTextColor(dc, colorref(colour));
        DrawTextW(
            dc,
            &mut wide,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX | DRAW_TEXT_FORMAT(align),
        );
        SelectObject(dc, old);
    }
}

fn inset(rect: RECT, by: i32) -> RECT {
    RECT {
        left: rect.left + by,
        top: rect.top + by,
        right: rect.right - by,
        bottom: rect.bottom - by,
    }
}

/// A dotted keyboard-focus ring in `colour` (DrawFocusRect inverts, which can vanish on
/// these fills).
fn focus_ring(dc: HDC, rect: RECT, colour: u32) {
    unsafe {
        let pen = CreatePen(PS_DOT, 1, colorref(colour));
        let old_pen = SelectObject(dc, pen.into());
        let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        let _ = Rectangle(dc, rect.left, rect.top, rect.right, rect.bottom);
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        let _ = DeleteObject(pen.into());
    }
}

/// Paints a mode card: a radio button drawn as a card with the mode's title and description.
fn paint_card(look: &Look, draw: &NMCUSTOMDRAW, mode: Mode) {
    let p = &look.palette;
    let s = |v| look.scale(v);
    let state = draw.uItemState;
    let has = |flag: NMCUSTOMDRAW_DRAW_STATE_FLAGS| state.0 & flag.0 != 0;
    let checked = send(draw.hdr.hwndFrom, BM_GETCHECK, 0, 0) == BST_CHECKED.0 as isize;
    let disabled = has(CDIS_DISABLED);
    let (width, height) = (draw.rc.right - draw.rc.left, draw.rc.bottom - draw.rc.top);
    let buffer = Buffer::new(draw.hdc, width, height);
    let dc = buffer.dc;
    let all = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    unsafe {
        FillRect(dc, &all, look.bg);
    }
    let accent = if disabled { p.disabled } else { p.accent };
    let border = if checked && disabled {
        // During a run the chosen card stays quiet; its solid pictogram still shows the choice.
        (p.line, s(2))
    } else if checked {
        (accent, s(2))
    } else if has(CDIS_HOT) && !disabled {
        (p.muted, s(1))
    } else {
        (p.line, s(1))
    };
    let fill = if checked && !disabled {
        p.select
    } else {
        p.surface
    };
    chamfer(dc, all, s(6), fill, Some(border));
    // The pictogram takes the radio's place: 14 by 10 cells of 2 px at 96 DPI.
    let unit = s(2).max(1);
    let colour = if checked { accent } else { p.muted };
    pictogram(
        dc,
        mode,
        s(16),
        (height - 10 * unit) / 2,
        unit,
        colour,
        checked,
    );
    let left = s(56);
    let title_colour = if disabled { p.disabled } else { p.text };
    text(
        dc,
        look.strong,
        title_colour,
        mode.title(),
        RECT {
            left,
            top: s(7),
            right: width - s(12),
            bottom: s(27),
        },
        DT_LEFT.0,
    );
    text(
        dc,
        look.body,
        if disabled { p.disabled } else { p.muted },
        mode.description(),
        RECT {
            left,
            top: s(26),
            right: width - s(12),
            bottom: s(45),
        },
        DT_LEFT.0,
    );
    if has(CDIS_FOCUS) && has(CDIS_SHOWKEYBOARDCUES) {
        focus_ring(dc, inset(all, s(4)), p.text);
    }
    buffer.finish(draw.hdc, draw.rc.left, draw.rc.top);
}

/// Paints the run bar: Start, Stop or Stopping, and what the run does.
fn paint_run_bar(look: &Look, draw: &NMCUSTOMDRAW) {
    let p = &look.palette;
    let s = |v| look.scale(v);
    let state = draw.uItemState;
    let has = |flag: NMCUSTOMDRAW_DRAW_STATE_FLAGS| state.0 & flag.0 != 0;
    let disabled = has(CDIS_DISABLED);
    let (width, height) = (draw.rc.right - draw.rc.left, draw.rc.bottom - draw.rc.top);
    let buffer = Buffer::new(draw.hdc, width, height);
    let dc = buffer.dc;
    let all = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    unsafe {
        FillRect(dc, &all, look.bg);
    }
    let hot = has(CDIS_HOT) && !disabled;
    let (fill, border, ink, detail_ink) = match look.run {
        RunState::Start if !disabled => (
            p.accent,
            hot.then_some((p.text, s(2))),
            p.on_accent,
            p.on_accent,
        ),
        // Hover changes the fill (to `bg`, a checked text pair); the amber border stays.
        RunState::Stop => (
            if hot { p.bg } else { p.surface },
            Some((p.accent, s(2))),
            p.accent,
            p.muted,
        ),
        RunState::Start | RunState::Stopping => {
            (p.surface, Some((p.line, s(1))), p.disabled, p.disabled)
        }
    };
    chamfer(dc, all, s(10), fill, border);
    // Pressed: the content moves down a pixel.
    let push = if has(CDIS_SELECTED) { s(1) } else { 0 };
    let middle = height / 2 + push;
    let glyph_left = s(22);
    let brush_pen = |colour: u32| unsafe {
        let brush = CreateSolidBrush(colorref(colour));
        let old_brush = SelectObject(dc, brush.into());
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        (brush, old_brush, old_pen)
    };
    match look.run {
        RunState::Start => unsafe {
            let (brush, old_brush, old_pen) = brush_pen(ink);
            let half = s(8);
            let points = [
                POINT {
                    x: glyph_left,
                    y: middle - half,
                },
                POINT {
                    x: glyph_left + s(14),
                    y: middle,
                },
                POINT {
                    x: glyph_left,
                    y: middle + half,
                },
            ];
            let _ = Polygon(dc, &points);
            SelectObject(dc, old_brush);
            SelectObject(dc, old_pen);
            let _ = DeleteObject(brush.into());
        },
        RunState::Stop => {
            let half = s(6);
            block(
                dc,
                rect_at(glyph_left, middle - half, 2 * half, 2 * half),
                ink,
            );
        }
        RunState::Stopping => {}
    }
    let label = match look.run {
        RunState::Start => "Start",
        RunState::Stop => "Stop",
        RunState::Stopping => "Stopping...",
    };
    let label_left = if look.run == RunState::Stopping {
        glyph_left
    } else {
        s(48)
    };
    text(
        dc,
        look.big,
        ink,
        label,
        RECT {
            left: label_left,
            top: push,
            right: s(200),
            bottom: height + push,
        },
        DT_LEFT.0,
    );
    // On Start, a picture of the run: the screen as an outline, the window inside it at its
    // true size. The numbers beside it say the same in words.
    let mut detail_right = width - s(20);
    let diagram = match (look.run, look.sizes) {
        (RunState::Start, Some((source, screen))) => {
            scale_diagram(source, screen, s(54), height - s(24))
        }
        _ => None,
    };
    if let Some(((ow, oh), (iw, ih))) = diagram {
        let line = s(2).max(1);
        let outer = rect_at(detail_right - ow, middle - oh / 2, ow, oh);
        frame(dc, outer, line, detail_ink);
        // The window sits where a picture starts, at the screen's top-left corner.
        block(
            dc,
            rect_at(outer.left, outer.top, iw.max(line * 2), ih.max(line * 2)),
            detail_ink,
        );
        detail_right = outer.left - s(12);
    }
    text(
        dc,
        look.body,
        detail_ink,
        &look.detail,
        RECT {
            left: s(150),
            top: push,
            right: detail_right,
            bottom: height + push,
        },
        DT_RIGHT.0,
    );
    if has(CDIS_FOCUS) && has(CDIS_SHOWKEYBOARDCUES) {
        focus_ring(dc, inset(all, s(5)), ink);
    }
    buffer.finish(draw.hdc, draw.rc.left, draw.rc.top);
}

/// The window's own background and the status dot.
fn paint_window(window: HWND) {
    let mut paint = PAINTSTRUCT::default();
    let dc = unsafe { BeginPaint(window, &mut paint) };
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut client) };
    LOOK.with(|cell| {
        let look = cell.borrow();
        let buffer = Buffer::new(dc, client.right.max(1), client.bottom.max(1));
        unsafe {
            FillRect(buffer.dc, &client, look.bg);
        }
        let p = &look.palette;
        let colour = match look.tone {
            Tone::Quiet => p.muted,
            Tone::Active => p.accent,
            Tone::Error => p.error,
        };
        let s = |v| look.scale(v);
        ellipse(
            buffer.dc,
            RECT {
                left: s(DOT.x),
                top: s(DOT.y),
                right: s(DOT.x + DOT.w),
                bottom: s(DOT.y + DOT.h),
            },
            Some(colour),
            None,
        );
        if look.log_shown {
            // A one-pixel frame in `line` around the log, just outside it.
            let frame = RECT {
                left: s(LOG.x) - 1,
                top: s(LOG.y) - 1,
                right: s(LOG.x + LOG.w) + 1,
                bottom: s(LOG.y + LOG.h) + 1,
            };
            round_rect(buffer.dc, frame, 0, p.surface, Some((p.line, 1)));
        }
        buffer.finish(dc, 0, 0);
    });
    unsafe {
        let _ = EndPaint(window, &paint);
    }
}

/// Colours for the labels, the status line, the hint and the read-only log.
fn static_colours(dc: HDC, control: HWND) -> LRESULT {
    LOOK.with(|cell| {
        let look = cell.borrow();
        let p = &look.palette;
        let (ink, background, brush) = if control == look.log_view {
            (p.text, p.surface, look.surface)
        } else if control == look.hint {
            (p.muted, p.bg, look.bg)
        } else if control == look.status && look.tone == Tone::Error {
            (p.error, p.bg, look.bg)
        } else {
            (p.text, p.bg, look.bg)
        };
        unsafe {
            SetTextColor(dc, colorref(ink));
            SetBkColor(dc, colorref(background));
        }
        LRESULT(brush.0 as isize)
    })
}

/// The drop-down lists of the combos.
fn list_colours(dc: HDC) -> LRESULT {
    LOOK.with(|cell| {
        let look = cell.borrow();
        unsafe {
            SetTextColor(dc, colorref(look.palette.text));
            SetBkColor(dc, colorref(look.palette.surface));
        }
        LRESULT(look.surface.0 as isize)
    })
}

/// Custom draw for the mode cards and the run bar. `None` leaves a control to Windows.
fn custom_draw(draw: &NMCUSTOMDRAW) -> Option<LRESULT> {
    let id = draw.hdr.idFrom as i32;
    let card = (ID_MODE..ID_MODE + Mode::ALL.len() as i32).contains(&id);
    if id != ID_START && !card {
        return None;
    }
    // Only prepaint: skipping the erase stage (CDDS_PREERASE) makes a button skip its
    // prepaint too, and nothing is drawn.
    if draw.dwDrawStage != CDDS_PREPAINT {
        return None;
    }
    LOOK.with(|cell| {
        let look = cell.try_borrow().ok()?;
        if card {
            paint_card(&look, draw, Mode::ALL[(id - ID_MODE) as usize]);
        } else {
            paint_run_bar(&look, draw);
        }
        Some(LRESULT(CDRF_SKIPDEFAULT as isize))
    })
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
                (ID_SHOW_LOG, BN_CLICKED) => {
                    with_app(|app| {
                        // The person's choice, saved; an error opening it is not.
                        let shown = !app.log_shown;
                        app.log_chosen = shown;
                        app.set_log_shown(shown);
                    });
                }
                (ID_WINDOWS, CBN_SELCHANGE) => {
                    with_app(App::selection_changed);
                }
                (id, BN_CLICKED) if (ID_MODE..ID_MODE + 3).contains(&id) => {
                    with_app(App::refresh_status);
                }
                // Enter presses the default button, unless it is off.
                (1, _) => {
                    with_app(|app| {
                        if unsafe { IsWindowEnabled(app.start) }.as_bool() {
                            app.toggle();
                        }
                    });
                }
                // Esc (IDCANCEL) does nothing on purpose: it must not stop a run or close.
                _ => {}
            }
            LRESULT(0)
        }
        WM_NOTIFY => {
            let header = unsafe { &*(l.0 as *const NMHDR) };
            if header.code == NM_CUSTOMDRAW
                && let Some(result) = custom_draw(unsafe { &*(l.0 as *const NMCUSTOMDRAW) })
            {
                return result;
            }
            default()
        }
        WM_HOTKEY if w.0 as i32 == HOTKEY => {
            with_app(|app| app.toggle_from(true));
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (w.0 & 0xFFFF) as u32 == WA_INACTIVE {
                // Remember which control had focus, to give it back on return.
                let focus = unsafe { GetFocus() };
                if !focus.is_invalid() && unsafe { IsChild(window, focus) }.as_bool() {
                    LAST_FOCUS.set(focus.0 as isize);
                }
                return default();
            }
            with_app(App::activated);
            let saved = HWND(LAST_FOCUS.get() as _);
            let target = if LAST_FOCUS.get() != 0
                && unsafe { IsWindow(Some(saved)) }.as_bool()
                && unsafe { IsWindowEnabled(saved) }.as_bool()
                && unsafe { IsWindowVisible(saved) }.as_bool()
            {
                Some(saved)
            } else {
                // The window list, or Stop while a run has the choices off.
                with_app(|app| {
                    if unsafe { IsWindowEnabled(app.windows_list) }.as_bool() {
                        app.windows_list
                    } else {
                        app.start
                    }
                })
            };
            match target {
                Some(control) if unsafe { SetFocus(Some(control)) }.is_ok() => LRESULT(0),
                _ => default(),
            }
        }
        WM_RELAYOUT => {
            with_app(|app| {
                app.dpi = unsafe { GetDpiForWindow(app.window) }.max(96);
                app.relayout();
                app.refresh_status();
            });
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
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_window(window);
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => static_colours(HDC(w.0 as _), HWND(l.0 as _)),
        WM_CTLCOLORLISTBOX => list_colours(HDC(w.0 as _)),
        // The corners around the standard push buttons.
        WM_CTLCOLORBTN => LOOK.with(|cell| LRESULT(cell.borrow().bg.0 as isize)),
        WM_SETTINGCHANGE => {
            let colours = l.0 != 0 && {
                let name = unsafe { PCWSTR(l.0 as *const u16).to_string() }.unwrap_or_default();
                name == "ImmersiveColorSet"
            };
            if colours || w.0 as u32 == SPI_SETHIGHCONTRAST.0 {
                with_app(App::apply_theme);
            }
            default()
        }
        WM_SYSCOLORCHANGE => {
            with_app(App::apply_theme);
            LRESULT(0)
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
            let done = with_app(|app| {
                app.dpi = dpi.max(96);
                app.relayout();
                app.refresh_status();
            });
            if done.is_none() {
                // Sent while the app state was busy (a resize crossing monitors): later.
                unsafe {
                    let _ = PostMessageW(Some(window), WM_RELAYOUT, WPARAM(0), LPARAM(0));
                }
            }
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
                    app.phase = Phase::Closing;
                    app.refresh_status();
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
