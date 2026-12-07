//! `threescale demo [--fps N] [--size WxH] [--seconds N]`: a window that draws moving bars
//! and a binary frame counter at an exact frame rate, so media mode (and x2) can be tried
//! without a video or a game. CI uses it as a source.

use std::sync::Once;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC, DeleteObject,
    FillRect, GdiFlush, GetDC, HBRUSH, HDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

/// The window title, which `threescale scale --window` can find.
pub const TITLE: &str = "ThreeScale demo";

/// Bars move this many pixels per second, so motion is the same at every frame rate.
const SPEED: f64 = 240.0;
const BAR_WIDTH: i32 = 24;
/// The frame counter: this many bits, each a square this many pixels wide.
const COUNTER_BITS: u32 = 16;
const BIT_SIZE: i32 = 12;

pub fn run(args: &[String]) -> Result<()> {
    let mut fps = 24.0f64;
    let mut size = (640i32, 360i32);
    let mut seconds: Option<f64> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = || iter.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--fps" => {
                fps = value()?
                    .parse()
                    .ok()
                    .filter(|f: &f64| f.is_finite() && (1.0..=500.0).contains(f))
                    .context("--fps must be a number from 1 to 500")?
            }
            "--size" => {
                let text = value()?;
                size = text
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    .filter(|&(w, h): &(i32, i32)| {
                        (64..=7680).contains(&w) && (64..=4320).contains(&h)
                    })
                    .with_context(|| {
                        format!("--size must be WxH, 64x64 to 7680x4320, got {text}")
                    })?
            }
            "--seconds" => {
                seconds = Some(
                    value()?
                        .parse()
                        .ok()
                        .filter(|s: &f64| s.is_finite() && *s > 0.0)
                        .context("--seconds must be a positive number")?,
                )
            }
            other => bail!("unknown argument {other}"),
        }
    }
    let window = create_window(size)?;
    println!(
        "{TITLE}: {}x{} at {fps} fps; close the window to stop",
        size.0, size.1
    );
    let started = Instant::now();
    let mut frame = 0u64;
    loop {
        if !pump() || seconds.is_some_and(|s| started.elapsed().as_secs_f64() >= s) {
            break;
        }
        draw(window, size, frame, fps);
        frame += 1;
        // Frame N is due at exactly N periods, whatever drawing cost: no drift.
        let due = started + Duration::from_secs_f64(frame as f64 / fps);
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
    }
    unsafe {
        let _ = DestroyWindow(window);
    }
    Ok(())
}

/// Handles pending messages. Returns false once the window was closed.
fn pump() -> bool {
    unsafe {
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            if message.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    true
}

fn draw(window: HWND, (width, height): (i32, i32), frame: u64, fps: f64) {
    unsafe {
        let screen = GetDC(Some(window));
        if screen.is_invalid() {
            return;
        }
        // Draw off screen and copy once, so the compositor never sees half a frame (which
        // a capture would report as an extra frame).
        let dc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let old = SelectObject(dc, bitmap.into());
        fill(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            0x30_20_20,
        );
        // Three bars sweeping right at the same speed, a third of the width apart.
        let travelled = (frame as f64 / fps * SPEED) as i64;
        let span = i64::from(width + BAR_WIDTH);
        for i in 0..3i64 {
            let x = ((travelled + i * span / 3) % span) as i32 - BAR_WIDTH;
            let top = BIT_SIZE * 2;
            fill(
                dc,
                RECT {
                    left: x,
                    top,
                    right: x + BAR_WIDTH,
                    bottom: height,
                },
                0xF0_F0_F0,
            );
        }
        // The frame number in binary, most significant bit first, so a capture can be checked.
        for bit in 0..COUNTER_BITS {
            let on = frame >> (COUNTER_BITS - 1 - bit) & 1 == 1;
            let left = bit as i32 * BIT_SIZE;
            fill(
                dc,
                RECT {
                    left,
                    top: 0,
                    right: left + BIT_SIZE,
                    bottom: BIT_SIZE,
                },
                if on { 0x00_FF_FF } else { 0x00_00_00 },
            );
        }
        let _ = BitBlt(screen, 0, 0, width, height, Some(dc), 0, 0, SRCCOPY);
        let _ = GdiFlush();
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(Some(window), screen);
    }
}

/// Fills `rect` with a 0xBBGGRR colour.
fn fill(dc: HDC, rect: RECT, colour: u32) {
    unsafe {
        let brush: HBRUSH = CreateSolidBrush(COLORREF(colour));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, w, l) },
    }
}

fn create_window((width, height): (i32, i32)) -> Result<HWND> {
    static REGISTER: Once = Once::new();
    let instance = unsafe { GetModuleHandleW(None) }?;
    REGISTER.call_once(|| unsafe {
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("ThreeScaleDemo"),
            ..Default::default()
        });
    });
    // The client area, not the frame, is the requested size.
    let style = WS_OVERLAPPEDWINDOW;
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    unsafe { AdjustWindowRect(&mut frame, style, false) }?;
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("ThreeScaleDemo"),
            w!("ThreeScale demo"),
            style | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            frame.right - frame.left,
            frame.bottom - frame.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .context("creating the demo window")?;
    pump();
    Ok(window)
}
