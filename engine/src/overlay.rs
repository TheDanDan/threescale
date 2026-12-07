//! The output: a borderless, topmost, click-through window over the game's monitor,
//! presented with a flip-model swap chain on the engine's D3D12 queue. Mouse and
//! keyboard input fall through to the game underneath.

use std::sync::Once;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

use crate::gpu::{Buffer, Finish, Gpu};
use crate::layout::{Rect, row_pitch};
use crate::media::FrameStats;
use crate::scale::{Scaler, Scaling, Target};

/// Three, so one frame can be rendered ahead (paced frame generation) while another is
/// still on screen and a third waits for its vblank.
const BACK_BUFFERS: u32 = 3;

pub struct Overlay {
    window: HWND,
    swap_chain: IDXGISwapChain3,
    back_buffers: Vec<ID3D12Resource>,
    width: u32,
    height: u32,
    pitch: u32,
    output: Buffer,
    scaling: Scaling,
    /// Signalled when the swap chain can take another frame, for a paced overlay.
    waitable: Option<HANDLE>,
}

impl Overlay {
    /// Covers the whole monitor that `target` is on.
    pub fn over_monitor_of(gpu: &Gpu, target: HWND) -> Result<Self> {
        Self::at_with(gpu, monitor_area(target)?, false)
    }

    /// Like [`Overlay::over_monitor_of`], with at most one frame queued and a
    /// [`Overlay::wait_for_frame`] that returns once the swap chain can take another: the
    /// caller renders one frame per refresh, each for a vblank it can predict.
    pub fn over_monitor_of_paced(gpu: &Gpu, target: HWND) -> Result<Self> {
        Self::at_with(gpu, monitor_area(target)?, true)
    }

    /// Covers `area`, in physical screen pixels.
    pub fn at(gpu: &Gpu, area: RECT) -> Result<Self> {
        Self::at_with(gpu, area, false)
    }

