//! Direct3D 12 device and a small compute toolkit.
//!
//! Every kernel shares one root signature, so kernels need no descriptor heaps:
//!
//! | slot | register | what                                   |
//! |------|----------|----------------------------------------|
//! | 0    | b0       | 16 root constants (u32, floats as bits) |
//! | 1, 2 | t0, t1   | read-only buffers in the upload heap    |
//! | 3..6 | u0..u3   | read-write buffers in the default heap  |
//!
//! Working buffers stay in the unordered-access state for their whole life; a
//! submission puts a UAV barrier between dispatches so each kernel sees the last
//! one's writes. Unused slots are bound to small dummy buffers.

use std::mem::ManuallyDrop;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

use crate::image::RgbaImage;

pub const MAX_CONSTANTS: usize = 16;
pub const MAX_INPUTS: usize = 2;
pub const MAX_BUFFERS: usize = 6;

/// Which adapter to create the device on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterChoice {
    /// The first hardware adapter that supports Direct3D 12.
    Hardware,
    /// Microsoft's software rasterizer. Slow, but deterministic and present on every Windows install.
    Warp,
    /// Hardware if there is one, otherwise WARP.
    Any,
}

/// WARP compiles a pipeline's shader lazily, inside `ExecuteCommandLists`, and its JIT is
/// not safe when several queues on the process's one WARP device do that at the same time:
/// a CI crash dump showed an access violation in `d3d10warp!JITRenderContext::CompileShaderInternal`
/// with other threads compiling the same pipeline. Submissions to WARP therefore go one at a
/// time, process-wide. Hardware adapters are not serialized.
static WARP_SUBMISSIONS: Mutex<()> = Mutex::new(());

pub struct Gpu {
    pub adapter_name: String,
    /// The device is Microsoft's software rasterizer (see [`WARP_SUBMISSIONS`]).
    software: bool,
    pub(crate) device: ID3D12Device,
    pub(crate) queue: ID3D12CommandQueue,
    /// The adapter the device is on, so a capture device can be made on the same one.
    pub(crate) luid: LUID,
    fence: ID3D12Fence,
    fence_value: u64,
    root_signature: ID3D12RootSignature,
    dummy_input: Input,
    dummy_buffer: Buffer,
    /// One allocator and list, reset for each submission: every submission waits for the
    /// GPU, so neither is in use when the next one starts.
    commands: Option<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>,
    /// Upload heap reused by `upload_into`; grows to the largest upload.
    upload_heap: Option<Input>,
    /// Captured frames on the GPU: the unpack kernel and the pitched copy of the texture.
    unpack: Option<Kernel>,
    pitched: Option<Buffer>,
}

/// How long a GPU load may take before it is reported as stuck rather than waited on forever.
const LOAD_TIMEOUT_MS: u32 = 2000;

/// Read-only data in the upload heap, bound at t0 or t1.
pub struct Input {
    resource: ID3D12Resource,
    pub size: u64,
}

/// Read-write data in the default heap, bound at u0..u3.
pub struct Buffer {
    resource: ID3D12Resource,
    pub size: u64,
}

pub struct Kernel {
    pipeline: ID3D12PipelineState,
}

/// One dispatch: constants, inputs, buffers, and the number of thread groups.
pub struct Dispatch<'a> {
    pub kernel: &'a Kernel,
    pub constants: &'a [u32],
    pub inputs: &'a [&'a Input],
    pub buffers: &'a [&'a Buffer],
    pub groups: [u32; 3],
}

/// What a submission does after its dispatches.
pub(crate) enum Finish<'a> {
    Nothing,
    /// Copy a buffer into a readback resource.
    Readback(&'a Buffer, &'a ID3D12Resource),
    /// Copy a pitched RGBA8 buffer into a texture that sits in the PRESENT state,
    /// such as a swap chain back buffer.
    CopyToTexture {
        source: &'a Buffer,
        texture: &'a ID3D12Resource,
        width: u32,
        height: u32,
        row_pitch: u32,
    },
}

