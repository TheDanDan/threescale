//! Window capture with Windows.Graphics.Capture. No injection: the system compositor
//! hands us each frame the target window presents.
//!
//! This first version copies each frame to the CPU (staging texture, then RGBA8).
//! That costs a few milliseconds at 1080p and is the simplest correct path; a GPU
//! shared-texture path replaces it once the pipeline is proven end to end.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, IsWindowVisible};
use windows::core::{BOOL, Interface, factory};

use crate::image::RgbaImage;

/// One captured frame and when the compositor presented it.
pub struct CapturedFrame {
    pub image: RgbaImage,
    /// When the compositor produced the frame: QueryPerformanceCounter-based system time,
    /// in 100 ns units. Steady, so it paces well, but it can be slightly ahead of the
    /// moment the frame reaches us.
    pub system_time: i64,
    /// When `next_frame` received the frame, on the same clock. Latency is measured from here.
    pub arrived: i64,
}

pub struct WindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: (i32, i32),
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl WindowCapture {
    pub fn is_supported() -> bool {
        GraphicsCaptureSession::IsSupported().unwrap_or(false)
    }

    /// Captures one window.
    pub fn new(window: HWND) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item =
            unsafe { interop.CreateForWindow(window) }.context("the window cannot be captured")?;
        Self::from_item(item)
    }

    /// Captures a whole monitor, as it appears on screen.
    pub fn monitor(monitor: HMONITOR) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item = unsafe { interop.CreateForMonitor(monitor) }
            .context("the monitor cannot be captured")?;
        Self::from_item(item)
    }

    fn from_item(item: GraphicsCaptureItem) -> Result<Self> {
        ensure!(
            Self::is_supported(),
            "Windows.Graphics.Capture is not supported on this system"
        );
        let (device, context) = d3d11_device()?;
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt_device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;

        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        // We draw our own cursor at output resolution, and the yellow border would end up in the game image.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;
        Ok(Self {
            device,
            context,
            winrt_device,
            pool,
            session,
            size: (size.Width, size.Height),
            staging: None,
        })
    }

    /// Waits up to `timeout` for the next frame the window presents.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Ok(frame) = self.pool.TryGetNextFrame() {
                let arrived = crate::overlay::now_100ns();
                return self.read(&frame, arrived).map(Some);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn read(
        &mut self,
        frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
        arrived: i64,
    ) -> Result<CapturedFrame> {
        let content = frame.ContentSize()?;
        if (content.Width, content.Height) != self.size {
            // The window was resized: rebuild the pool at the new size; this frame is still valid.
            self.size = (content.Width, content.Height);
            self.pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content,
            )?;
        }
        let TimeSpan {
            duration: system_time,
        } = frame.SystemRelativeTime()?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (width, height) = (
            desc.Width.min(content.Width as u32),
            desc.Height.min(content.Height as u32),
        );
        let staging = self.staging(desc.Width, desc.Height)?;

        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        unsafe {
            self.context.CopyResource(&staging, &texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            for y in 0..height as usize {
                let row = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                    width as usize * 4,
                );
                // BGRA to RGBA, opaque.
                pixels.extend(
                    row.as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|p| [p[2], p[1], p[0], 255]),
                );
            }
            self.context.Unmap(&staging, 0);
        }
        Ok(CapturedFrame {
            image: RgbaImage::new(width, height, pixels)?,
            system_time,
            arrived,
        })
    }

    fn staging(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        if let Some((texture, w, h)) = &self.staging
            && (*w, *h) == (width, height)
        {
            return Ok(texture.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
        let texture = texture.context("CreateTexture2D returned no texture")?;
        self.staging = Some((texture.clone(), width, height));
        Ok(texture)
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .or_else(|_| unsafe {
        // No hardware adapter (CI): WARP still supports capture.
        D3D11CreateDevice(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    })
    .context("creating a D3D11 device for capture")?;
    Ok((
        device.context("no D3D11 device")?,
        context.context("no D3D11 context")?,
    ))
}

/// Visible top-level windows whose title contains `needle` (case-insensitive). If any
/// title equals `needle` (case-insensitive), only those are returned, so a title that is
/// part of a longer one ("Notepad" inside "Notepad++") can still be picked.
pub fn find_windows(needle: &str) -> Vec<(HWND, String)> {
    struct Search {
        needle: String,
        found: Vec<(HWND, String)>,
    }
    unsafe extern "system" fn visit(window: HWND, state: LPARAM) -> BOOL {
        let search = unsafe { &mut *(state.0 as *mut Search) };
        let mut buffer = [0u16; 512];
        let len = unsafe { GetWindowTextW(window, &mut buffer) } as usize;
        let title = String::from_utf16_lossy(&buffer[..len]);
        if unsafe { IsWindowVisible(window) }.as_bool()
            && !title.is_empty()
            && title.to_lowercase().contains(&search.needle)
        {
            search.found.push((window, title));
        }
        BOOL(1)
    }
    let mut search = Search {
        needle: needle.to_lowercase(),
        found: Vec::new(),
    };
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize)) };
    prefer_exact(search.found, needle)
}

