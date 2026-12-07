//! Window capture with Windows.Graphics.Capture. No injection: the system compositor
//! hands us each frame the target window presents.
//!
//! Two ways to get a frame to the GPU device that scales it:
//!
//! - **On the GPU** ([`WindowCapture::for_gpu`]). The capture's D3D11 device sits on the
//!   same adapter as the D3D12 device. Each frame is copied into a texture both devices
//!   share, D3D11 signals a fence both share, and D3D12 waits for that fence, copies the
//!   texture into a buffer and unpacks BGRA to RGBA there. No pixel touches the CPU.
//! - **Through the CPU** ([`WindowCapture::new`], and the fallback when sharing does not
//!   work). Each frame is read back to RGBA8 on the CPU, then uploaded.
//!
//! The two devices never use the shared texture at once: D3D11 writes it only inside
//! `next_frame`, and D3D12 reads it only inside `CapturedFrame::load_into`, which waits
//! for the GPU before it returns. A frame must therefore be loaded before the next call
//! to `next_frame`; a frame that is never loaded is simply dropped.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HMODULE, HWND, LPARAM, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Fence, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_SHARED_RESOURCE_READ,
    DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1, IDXGIDevice, IDXGIFactory4, IDXGIResource1,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, IsWindowVisible};
use windows::core::{BOOL, Interface, PCWSTR, factory};

use crate::gpu::{Buffer, Gpu};
use crate::image::RgbaImage;

/// Setting this to `1` keeps every capture on the CPU path, to compare the two or to work
/// around a driver that shares textures badly.
pub const CPU_CAPTURE_VARIABLE: &str = "THREESCALE_CPU_CAPTURE";

/// How long the CPU waits for the capture device's own copy before calling it stuck.
const COPY_TIMEOUT_MS: u32 = 2000;

/// One captured frame and when the compositor presented it.
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// When the compositor produced the frame: QueryPerformanceCounter-based system time,
    /// in 100 ns units. Steady, so it paces well, but it can be slightly ahead of the
    /// moment the frame reaches us.
    pub system_time: i64,
    /// When `next_frame` received the frame, on the same clock. Latency is measured from here.
    pub arrived: i64,
    pixels: Pixels,
}

enum Pixels {
    Cpu(RgbaImage),
    /// In the shared texture, as the copy that `sequence` marks on the shared fence.
    Gpu {
        bridge: Rc<Bridge>,
        sequence: u64,
    },
}

impl CapturedFrame {
    /// Bytes of the frame as tight RGBA8.
    pub fn bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }

    /// Whether the pixels are still on the GPU.
    pub fn on_gpu(&self) -> bool {
        matches!(self.pixels, Pixels::Gpu { .. })
    }

    /// Puts the frame into `buffer` as tight RGBA8, alpha 255, and waits until it is there.
    /// A frame on the GPU must be loaded with the device the capture was made for, and
    /// before the capture's next `next_frame`.
    pub fn load_into(&self, gpu: &mut Gpu, buffer: &Buffer) -> Result<()> {
        match &self.pixels {
            Pixels::Cpu(image) => gpu.upload_into(buffer, &image.pixels),
            Pixels::Gpu { bridge, sequence } => {
                // D3D12 hands out one device per adapter, so the same adapter means the
                // device the texture and fence were opened on.
                ensure!(
                    (bridge.luid.LowPart, bridge.luid.HighPart)
                        == (gpu.luid.LowPart, gpu.luid.HighPart),
                    "the frame was captured for a GPU on another adapter"
                );
                let shared = bridge.current(*sequence)?;
                gpu.load_bgra_texture(
                    (&bridge.fence12, *sequence),
                    &shared.texture12,
                    (self.width, self.height),
                    buffer,
                )
            }
        }
    }

    /// The frame as RGBA8 on the CPU. For tests and the `capture` command: a frame on the
    /// GPU is read back, which is slow, and only until the next `next_frame`.
    pub fn to_image(&self) -> Result<RgbaImage> {
        match &self.pixels {
            Pixels::Cpu(image) => Ok(image.clone()),
            Pixels::Gpu { bridge, sequence } => {
                let shared = bridge.current(*sequence)?;
                let _turn = bridge.software.then(crate::gpu::warp_turn);
                read_texture(
                    &bridge.device,
                    &bridge.context,
                    &mut bridge.staging.borrow_mut(),
                    &shared.texture11,
                    (self.width, self.height),
                )
            }
        }
    }
}