impl Gpu {
    pub fn new(choice: AdapterChoice) -> Result<Self> {
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
            .context("creating DXGI factory")?;
        let adapter = match choice {
            AdapterChoice::Warp => warp_adapter(&factory)?,
            AdapterChoice::Hardware => first_hardware_adapter(&factory)?,
            AdapterChoice::Any => {
                first_hardware_adapter(&factory).or_else(|_| warp_adapter(&factory))?
            }
        };
        let adapter_name = adapter_name(&adapter)?;
        let software =
            unsafe { adapter.GetDesc1() }?.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;

        let mut device: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }
            .with_context(|| format!("creating a D3D12 device on {adapter_name}"))?;
        let device = device.context("D3D12CreateDevice returned no device")?;

        let queue = unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }?;
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }?;
        let luid = unsafe { device.GetAdapterLuid() };
        let root_signature = shared_root_signature(&device)?;
        let dummy_input = create_input(&device, &[0; 256])?;
        let dummy_buffer = create_buffer(&device, 256)?;

        Ok(Self {
            adapter_name,
            software,
            device,
            queue,
            luid,
            fence,
            fence_value: 0,
            root_signature,
            dummy_input,
            dummy_buffer,
            commands: None,
            upload_heap: None,
            unpack: None,
            pitched: None,
        })
    }

    /// The device is Microsoft's software rasterizer.
    pub(crate) fn software(&self) -> bool {
        self.software
    }

    pub fn kernel(&self, dxil: &[u8]) -> Result<Kernel> {
        if dxil.is_empty() {
            bail!("shader bytecode is empty; it was built without dxc.exe");
        }
        let pipeline = unsafe {
            self.device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: borrow_com(&self.root_signature),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
        }
        .context("creating a compute pipeline")?;
        Ok(Kernel { pipeline })
    }

    pub fn input(&self, data: &[u8]) -> Result<Input> {
        create_input(&self.device, data)
    }

    pub fn buffer(&self, size: u64) -> Result<Buffer> {
        create_buffer(&self.device, size)
    }

    /// Records every dispatch in order, with a UAV barrier after each, runs them and waits.
    pub fn run(&mut self, dispatches: &[Dispatch]) -> Result<()> {
        self.record_and_wait(dispatches, Finish::Nothing)
    }

    /// Like [`Gpu::run`], then copies `output` back to the CPU.
    pub fn run_and_read(&mut self, dispatches: &[Dispatch], output: &Buffer) -> Result<Vec<u8>> {
        let readback = create_resource(
            &self.device,
            output.size,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        self.record_and_wait(dispatches, Finish::Readback(output, &readback))?;
        let mut bytes = vec![0u8; output.size as usize];
        unsafe {
            let mut mapped = std::ptr::null_mut();
            let range = D3D12_RANGE {
                Begin: 0,
                End: bytes.len(),
            };
            readback.Map(0, Some(&range), Some(&mut mapped))?;
            std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), bytes.as_mut_ptr(), bytes.len());
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
        }
        Ok(bytes)
    }

    pub(crate) fn record_and_wait(
        &mut self,
        dispatches: &[Dispatch],
        finish: Finish,
    ) -> Result<()> {
        let list = self.command_list()?;
        self.record_dispatches(&list, dispatches)?;
        unsafe {
            // A buffer starts each submission in COMMON. If a dispatch here wrote it, it is now
            // UNORDERED_ACCESS and needs an explicit transition to be copied; if not, the copy
            // promotes it from COMMON implicitly and an explicit transition would be wrong.
            let to_copy_source = |buffer: &Buffer| {
                let written = dispatches
                    .iter()
                    .any(|d| d.buffers.iter().any(|b| b.resource == buffer.resource));
                written.then(|| {
                    transition(
                        &buffer.resource,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )
                })
            };
            match finish {
                Finish::Nothing => {}
                Finish::Readback(output, readback) => {
                    if let Some(barrier) = to_copy_source(output) {
                        list.ResourceBarrier(&[barrier]);
                    }
                    list.CopyBufferRegion(readback, 0, &output.resource, 0, output.size);
                }
                Finish::CopyToTexture {
                    source,
                    texture,
                    width,
                    height,
                    row_pitch,
                } => {
                    ensure!(
                        row_pitch % D3D12_TEXTURE_DATA_PITCH_ALIGNMENT == 0,
                        "row pitch {row_pitch} is not 256-byte aligned"
                    );
                    ensure!(
                        u64::from(row_pitch) * u64::from(height) <= source.size,
                        "source buffer too small for {width}x{height}"
                    );
                    let mut barriers = vec![transition(
                        texture,
                        D3D12_RESOURCE_STATE_PRESENT,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )];
                    barriers.extend(to_copy_source(source));
                    list.ResourceBarrier(&barriers);
                    let destination = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: borrow_com(texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: borrow_com(&source.resource),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                    Width: width,
                                    Height: height,
                                    Depth: 1,
                                    RowPitch: row_pitch,
                                },
                            },
                        },
                    };
                    list.CopyTextureRegion(&destination, 0, 0, 0, &from, None);
                    list.ResourceBarrier(&[transition(
                        texture,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_PRESENT,
                    )]);
                }
            }
            list.Close()?;
        }
        self.submit_and_wait(&list)
    }

    /// Runs a compute shader that writes one packed RGBA8 `u32` per pixel into a raw
    /// buffer at `u0`, with `width` and `height` as the first two constants, and reads
    /// the result back. The shader's thread group must be 8x8.
    pub fn run_image_shader(&mut self, dxil: &[u8], width: u32, height: u32) -> Result<RgbaImage> {
        let kernel = self.kernel(dxil)?;
        let output = self.buffer(u64::from(width) * u64::from(height) * 4)?;
        let pixels = self.run_and_read(
            &[Dispatch {
                kernel: &kernel,
                constants: &[width, height],
                inputs: &[],
                buffers: &[&output],
                groups: [width.div_ceil(8), height.div_ceil(8), 1],
            }],
            &output,
        )?;
        RgbaImage::new(width, height, pixels)
    }

    /// A new GPU buffer holding `data`.
    pub fn upload(&mut self, data: &[u8]) -> Result<Buffer> {
        let buffer = self.buffer(data.len() as u64)?;
        self.upload_into(&buffer, data)?;
        Ok(buffer)
    }

    /// Copies `data` into the start of `buffer` and waits for the copy.
    pub fn upload_into(&mut self, buffer: &Buffer, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() as u64 <= buffer.size,
            "{} bytes do not fit a {}-byte buffer",
            data.len(),
            buffer.size
        );
        if data.is_empty() {
            return Ok(());
        }
        if self
            .upload_heap
            .as_ref()
            .is_none_or(|heap| heap.size < data.len() as u64)
        {
            self.upload_heap = Some(create_input(&self.device, data)?);
        } else {
            write_input(self.upload_heap.as_ref().unwrap(), data)?;
        }
        let list = self.command_list()?;
        let staging = self.upload_heap.as_ref().unwrap();
        unsafe {
            // The buffer is in COMMON between submissions and is promoted to COPY_DEST implicitly.
            list.CopyBufferRegion(&buffer.resource, 0, &staging.resource, 0, data.len() as u64);
            list.Close()?;
        }
        self.submit_and_wait(&list)
    }

    /// Executes a closed command list and waits for it, one submission at a time on WARP.
    fn submit_and_wait(&mut self, list: &ID3D12GraphicsCommandList) -> Result<()> {
        let _turn = self.warp_turn();
        unsafe { self.queue.ExecuteCommandLists(&[Some(list.cast()?)]) };
        self.wait_idle()
    }

    /// The reusable command list, reset and open. A list left open by an earlier error is
    /// replaced rather than reset.
    fn command_list(&mut self) -> Result<ID3D12GraphicsCommandList> {
        if let Some((allocator, list)) = &self.commands {
            // An error while recording can leave the list open, and an open list must not
            // be reset; closing a closed list only fails, harmlessly.
            let _ = unsafe { list.Close() };
            let reset = unsafe { allocator.Reset().and_then(|()| list.Reset(allocator, None)) };
            if reset.is_ok() {
                return Ok(list.clone());
            }
        }
        let allocator: ID3D12CommandAllocator = unsafe {
            self.device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
        }?;
        let list: ID3D12GraphicsCommandList = unsafe {
            self.device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
        }?;
        self.commands = Some((allocator, list.clone()));
        Ok(list)
    }

    /// Records every dispatch in order, with a UAV barrier after each.
    fn record_dispatches(
        &self,
        list: &ID3D12GraphicsCommandList,
        dispatches: &[Dispatch],
    ) -> Result<()> {
        unsafe {
            list.SetComputeRootSignature(&self.root_signature);
            for dispatch in dispatches {
                ensure!(
                    dispatch.constants.len() <= MAX_CONSTANTS,
                    "too many constants"
                );
                ensure!(dispatch.inputs.len() <= MAX_INPUTS, "too many inputs");
                ensure!(dispatch.buffers.len() <= MAX_BUFFERS, "too many buffers");
                list.SetPipelineState(&dispatch.kernel.pipeline);
                let mut constants = [0u32; MAX_CONSTANTS];
                constants[..dispatch.constants.len()].copy_from_slice(dispatch.constants);
                list.SetComputeRoot32BitConstants(
                    0,
                    MAX_CONSTANTS as u32,
                    constants.as_ptr().cast(),
                    0,
                );
                for slot in 0..MAX_INPUTS {
                    let input = dispatch
                        .inputs
                        .get(slot)
                        .copied()
                        .unwrap_or(&self.dummy_input);
                    list.SetComputeRootShaderResourceView(
                        1 + slot as u32,
                        input.resource.GetGPUVirtualAddress(),
                    );
                }
                for slot in 0..MAX_BUFFERS {
                    let buffer = dispatch
                        .buffers
                        .get(slot)
                        .copied()
                        .unwrap_or(&self.dummy_buffer);
                    list.SetComputeRootUnorderedAccessView(
                        (1 + MAX_INPUTS + slot) as u32,
                        buffer.resource.GetGPUVirtualAddress(),
                    );
                }
                let [x, y, z] = dispatch.groups;
                list.Dispatch(x, y, z);
                list.ResourceBarrier(&[uav_barrier()]);
            }
        }
        Ok(())
    }

    /// Builds the unpack kernel and runs it once, so WARP compiles it now rather than
    /// in the middle of a run.
    pub(crate) fn prepare_unpack(&mut self) -> Result<()> {
        if self.unpack.is_some() {
            return Ok(());
        }
        let kernel = self.kernel(crate::shaders::UNPACK_BGRA)?;
        let scratch = self.buffer(256)?;
        self.run(&[Dispatch {
            kernel: &kernel,
            constants: &[1, 1, 1],
            inputs: &[],
            buffers: &[&scratch, &scratch],
            groups: [1, 1, 1],
        }])?;
        self.unpack = Some(kernel);
        Ok(())
    }

    /// Copies a BGRA8 texture that another device shares with this one into `output` as
    /// tight RGBA8, alpha 255. The queue first waits for `ready` to reach its value, which
    /// the other device signals once the texture is written. The texture is in COMMON and
    /// is left there. Returns once the GPU is done; fails instead of hanging if it is not
    /// done within two seconds.
    pub(crate) fn load_bgra_texture(
        &mut self,
        ready: (&ID3D12Fence, u64),
        texture: &ID3D12Resource,
        (width, height): (u32, u32),
        output: &Buffer,
    ) -> Result<()> {
        ensure!(width > 0 && height > 0, "empty frame");
        let pitch = (width * 4).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
        let needed = u64::from(pitch) * u64::from(height);
        ensure!(
            u64::from(width) * u64::from(height) * 4 <= output.size,
            "a {width}x{height} frame does not fit a {}-byte buffer",
            output.size
        );
        self.prepare_unpack()?;
        if self.pitched.as_ref().is_none_or(|b| b.size < needed) {
            self.pitched = Some(self.buffer(needed)?);
        }
        let list = self.command_list()?;
        let pitched = self.pitched.as_ref().unwrap();
        unsafe {
            list.ResourceBarrier(&[transition(
                texture,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: borrow_com(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            // The pitched buffer is in COMMON and is promoted to COPY_DEST by the copy.
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: borrow_com(&pitched.resource),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            Width: width,
                            Height: height,
                            Depth: 1,
                            RowPitch: pitch,
                        },
                    },
                },
            };
            let area = D3D12_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: width,
                bottom: height,
                back: 1,
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&area));
            list.ResourceBarrier(&[
                transition(
                    texture,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
                transition(
                    &pitched.resource,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
            ]);
        }
        self.record_dispatches(
            &list,
            &[Dispatch {
                kernel: self.unpack.as_ref().unwrap(),
                constants: &[width, height, pitch / 4],
                inputs: &[],
                buffers: &[output, pitched],
                groups: [width.div_ceil(8), height.div_ceil(8), 1],
            }],
        )?;
        unsafe { list.Close() }?;

        let _turn = self.warp_turn();
        unsafe {
            self.queue.Wait(ready.0, ready.1)?;
            self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
        }
        self.fence_value += 1;
        unsafe {
            self.queue.Signal(&self.fence, self.fence_value)?;
            let event = CreateEventW(None, false, false, windows::core::PCWSTR::null())?;
            if let Err(e) = self.fence.SetEventOnCompletion(self.fence_value, event) {
                let _ = CloseHandle(event);
                return Err(e.into());
            }
            if WaitForSingleObject(event, LOAD_TIMEOUT_MS) != WAIT_OBJECT_0 {
                // The other device never signalled. The queue would wait on it forever and
                // take every later submission with it, so release it from the CPU, then let
                // the queue drain before reporting the stall.
                if ready.0.GetCompletedValue() < ready.1 {
                    let _ = ready.0.Signal(ready.1);
                }
                let drained = WaitForSingleObject(event, LOAD_TIMEOUT_MS) == WAIT_OBJECT_0;
                if drained {
                    let _ = CloseHandle(event);
                }
                // Otherwise the event stays registered with the fence, so it is left open
                // rather than closed and its handle value reused.
                bail!(
                    "the GPU did not finish loading a captured frame within {LOAD_TIMEOUT_MS} ms{}",
                    if drained { "" } else { ", and is still busy" }
                );
            }
            let _ = CloseHandle(event);
        }
        if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
            bail!("GPU device removed: {reason}");
        }
        Ok(())
    }

    /// On WARP, the process-wide turn for a submission (see [`WARP_SUBMISSIONS`]).
    fn warp_turn(&self) -> Option<MutexGuard<'static, ()>> {
        self.software.then(warp_turn)
    }

    fn wait_idle(&mut self) -> Result<()> {
        self.fence_value += 1;
        unsafe {
            self.queue.Signal(&self.fence, self.fence_value)?;
            // A null event makes the call block until the fence reaches the value.
            self.fence
                .SetEventOnCompletion(self.fence_value, HANDLE::default())?;
        }
        if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
            bail!("GPU device removed: {reason}");
        }
        Ok(())
    }
}