/// Keeps only exact (case-insensitive) title matches when there are any.
pub fn prefer_exact<T>(found: Vec<(T, String)>, needle: &str) -> Vec<(T, String)> {
    let needle = needle.to_lowercase();
    if found
        .iter()
        .any(|(_, title)| title.to_lowercase() == needle)
    {
        found
            .into_iter()
            .filter(|(_, title)| title.to_lowercase() == needle)
            .collect()
    } else {
        found
    }
}

/// Fails unless frames keep arriving with increasing timestamps.
pub fn check_timestamps(frames: &[CapturedFrame]) -> Result<()> {
    for pair in frames.windows(2) {
        if pair[1].system_time <= pair[0].system_time {
            bail!(
                "capture timestamps went backwards: {} then {}",
                pair[0].system_time,
                pair[1].system_time
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exact_title_wins_over_longer_titles_containing_it() {
        let found = vec![
            (1, "Notepad".to_string()),
            (2, "Notepad++".to_string()),
            (3, "Untitled - Notepad".to_string()),
        ];
        assert_eq!(
            prefer_exact(found.clone(), "notepad"),
            vec![(1, "Notepad".to_string())]
        );
        assert_eq!(prefer_exact(found.clone(), "note").len(), 3);
    }
    use windows::Win32::Foundation::{COLORREF, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    static mut COLOUR: (u8, u8, u8) = (200, 40, 90);

    unsafe extern "system" fn window_proc(
        window: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_PAINT {
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &mut paint);
                let (r, g, b) = COLOUR;
                let brush = CreateSolidBrush(COLORREF(
                    u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16,
                ));
                let mut rect = RECT::default();
                let _ = GetClientRect(window, &mut rect);
                FillRect(dc, &rect, brush);
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(window, &paint);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(window, message, w, l) }
    }

    fn pump() {
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    fn test_window() -> HWND {
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("ThreeScaleCaptureTest"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("ThreeScaleCaptureTest"),
                w!("ThreeScale capture test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                320,
                240,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            let _ = ShowWindow(window, SW_SHOW);
            pump();
            window
        }
    }

    #[test]
    fn captures_what_a_window_paints_with_increasing_timestamps() {
        assert!(
            WindowCapture::is_supported(),
            "Windows.Graphics.Capture unsupported on this machine"
        );
        let window = test_window();
        let mut capture = WindowCapture::new(window).unwrap();
        let mut frames = Vec::new();
        for (i, colour) in [(200, 40, 90), (20, 180, 60), (30, 60, 220)]
            .into_iter()
            .enumerate()
        {
            unsafe {
                COLOUR = colour;
                let _ = InvalidateRect(Some(window), None, true);
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                pump();
                let frame = capture.next_frame(Duration::from_millis(50)).unwrap();
                if let Some(frame) = frame {
                    let (w, h) = (frame.image.width as usize, frame.image.height as usize);
                    let centre = ((h / 2) * w + w / 2) * 4;
                    let pixel = &frame.image.pixels[centre..centre + 3];
                    if pixel == [colour.0, colour.1, colour.2] {
                        frames.push(frame);
                        break;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "colour {i} {colour:?} never reached the capture"
                );
            }
        }
        check_timestamps(&frames).unwrap();
        unsafe {
            let _ = DestroyWindow(window);
        }
    }
}