pub struct WindowCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: (i32, i32),
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    bridge: Option<Rc<Bridge>>,
    path: String,
    /// A change of path during the run, for the caller's log.
    notice: Option<String>,
}

impl WindowCapture {
    pub fn is_supported() -> bool {
        GraphicsCaptureSession::IsSupported().unwrap_or(false)
    }

    /// Captures one window through the CPU.
    pub fn new(window: HWND) -> Result<Self> {
        let (device, context) = d3d11_device()?;
        Self::start(window_item(window)?, device, context, None, cpu_path(None))
    }

    /// Captures one window straight into `gpu`'s memory when the adapter can share a texture
    /// and a fence with it, otherwise through the CPU. [`WindowCapture::path`] says which.
    pub fn for_gpu(window: HWND, gpu: &mut Gpu) -> Result<Self> {
        let item = window_item(window)?;
        if std::env::var(CPU_CAPTURE_VARIABLE).is_ok_and(|v| v == "1") {
            let (device, context) = d3d11_device()?;
            let path = cpu_path(Some(format!("{CPU_CAPTURE_VARIABLE}=1")));
            return Self::start(item, device, context, None, path);
        }
        let reason = match Bridge::new(gpu) {
            Ok(bridge) => {
                let bridge = Rc::new(bridge);
                let path = format!("on the GPU ({})", gpu.adapter_name);
                match Self::start(
                    item.clone(),
                    bridge.device.clone(),
                    bridge.context.clone(),
                    Some(bridge),
                    path,
                ) {
                    Ok(capture) => return Ok(capture),
                    Err(e) => format!("capturing with a device on {}: {e:#}", gpu.adapter_name),
                }
            }
            Err(e) => format!("{e:#}"),
        };
        let (device, context) = d3d11_device()?;
        Self::start(item, device, context, None, cpu_path(Some(reason)))
    }

    /// Captures a whole monitor, as it appears on screen, through the CPU.
    pub fn monitor(monitor: HMONITOR) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item = unsafe { interop.CreateForMonitor(monitor) }
            .context("the monitor cannot be captured")?;
        let (device, context) = d3d11_device()?;
        Self::start(item, device, context, None, cpu_path(None))
    }

    /// How frames reach the GPU: "on the GPU (adapter)" or "through the CPU" with the reason.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether frames stay on the GPU.
    pub fn on_gpu(&self) -> bool {
        self.bridge.is_some()
    }

    /// Puts `frame` into `buffer` (see [`CapturedFrame::load_into`]). If a frame on the GPU
    /// fails to load, it is read through the CPU instead and the capture stays on the CPU
    /// path from then on, with a notice; the run goes on rather than ending.
    pub fn load(&mut self, frame: &CapturedFrame, gpu: &mut Gpu, buffer: &Buffer) -> Result<()> {
        match frame.load_into(gpu, buffer) {
            Ok(()) => Ok(()),
            Err(e) if frame.on_gpu() && self.bridge.is_some() => {
                self.fall_back(format!("loading a frame on the GPU failed: {e:#}"));
                gpu.upload_into(buffer, &frame.to_image()?.pixels)
            }
            Err(e) => Err(e),
        }
    }

    fn fall_back(&mut self, reason: String) {
        self.path = cpu_path(Some(reason));
        self.notice = Some(format!("capture now goes {}", self.path));
        self.bridge = None;
    }

    /// Set once when the capture had to leave the GPU path during the run, and says why.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn start(
        item: GraphicsCaptureItem,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        bridge: Option<Rc<Bridge>>,
        path: String,
    ) -> Result<Self> {
        ensure!(
            Self::is_supported(),
            "Windows.Graphics.Capture is not supported on this system"
        );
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
            bridge,
            path,
            notice: None,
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

    fn read(&mut self, frame: &Direct3D11CaptureFrame, arrived: i64) -> Result<CapturedFrame> {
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
            desc.Width.min(content.Width.max(0) as u32),
            desc.Height.min(content.Height.max(0) as u32),
        );
        let frame = |pixels| CapturedFrame {
            width,
            height,
            system_time,
            arrived,
            pixels,
        };
        if width == 0 || height == 0 {
            return Ok(frame(Pixels::Cpu(RgbaImage::new(0, 0, Vec::new())?)));
        }
        if let Some(bridge) = &self.bridge {
            match bridge.copy_in(&texture, (width, height)) {
                Ok(sequence) => {
                    return Ok(frame(Pixels::Gpu {
                        bridge: bridge.clone(),
                        sequence,
                    }));
                }
                Err(e) => {
                    // Sharing stopped working (say, a new texture after a resize could not be
                    // shared): carry on through the CPU with the same device.
                    self.fall_back(format!("the GPU copy failed during the run: {e:#}"));
                }
            }
        }
        let image = read_texture(
            &self.device,
            &self.context,
            &mut self.staging,
            &texture,
            (width, height),
        )?;
        Ok(frame(Pixels::Cpu(image)))
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn window_item(window: HWND) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForWindow(window) }.context("the window cannot be captured")
}