/// The process-wide turn for work on WARP (see [`WARP_SUBMISSIONS`]), for this module's
/// submissions and for the capture's D3D11 work on WARP.
pub(crate) fn warp_turn() -> MutexGuard<'static, ()> {
    // The guard only orders submissions; a panic elsewhere while it was held leaves
    // nothing to repair, so a poisoned lock is still usable.
    WARP_SUBMISSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn shared_root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature> {
    let mut parameters = vec![D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: 0,
                Num32BitValues: MAX_CONSTANTS as u32,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }];
    let descriptor = |kind, register| D3D12_ROOT_PARAMETER {
        ParameterType: kind,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR {
                ShaderRegister: register,
                RegisterSpace: 0,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    for register in 0..MAX_INPUTS as u32 {
        parameters.push(descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, register));
    }
    for register in 0..MAX_BUFFERS as u32 {
        parameters.push(descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, register));
    }
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        ..Default::default()
    };
    let mut blob = None;
    let mut error = None;
    let serialized = unsafe {
        D3D12SerializeRootSignature(
            &desc,
            D3D_ROOT_SIGNATURE_VERSION_1,
            &mut blob,
            Some(&mut error),
        )
    };
    if let Err(e) = serialized {
        let detail = error
            .map(|error: ID3DBlob| blob_text(&error))
            .unwrap_or_default();
        bail!("serializing root signature: {e} {detail}");
    }
    let blob = blob.context("root signature serialization returned no blob")?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    Ok(unsafe { device.CreateRootSignature(0, bytes) }?)
}

