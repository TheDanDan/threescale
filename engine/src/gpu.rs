//! Direct3D 12 device setup and a one-shot compute runner.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use crate::image::RgbaImage;

/// Which adapter to create the device on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterChoice {
    /// The first hardware adapter that supports Direct3D 12.
    Hardware,
    /// Microsoft's software rasterizer. Slow, but deterministic and present on every Windows install.
    Warp,
}

pub struct Gpu {
    pub adapter_name: String,
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    fence_value: u64,
}

impl Gpu {
    pub fn new(choice: AdapterChoice) -> Result<Self> {
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
            .context("creating DXGI factory")?;
        let adapter = match choice {
            AdapterChoice::Warp => unsafe { factory.EnumWarpAdapter::<IDXGIAdapter1>() }
                .context("finding the WARP adapter")?,
            AdapterChoice::Hardware => first_hardware_adapter(&factory)?,
        };
        let adapter_name = adapter_name(&adapter)?;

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

        Ok(Self {
            adapter_name,
            device,
            queue,
            fence,
            fence_value: 0,
        })
    }

    /// Runs a compute shader that writes one packed RGBA8 `u32` per pixel into a raw
    /// buffer at `u0`, with `width` and `height` as root constants at `b0`, and reads
    /// the result back. The shader's thread group must be 8x8.
    pub fn run_image_shader(&mut self, dxil: &[u8], width: u32, height: u32) -> Result<RgbaImage> {
        if dxil.is_empty() {
            bail!("shader bytecode is empty; it was built without dxc.exe");
        }
        let size = u64::from(width) * u64::from(height) * 4;
        let root_signature = self.image_root_signature()?;
        let pipeline: ID3D12PipelineState = unsafe {
            self.device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: borrow_com(&root_signature),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
        }
        .context("creating the compute pipeline")?;

        let output = self.buffer(
            size,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )?;
        let readback = self.buffer(
            size,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        let allocator: ID3D12CommandAllocator = unsafe {
            self.device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
        }?;
        let list: ID3D12GraphicsCommandList = unsafe {
            self.device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pipeline)
        }?;
        unsafe {
            list.SetComputeRootSignature(&root_signature);
            let constants = [width, height];
            list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
            list.SetComputeRootUnorderedAccessView(1, output.GetGPUVirtualAddress());
            list.Dispatch(width.div_ceil(8), height.div_ceil(8), 1);
            list.ResourceBarrier(&[transition(
                &output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyResource(&readback, &output);
            list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
        }
        self.wait_idle()?;

        let mut pixels = vec![0u8; size as usize];
        unsafe {
            let mut mapped = std::ptr::null_mut();
            readback.Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: size as usize,
                }),
                Some(&mut mapped),
            )?;
            std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), pixels.as_mut_ptr(), pixels.len());
            readback.Unmap(0, Some(&D3D12_RANGE::default()));
        }
        RgbaImage::new(width, height, pixels)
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

    /// Root signature: 2 root constants at b0, a root UAV at u0.
    fn image_root_signature(&self) -> Result<ID3D12RootSignature> {
        let parameters = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 2,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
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
                .map(|error: ID3DBlob| unsafe {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        error.GetBufferPointer().cast::<u8>(),
                        error.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            bail!("serializing root signature: {e} {detail}");
        }
        let blob = blob.context("root signature serialization returned no blob")?;
        let bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        Ok(unsafe { self.device.CreateRootSignature(0, bytes) }?)
    }

    fn buffer(
        &self,
        size: u64,
        heap: D3D12_HEAP_TYPE,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> Result<ID3D12Resource> {
        let mut resource = None;
        unsafe {
            self.device.CreateCommittedResource(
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
        let buffer = gpu
            .buffer(
                256,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COMMON,
            )
            .unwrap();
        let before = ref_count(&buffer);
        for _ in 0..3 {
            let _barrier = transition(
                &buffer,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
        }
        assert_eq!(ref_count(&buffer), before);
    }
}