    fn at_with(gpu: &Gpu, area: RECT, paced: bool) -> Result<Self> {
        make_dpi_aware();
        let width = (area.right - area.left) as u32;
        let height = (area.bottom - area.top) as u32;
        let window = create_window(area)?;

        let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_BACK_BUFFER,
            BufferCount: BACK_BUFFERS,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: if paced {
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32
            } else {
                0
            },
            ..Default::default()
        };
        let swap_chain: IDXGISwapChain3 =
            unsafe { factory.CreateSwapChainForHwnd(&gpu.queue, window, &desc, None, None) }
                .context("creating the overlay swap chain")?
                .cast()?;
        // We own the window; stop DXGI from turning Alt+Enter into exclusive fullscreen.
        unsafe { factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER) }?;
        let back_buffers = (0..BACK_BUFFERS)
            .map(|i| unsafe { swap_chain.GetBuffer::<ID3D12Resource>(i) })
            .collect::<windows::core::Result<Vec<_>>>()?;
        let waitable = if paced {
            unsafe { swap_chain.SetMaximumFrameLatency(1) }
                .context("limiting the overlay to one queued frame")?;
            Some(unsafe { swap_chain.GetFrameLatencyWaitableObject() })
        } else {
            None
        };
        let pitch = row_pitch(width);
        Ok(Self {
            window,
            swap_chain,
            back_buffers,
            width,
            height,
            pitch,
            output: gpu.buffer(u64::from(pitch) * u64::from(height))?,
            scaling: Scaling::new(gpu)?,
            waitable,
        })
    }

    pub fn window(&self) -> HWND {
        self.window
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Where a `source`-sized frame lands on this overlay with `scaler`.
    pub fn placement(&self, source: (u32, u32), scaler: Scaler) -> Rect {
        scaler.placement(source, (self.width, self.height))
    }

    /// Scales `frame` (packed RGBA8, `size` pixels) onto the overlay with `scaler` and
    /// presents it on the next vblank. Returns the time of the present call, in 100 ns
    /// ticks of the same clock as capture timestamps.
    pub fn present(
        &mut self,
        gpu: &mut Gpu,
        frame: &Buffer,
        size: (u32, u32),
        scaler: Scaler,
    ) -> Result<i64> {
        self.render(gpu, frame, size, scaler)?;
        self.flip()
    }

    /// Scales `frame` into the next back buffer without showing it, so a paced frame can
    /// be prepared ahead and shown at the right moment with [`Overlay::flip`].
    pub fn render(
        &mut self,
        gpu: &mut Gpu,
        frame: &Buffer,
        size: (u32, u32),
        scaler: Scaler,
    ) -> Result<()> {
        let index = unsafe { self.swap_chain.GetCurrentBackBufferIndex() } as usize;
        let (output, texture) = (&self.output, &self.back_buffers[index]);
        let (width, height, pitch) = (self.width, self.height, self.pitch);
        let target = Target {
            buffer: output,
            size: (width, height),
            pitch_pixels: pitch / 4,
        };
        self.scaling
            .with_dispatches(gpu, frame, size, scaler, target, |gpu, dispatches| {
                gpu.record_and_wait(
                    dispatches,
                    Finish::CopyToTexture {
                        source: output,
                        texture,
                        width,
                        height,
                        row_pitch: pitch,
                    },
                )
            })
    }

    /// The latest present the display has shown, as (present count, vblank time on the
    /// capture clock), from DXGI's frame statistics. `None` until DXGI has any.
    pub fn last_displayed(&self) -> Option<(u32, i64)> {
        let mut stats = DXGI_FRAME_STATISTICS::default();
        unsafe { self.swap_chain.GetFrameStatistics(&mut stats) }.ok()?;
        (stats.SyncQPCTime > 0).then(|| (stats.PresentCount, qpc_to_100ns(stats.SyncQPCTime)))
    }

    /// For a paced overlay: waits up to `timeout_ms` until the swap chain can take another
    /// frame. Returns whether it can. An overlay that is not paced never waits.
    pub fn wait_for_frame(&self, timeout_ms: u32) -> bool {
        match self.waitable {
            Some(handle) => {
                (unsafe { WaitForSingleObjectEx(handle, timeout_ms, true) }) == WAIT_OBJECT_0
            }
            None => true,
        }
    }

    /// DXGI's statistics for the last present the display showed, if it has any.
    pub fn frame_statistics(&self) -> Option<FrameStats> {
        let mut stats = DXGI_FRAME_STATISTICS::default();
        unsafe { self.swap_chain.GetFrameStatistics(&mut stats) }.ok()?;
        (stats.SyncQPCTime > 0).then(|| FrameStats {
            present_count: stats.PresentCount,
            refresh_count: stats.SyncRefreshCount,
            vblank: qpc_to_100ns(stats.SyncQPCTime),
        })
    }

    /// The number the next [`Overlay::flip`] will have in [`FrameStats::present_count`].
    pub fn next_present_count(&self) -> Option<u32> {
        unsafe { self.swap_chain.GetLastPresentCount() }
            .ok()
            .map(|count| count.wrapping_add(1))
    }

    /// Shows the last rendered back buffer on the next vblank. Returns the time of the
    /// present call on the capture clock.
    pub fn flip(&mut self) -> Result<i64> {
        unsafe { self.swap_chain.Present(1, DXGI_PRESENT(0)) }
            .ok()
            .context("Present failed")?;
        Ok(now_100ns())
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            if let Some(handle) = self.waitable {
                let _ = CloseHandle(handle);
            }
            let _ = DestroyWindow(self.window);
        }
    }
}

/// The capture clock: QueryPerformanceCounter in 100 ns ticks, the same base as
/// `Direct3D11CaptureFrame::SystemRelativeTime`.
pub fn now_100ns() -> i64 {
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    qpc_to_100ns(counter)
}

/// Converts a raw QueryPerformanceCounter value to capture-clock ticks.
pub fn qpc_to_100ns(counter: i64) -> i64 {
    let mut frequency = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(counter) * 10_000_000 / i128::from(frequency.max(1))) as i64
}

/// The display refresh period in capture-clock ticks, from the compositor. `None` if
/// the compositor will not say; callers should then assume 60 Hz.
pub fn refresh_period() -> Option<i64> {
    let mut info = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok()?;
    let mut frequency = 0i64;
    unsafe { QueryPerformanceFrequency(&mut frequency) }.ok()?;
    let period = i128::from(info.qpcRefreshPeriod) * 10_000_000 / i128::from(frequency.max(1));
    (period > 0).then_some(period as i64)
}