fn blob_text(blob: &ID3DBlob) -> String {
    unsafe {
        String::from_utf8_lossy(std::slice::from_raw_parts(
            blob.GetBufferPointer().cast::<u8>(),
            blob.GetBufferSize(),
        ))
        .into_owned()
    }
}

fn create_input(device: &ID3D12Device, data: &[u8]) -> Result<Input> {
    // Root SRVs need a non-zero size; round up to whole u32s.
    let size = (data.len().max(4).div_ceil(4) * 4) as u64;
    let resource = create_resource(
        device,
        size,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let input = Input { resource, size };
    write_input(&input, data)?;
    Ok(input)
}

/// Writes `data` at the start of an upload-heap input. The GPU must not be reading it.
fn write_input(input: &Input, data: &[u8]) -> Result<()> {
    ensure!(
        data.len() as u64 <= input.size,
        "data larger than the input"
    );
    unsafe {
        let mut mapped = std::ptr::null_mut();
        input
            .resource
            .Map(0, Some(&D3D12_RANGE::default()), Some(&mut mapped))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.cast::<u8>(), data.len());
        input.resource.Unmap(0, None);
    }
    Ok(())
}

fn create_buffer(device: &ID3D12Device, size: u64) -> Result<Buffer> {
    let size = size.max(4).div_ceil(4) * 4;
    let resource = create_resource(
        device,
        size,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    Ok(Buffer { resource, size })
}

fn create_resource(
    device: &ID3D12Device,
    size: u64,
    heap: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource> {
    let mut resource = None;
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: heap,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            },
            state,
            None,
            &mut resource,
        )
    }?;
    resource.context("CreateCommittedResource returned no resource")
}