fn cpu_path(reason: Option<String>) -> String {
    match reason {
        Some(reason) => format!("through the CPU ({reason})"),
        None => "through the CPU".to_string(),
    }
}

/// Reads the top-left `width` x `height` of a BGRA8 texture as RGBA8, alpha 255.
fn read_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    staging: &mut Option<(ID3D11Texture2D, u32, u32)>,
    texture: &ID3D11Texture2D,
    (width, height): (u32, u32),
) -> Result<RgbaImage> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    ensure!(
        width <= desc.Width && height <= desc.Height,
        "{width}x{height} is larger than the {}x{} texture",
        desc.Width,
        desc.Height
    );
    if staging
        .as_ref()
        .is_none_or(|(_, w, h)| (*w, *h) != (desc.Width, desc.Height))
    {
        let texture = create_texture(
            device,
            (desc.Width, desc.Height),
            D3D11_USAGE_STAGING,
            0,
            D3D11_CPU_ACCESS_READ.0 as u32,
            0,
        )?;
        *staging = Some((texture, desc.Width, desc.Height));
    }
    let staging = &staging.as_ref().unwrap().0;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    unsafe {
        context.CopyResource(staging, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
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
        context.Unmap(staging, 0);
    }
    RgbaImage::new(width, height, pixels)
}

fn create_texture(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    usage: D3D11_USAGE,
    bind: u32,
    cpu_access: u32,
    misc: u32,
) -> Result<ID3D11Texture2D> {
    create_texture_with(device, (width, height), usage, bind, cpu_access, misc, None)
}

#[allow(clippy::too_many_arguments)]
fn create_texture_with(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    usage: D3D11_USAGE,
    bind: u32,
    cpu_access: u32,
    misc: u32,
    initial: Option<&[u8]>,
) -> Result<ID3D11Texture2D> {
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
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu_access,
        MiscFlags: misc,
    };
    let data = initial.map(|bytes| D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    });
    let mut texture = None;
    unsafe {
        device.CreateTexture2D(
            &desc,
            data.as_ref().map(|d| d as *const _),
            Some(&mut texture),
        )
    }?;
    texture.context("CreateTexture2D returned no texture")
}

/// What lets D3D11 hand frames to D3D12 without the CPU: a device on the D3D12 device's
/// adapter, a texture both devices open, and a fence both devices open.
struct Bridge {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    context4: ID3D11DeviceContext4,
    fence: ID3D11Fence,
    device12: ID3D12Device,
    luid: windows::Win32::Foundation::LUID,
    fence12: ID3D12Fence,
    /// On WARP, the copy finishes before `next_frame` returns, so the two software
    /// devices never run at the same time (see `gpu::WARP_SUBMISSIONS`).
    software: bool,
    shared: RefCell<Option<Rc<SharedTexture>>>,
    /// The fence value of the last copy into `shared`. Values only grow, over the
    /// capture's whole life, so a wait is never on a value that was already used.
    latest: Cell<u64>,
    /// For `CapturedFrame::to_image`.
    staging: RefCell<Option<(ID3D11Texture2D, u32, u32)>>,
}

struct SharedTexture {
    texture11: ID3D11Texture2D,
    texture12: ID3D12Resource,
    size: (u32, u32),
}