/// Handles pending window messages for every window on this thread.
pub fn pump_messages() {
    unsafe {
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// The area of the monitor that `target` is on, in physical screen pixels.
fn monitor_area(target: HWND) -> Result<RECT> {
    make_dpi_aware();
    let monitor = unsafe { MonitorFromWindow(target, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .ok()
        .context("GetMonitorInfoW failed")?;
    Ok(info.rcMonitor)
}

fn make_dpi_aware() {
    static ONCE: Once = Once::new();
    // Without this, window and monitor rectangles are in scaled pixels on high-DPI displays
    // and the overlay would be blurry. Fails harmlessly if the manifest already set it.
    ONCE.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(window, message, w, l) },
    }
}

fn create_window(area: RECT) -> Result<HWND> {
    static REGISTER: Once = Once::new();
    let instance = unsafe { GetModuleHandleW(None) }?;
    REGISTER.call_once(|| unsafe {
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("ThreeScaleOverlay"),
            ..Default::default()
        });
    });
    // Layered + transparent makes the window click-through; no-redirection-bitmap lets the
    // flip-model swap chain own the surface; tool window keeps it off the taskbar and Alt+Tab.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_NOREDIRECTIONBITMAP,
            w!("ThreeScaleOverlay"),
            w!("ThreeScale"),
            WS_POPUP,
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .context("creating the overlay window")?;
    unsafe {
        SetLayeredWindowAttributes(window, Default::default(), 255, LWA_ALPHA)?;
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
    }
    pump_messages();
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::WindowCapture;
    use crate::gpu::AdapterChoice;
    use std::time::{Duration, Instant};

    #[test]
    fn presented_frames_reach_the_screen_letterboxed() {
        let mut gpu = Gpu::new(AdapterChoice::Any).unwrap();
        let area = RECT {
            left: 60,
            top: 60,
            right: 60 + 256,
            bottom: 60 + 256,
        };
        let mut overlay = Overlay::at(&gpu, area).unwrap();
        // A 2x1 frame: red on the left, blue on the right. On a square overlay it is
        // letterboxed to 256x128 with black bars above and below.
        let pixels = [0xff00_00ffu32, 0xffff_0000];
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        let frame = gpu.upload(&bytes).unwrap();
        assert_eq!(
            overlay.placement((2, 1), Scaler::Nearest),
            Rect {
                x: 0,
                y: 64,
                width: 256,
                height: 128
            }
        );

        // Windows.Graphics.Capture will not capture a click-through tool window, so read
        // the whole monitor and look at the overlay's area: this is what the user sees.
        let monitor = unsafe { MonitorFromWindow(overlay.window(), MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        assert!(unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool());
        let origin = (
            (area.left - info.rcMonitor.left) as u32,
            (area.top - info.rcMonitor.top) as u32,
        );
        let mut capture = WindowCapture::monitor(monitor).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            overlay
                .present(&mut gpu, &frame, (2, 1), Scaler::Nearest)
                .unwrap();
            pump_messages();
            if let Some(shot) = capture.next_frame(Duration::from_millis(50)).unwrap() {
                let image = &shot.to_image().unwrap();
                let at = |x: u32, y: u32| {
                    let (x, y) = (origin.0 + x, origin.1 + y);
                    let i = ((y * image.width + x) * 4) as usize;
                    [image.pixels[i], image.pixels[i + 1], image.pixels[i + 2]]
                };
                if image.width >= origin.0 + 256
                    && image.height >= origin.1 + 256
                    && at(64, 128) == [255, 0, 0]
                    && at(192, 128) == [0, 0, 255]
                    && at(128, 20) == [0, 0, 0]
                    && at(128, 236) == [0, 0, 0]
                {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the presented frame never showed up correctly"
            );
        }
    }

    #[test]
    fn the_overlay_does_not_take_mouse_clicks() {
        let gpu = Gpu::new(AdapterChoice::Any).unwrap();
        let overlay = Overlay::at(
            &gpu,
            RECT {
                left: 400,
                top: 60,
                right: 500,
                bottom: 160,
            },
        )
        .unwrap();
        let style = unsafe { GetWindowLongPtrW(overlay.window(), GWL_EXSTYLE) } as u32;
        assert!(style & WS_EX_TRANSPARENT.0 != 0 && style & WS_EX_LAYERED.0 != 0);
        let hit = unsafe {
            SendMessageW(
                overlay.window(),
                WM_NCHITTEST,
                None,
                Some(LPARAM(((110 << 16) | 450) as isize)),
            )
        };
        assert_eq!(hit.0, HTTRANSPARENT as isize);
    }
}