fn warp_adapter(factory: &IDXGIFactory4) -> Result<IDXGIAdapter1> {
    unsafe { factory.EnumWarpAdapter::<IDXGIAdapter1>() }.context("finding the WARP adapter")
}

fn first_hardware_adapter(factory: &IDXGIFactory4) -> Result<IDXGIAdapter1> {
    for index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let desc = unsafe { adapter.GetDesc1() }?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let supported = unsafe {
            D3D12CreateDevice(
                &adapter,
                D3D_FEATURE_LEVEL_11_0,
                std::ptr::null_mut::<Option<ID3D12Device>>(),
            )
        };
        if supported.is_ok() {
            return Ok(adapter);
        }
    }
    bail!("no hardware adapter supports Direct3D 12")
}

fn adapter_name(adapter: &IDXGIAdapter1) -> Result<String> {
    let desc = unsafe { adapter.GetDesc1() }?;
    let len = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    Ok(String::from_utf16_lossy(&desc.Description[..len]))
}

/// Puts a COM pointer into a D3D12 descriptor struct without adding a reference.
/// Those fields are `ManuallyDrop`, so a `clone()` there is never released and
/// leaks the object. The struct must not outlive `object`.
fn borrow_com<T: Interface>(object: &T) -> ManuallyDrop<Option<T>> {
    // SAFETY: `Option<T>` for a COM interface has the same layout as the raw
    // pointer, and ManuallyDrop guarantees no Release is ever called on the copy.
    unsafe { std::mem::transmute_copy(object) }
}

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: borrow_com(resource),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Barrier on every UAV: the next dispatch sees all writes of the previous one.
fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: ManuallyDrop::new(None),
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Current COM reference count, read by an AddRef/Release pair.
    fn ref_count<T: Interface>(object: &T) -> u32 {
        unsafe {
            let raw = object.as_raw();
            let vtable = object.vtable() as *const _ as *const windows::core::IUnknown_Vtbl;
            ((*vtable).AddRef)(raw);
            ((*vtable).Release)(raw)
        }
    }

    #[test]
    fn barriers_do_not_add_references_to_the_resource() {
        let gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let buffer = gpu.buffer(256).unwrap();
        let before = ref_count(&buffer.resource);
        for _ in 0..3 {
            let _barrier = transition(
                &buffer.resource,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
        }
        assert_eq!(ref_count(&buffer.resource), before);
    }

    #[test]
    fn uploaded_buffers_read_back_unchanged() {
        let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 % 251) as u8).collect();
        let buffer = gpu.upload(&data).unwrap();
        let back = gpu.run_and_read(&[], &buffer).unwrap();
        assert_eq!(&back[..data.len()], &data[..]);
        let again: Vec<u8> = data.iter().rev().copied().collect();
        gpu.upload_into(&buffer, &again).unwrap();
        assert_eq!(
            &gpu.run_and_read(&[], &buffer).unwrap()[..data.len()],
            &again[..]
        );
    }

    #[test]
    fn input_bytes_reach_the_shader_unchanged() {
        // The copy kernel writes u0[i] = t0[i] for i < constant 0.
        let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let kernel = gpu.kernel(crate::shaders::COPY).unwrap();
        let data: Vec<u8> = (0..64u32).flat_map(|v| (v * 7919).to_le_bytes()).collect();
        let input = gpu.input(&data).unwrap();
        let output = gpu.buffer(data.len() as u64).unwrap();
        let read = gpu
            .run_and_read(
                &[Dispatch {
                    kernel: &kernel,
                    constants: &[64],
                    inputs: &[&input],
                    buffers: &[&output],
                    groups: [1, 1, 1],
                }],
                &output,
            )
            .unwrap();
        assert_eq!(read, data);
    }
    #[test]
    fn unpack_turns_pitched_bgra_into_tight_opaque_rgba() {
        let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let kernel = gpu.kernel(crate::shaders::UNPACK_BGRA).unwrap();
        // 13 pixels wide, rows 16 words apart: the last three words of each row are padding.
        let (width, height, pitch) = (13u32, 5u32, 16u32);
        let pitched: Vec<u8> = (0..pitch * height)
            .flat_map(|i| [i as u8, (i * 5) as u8, (200 - i) as u8, 7])
            .collect();
        let source = gpu.upload(&pitched).unwrap();
        let output = gpu.buffer(u64::from(width * height * 4)).unwrap();
        let read = gpu
            .run_and_read(
                &[Dispatch {
                    kernel: &kernel,
                    constants: &[width, height, pitch],
                    inputs: &[],
                    buffers: &[&output, &source],
                    groups: [width.div_ceil(8), height.div_ceil(8), 1],
                }],
                &output,
            )
            .unwrap();
        let expected: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).map(move |x| y * pitch + x))
            .flat_map(|i| [(200 - i) as u8, (i * 5) as u8, i as u8, 255])
            .collect();
        assert_eq!(read, expected);
    }
}