impl Bridge {
    /// Builds the bridge, then sends one small known frame across and reads it back: a
    /// texture or fence can open on both sides and still not work, and this finds out
    /// before the run relies on it.
    fn new(gpu: &mut Gpu) -> Result<Self> {
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }?;
        let adapter: IDXGIAdapter1 =
            unsafe { factory.EnumAdapterByLuid(gpu.luid) }.context("finding the GPU's adapter")?;
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .context("creating a D3D11 device on the GPU's adapter")?;
        let device: ID3D11Device = device.context("no D3D11 device")?;
        let context: ID3D11DeviceContext = context.context("no D3D11 context")?;
        // The free-threaded frame pool uses the device from its own threads.
        let _ = unsafe {
            context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true)
        };
        let context4: ID3D11DeviceContext4 = context
            .cast()
            .context("the D3D11 device has no fences (ID3D11DeviceContext4)")?;
        let device5: ID3D11Device5 = device
            .cast()
            .context("the D3D11 device has no fences (ID3D11Device5)")?;
        let mut fence: Option<ID3D11Fence> = None;
        unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence) }
            .context("creating a shared D3D11 fence")?;
        let fence = fence.context("no D3D11 fence")?;
        let fence12: ID3D12Fence = unsafe {
            let handle = fence
                .CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
                .context("sharing the D3D11 fence")?;
            let mut opened = None;
            let result = gpu.device.OpenSharedHandle(handle, &mut opened);
            let _ = CloseHandle(handle);
            result.context("opening the shared fence in D3D12")?;
            opened.context("no shared fence")?
        };
        gpu.prepare_unpack()?;
        let bridge = Self {
            device,
            context,
            context4,
            fence,
            device12: gpu.device.clone(),
            luid: gpu.luid,
            fence12,
            software: gpu.software(),
            shared: RefCell::new(None),
            latest: Cell::new(0),
            staging: RefCell::new(None),
        };
        bridge.probe(gpu).context("checking the shared texture")?;
        Ok(bridge)
    }

    fn probe(&self, gpu: &mut Gpu) -> Result<()> {
        // 80x4 BGRA with distinct channels per pixel; 70x3 of it crosses, so the copy box,
        // a row pitch of two 256-byte blocks, and the swizzle all matter.
        let (w, h) = (70u32, 3u32);
        let bgra: Vec<u8> = (0..320u32)
            .flat_map(|i| [i as u8, (i * 3) as u8, 255u8.wrapping_sub(i as u8), 9])
            .collect();
        let source = create_texture_with(
            &self.device,
            (80, 4),
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            0,
            0,
            Some(&bgra),
        )?;
        let sequence = self.copy_in(&source, (w, h))?;
        // The D3D12 queue would wait forever on a fence that never moves there: check the
        // value arrived through the shared fence before letting the queue wait for it.
        self.wait_on_cpu(sequence)?;
        let seen = unsafe { self.fence12.GetCompletedValue() };
        ensure!(
            seen >= sequence,
            "the fence reached {sequence} in D3D11 but D3D12 sees {seen}"
        );
        let output = gpu.buffer(u64::from(w * h * 4))?;
        let shared = self.current(sequence)?;
        gpu.load_bgra_texture(
            (&self.fence12, sequence),
            &shared.texture12,
            (w, h),
            &output,
        )?;
        let back = gpu.run_and_read(&[], &output)?;
        let expected: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).map(move |x| y * 80 + x))
            .flat_map(|i| [255u8.wrapping_sub(i as u8), (i * 3) as u8, i as u8, 255])
            .collect();
        ensure!(
            back[..expected.len()] == expected[..],
            "the frame arrived changed"
        );
        Ok(())
    }

    /// Copies the top-left `size` of `texture` into the shared texture and signals the
    /// shared fence; returns the fence value that marks the copy.
    fn copy_in(&self, texture: &ID3D11Texture2D, size: (u32, u32)) -> Result<u64> {
        // On WARP, take the same process-wide turn as D3D12 submissions, so no two software
        // devices run at once, whichever thread or `Gpu` they belong to.
        let _turn = self.software.then(crate::gpu::warp_turn);
        let shared = self.shared_texture(size)?;
        let area = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: size.0,
            bottom: size.1,
            back: 1,
        };
        let value = self.latest.get() + 1;
        unsafe {
            self.context.CopySubresourceRegion(
                &shared.texture11,
                0,
                0,
                0,
                0,
                texture,
                0,
                Some(&area),
            );
            self.context4
                .Signal(&self.fence, value)
                .context("signalling the shared fence")?;
            self.context.Flush();
        }
        self.latest.set(value);
        if self.software {
            self.wait_on_cpu(value)?;
        }
        Ok(value)
    }

    /// Blocks until the D3D11 fence reaches `value`.
    fn wait_on_cpu(&self, value: u64) -> Result<()> {
        unsafe {
            let event = CreateEventW(None, false, false, PCWSTR::null())?;
            if let Err(e) = self.fence.SetEventOnCompletion(value, event) {
                let _ = CloseHandle(event);
                return Err(e.into());
            }
            // A timed-out event stays registered with the fence: leave it open rather than
            // close it and let its handle value be reused.
            ensure!(
                WaitForSingleObject(event, COPY_TIMEOUT_MS) == WAIT_OBJECT_0,
                "the capture copy did not finish within {COPY_TIMEOUT_MS} ms"
            );
            let _ = CloseHandle(event);
        }
        Ok(())
    }

    /// The shared texture, as long as `sequence` is still the newest copy in it.
    fn current(&self, sequence: u64) -> Result<Rc<SharedTexture>> {
        ensure!(
            self.latest.get() == sequence,
            "a newer captured frame has replaced this one; load each frame before the next"
        );
        self.shared.borrow().clone().context("no shared texture")
    }

    /// The shared texture at `size`, made anew (and shared anew) when the size changes.
    fn shared_texture(&self, size: (u32, u32)) -> Result<Rc<SharedTexture>> {
        if let Some(shared) = self.shared.borrow().as_ref()
            && shared.size == size
        {
            return Ok(shared.clone());
        }
        // Frames of the old texture can no longer be loaded once it is gone.
        self.shared.replace(None);
        let texture11 = create_texture(
            &self.device,
            size,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            0,
            (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
        )
        .context("creating the shared texture")?;
        let texture12: ID3D12Resource = unsafe {
            let handle = texture11
                .cast::<IDXGIResource1>()?
                .CreateSharedHandle(
                    None,
                    DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                    PCWSTR::null(),
                )
                .context("sharing the texture")?;
            let mut opened = None;
            let result = self.device12.OpenSharedHandle(handle, &mut opened);
            let _ = CloseHandle(handle);
            result.context("opening the shared texture in D3D12")?;
            opened.context("no shared texture")?
        };
        let shared = Rc::new(SharedTexture {
            texture11,
            texture12,
            size,
        });
        self.shared.replace(Some(shared.clone()));
        Ok(shared)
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
                    let image = frame.to_image().unwrap();
                    let (w, h) = (image.width as usize, image.height as usize);
                    let centre = ((h / 2) * w + w / 2) * 4;
                    let pixel = &image.pixels[centre..centre + 3];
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
    /// Eight vertical stripes, each a colour whose channels all differ.
    const STRIPES: [(u8, u8, u8); 8] = [
        (250, 10, 120),
        (10, 200, 60),
        (40, 70, 230),
        (240, 220, 20),
        (130, 20, 200),
        (20, 180, 210),
        (90, 60, 30),
        (200, 150, 110),
    ];

    /// Rotates the stripes, so every repaint is a new picture and makes a new frame.
    static SHIFT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    unsafe extern "system" fn stripes_proc(
        window: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_PAINT {
            unsafe {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &mut paint);
                let mut client = RECT::default();
                let _ = GetClientRect(window, &mut client);
                let shift = SHIFT.load(std::sync::atomic::Ordering::SeqCst);
                for i in 0..STRIPES.len() {
                    let (r, g, b) = STRIPES[(i + shift) % STRIPES.len()];
                    let brush = CreateSolidBrush(COLORREF(
                        u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16,
                    ));
                    let rect = RECT {
                        left: client.right * i as i32 / 8,
                        right: client.right * (i as i32 + 1) / 8,
                        ..client
                    };
                    FillRect(dc, &rect, brush);
                    let _ = DeleteObject(brush.into());
                }
                let _ = EndPaint(window, &paint);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(window, message, w, l) }
    }

    /// A stripes window whose client area is `width` x `height`.
    fn stripes_window(width: i32, height: i32) -> HWND {
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let class = WNDCLASSW {
                lpfnWndProc: Some(stripes_proc),
                hInstance: instance.into(),
                lpszClassName: w!("ThreeScaleStripesTest"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let (outer_w, outer_h) = outer_size(width, height);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("ThreeScaleStripesTest"),
                w!("ThreeScale stripes test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                140,
                140,
                outer_w,
                outer_h,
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

    fn outer_size(width: i32, height: i32) -> (i32, i32) {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        unsafe { AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false) }.unwrap();
        (rect.right - rect.left, rect.bottom - rect.top)
    }

    /// The next frame at least `min_width` wide, after asking the window to repaint.
    fn frame_at_least(capture: &mut WindowCapture, window: HWND, min_width: u32) -> CapturedFrame {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            SHIFT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            unsafe {
                let _ = InvalidateRect(Some(window), None, true);
            }
            pump();
            // Only a whole, repainted picture: a frame from the moment of a resize can
            // arrive before the window has painted its new size.
            if let Some(frame) = capture.next_frame(Duration::from_millis(50)).unwrap()
                && frame.width >= min_width
                && all_stripes(&frame.to_image().unwrap())
            {
                return frame;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no {min_width}+ wide frame arrived"
            );
        }
    }

    fn all_stripes(image: &RgbaImage) -> bool {
        let y = image.height / 2;
        let row: Vec<&[u8]> = (0..image.width)
            .map(|x| {
                let i = ((y * image.width + x) * 4) as usize;
                &image.pixels[i..i + 3]
            })
            .collect();
        STRIPES
            .iter()
            .all(|&(r, g, b)| row.contains(&&[r, g, b][..]))
    }

    /// Destroys the test window even when the test panics.
    struct OwnedWindow(HWND);

    impl Drop for OwnedWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    /// Loads `frame` through `gpu`, and checks it against the D3D11 readback of the same
    /// frame, byte for byte, and against the stripe colours at mid-height.
    fn check_loaded(gpu: &mut Gpu, frame: &CapturedFrame) {
        assert!(frame.on_gpu());
        let buffer = gpu.buffer(frame.bytes()).unwrap();
        frame.load_into(gpu, &buffer).unwrap();
        let loaded = gpu.run_and_read(&[], &buffer).unwrap();
        let image = frame.to_image().unwrap();
        assert_eq!((image.width, image.height), (frame.width, frame.height));
        assert!(
            loaded[..image.pixels.len()] == image.pixels[..],
            "GPU load and CPU readback differ for a {}x{} frame",
            frame.width,
            frame.height
        );
        let y = image.height / 2;
        let found: Vec<[u8; 4]> = (0..image.width)
            .map(|x| {
                let i = ((y * image.width + x) * 4) as usize;
                [loaded[i], loaded[i + 1], loaded[i + 2], loaded[i + 3]]
            })
            .collect();
        for (r, g, b) in STRIPES {
            assert!(
                found.contains(&[r, g, b, 255]),
                "stripe {:?} missing from the loaded frame",
                (r, g, b)
            );
        }
    }

    #[test]
    fn frames_load_on_the_gpu_like_the_cpu_reads_them() {
        let mut gpu = Gpu::new(crate::gpu::AdapterChoice::Any).unwrap();
        // An odd client width, so rows of the copy are padded to 256 bytes.
        let owned = OwnedWindow(stripes_window(333, 157));
        let window = owned.0;
        let mut capture = WindowCapture::for_gpu(window, &mut gpu).unwrap();
        println!("capture {}", capture.path());
        if !capture.on_gpu() {
            assert!(
                !std::env::var("THREESCALE_EXPECT_GPU_CAPTURE").is_ok_and(|v| v == "1"),
                "expected frames to stay on the GPU, but capture goes {}",
                capture.path()
            );
            return;
        }
        let first = frame_at_least(&mut capture, window, 333);
        check_loaded(&mut gpu, &first);

        // A newer frame replaces the first in the shared texture: the first is refused.
        let second = frame_at_least(&mut capture, window, 333);
        let buffer = gpu.buffer(first.bytes()).unwrap();
        let stale = first.load_into(&mut gpu, &buffer).unwrap_err();
        assert!(format!("{stale:#}").contains("newer"), "{stale:#}");
        assert!(first.to_image().is_err());
        check_loaded(&mut gpu, &second);

        // A bigger window: a new shared texture, and fence values keep counting up.
        let (outer_w, outer_h) = outer_size(512, 300);
        unsafe {
            SetWindowPos(
                window,
                None,
                0,
                0,
                outer_w,
                outer_h,
                SWP_NOMOVE | SWP_NOZORDER,
            )
            .unwrap();
        }
        let resized = frame_at_least(&mut capture, window, 500);
        check_loaded(&mut gpu, &resized);
        assert!(capture.take_notice().is_none(), "{}", capture.path());
        assert!(capture.on_gpu());
    }
}
