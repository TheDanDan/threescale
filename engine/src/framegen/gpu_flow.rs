//! Candidate A on the GPU: the same algorithm as `flow.rs`, one compute kernel per
//! step. `flow.rs` is the reference; tests hold this port to it.
//!
//! [`Flow`] runs on a caller's [`Gpu`] with frames already in GPU buffers, for the live
//! pipeline. [`GpuFlow`] wraps it as an [`Interpolator`] on images, for fgbench and tests.

use anyhow::{Result, ensure};

use super::flow::{BLOCK, MIN_LEVEL_SIZE};
use super::{Interpolator, same_size};
use crate::gpu::{AdapterChoice, Buffer, Dispatch, Gpu, Input, Kernel};
use crate::image::RgbaImage;
use crate::shaders;

/// Optical-flow frame interpolation on a shared GPU.
pub struct Flow {
    luma: Kernel,
    downsample: Kernel,
    matcher: Kernel,
    median: Kernel,
    warp: Kernel,
    /// Intermediate planes and fields for the last frame size, reused while it holds.
    scratch: Option<((u32, u32), Scratch)>,
}

struct Scratch {
    a: Vec<Buffer>,
    b: Vec<Buffer>,
    forward: Vec<Buffer>,
    backward: Vec<Buffer>,
    forward_final: Buffer,
    backward_final: Buffer,
}

pub struct GpuFlow {
    adapter: AdapterChoice,
    state: Option<(Gpu, Flow)>,
}

#[derive(Clone, Copy)]
struct Level {
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
}

impl GpuFlow {
    pub fn new(adapter: AdapterChoice) -> Self {
        Self {
            adapter,
            state: None,
        }
    }
}

impl Interpolator for GpuFlow {
    fn name(&self) -> &str {
        "flow-gpu"
    }

    fn interpolate(&mut self, previous: &RgbaImage, next: &RgbaImage, t: f32) -> Result<RgbaImage> {
        same_size(previous, next)?;
        ensure!((0.0..=1.0).contains(&t), "t must be in [0, 1], got {t}");
        if previous.width == 0 || previous.height == 0 {
            // Nothing to dispatch; GPU buffers have a minimum size, so answer like the CPU does.
            return RgbaImage::new(previous.width, previous.height, Vec::new());
        }
        if self.state.is_none() {
            let gpu = Gpu::new(self.adapter)?;
            let flow = Flow::new(&gpu)?;
            self.state = Some((gpu, flow));
        }
        let (gpu, flow) = self.state.as_mut().unwrap();
        let previous_buffer = gpu.upload(&previous.pixels)?;
        let next_buffer = gpu.upload(&next.pixels)?;
        let output = gpu.buffer(previous.pixels.len() as u64)?;
        let size = (previous.width, previous.height);
        flow.interpolate(gpu, &previous_buffer, &next_buffer, size, t, &output)?;
        let mut pixels = gpu.run_and_read(&[], &output)?;
        pixels.truncate(previous.pixels.len());
        RgbaImage::new(previous.width, previous.height, pixels)
    }
}

/// Same pyramid shape as the CPU reference: halve until the short side would drop below the minimum.
fn levels(width: u32, height: u32) -> Vec<Level> {
    let block = BLOCK as u32;
    let level = |width: u32, height: u32| Level {
        width,
        height,
        cols: width.div_ceil(block),
        rows: height.div_ceil(block),
    };
    let mut levels = vec![level(width, height)];
    loop {
        let last = *levels.last().unwrap();
        if (last.width.min(last.height) / 2) < MIN_LEVEL_SIZE as u32 {
            break;
        }
        levels.push(level(last.width / 2, last.height / 2));
    }
    levels
}

/// A dispatch that owns its constants and argument lists until submission.
struct Step<'a> {
    kernel: &'a Kernel,
    constants: Vec<u32>,
    inputs: Vec<&'a Input>,
    buffers: Vec<&'a Buffer>,
    groups: [u32; 3],
}

fn groups(width: u32, height: u32) -> [u32; 3] {
    [width.div_ceil(8), height.div_ceil(8), 1]
}

impl Flow {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        Ok(Self {
            luma: gpu.kernel(shaders::LUMA)?,
            downsample: gpu.kernel(shaders::DOWNSAMPLE)?,
            matcher: gpu.kernel(shaders::FLOW_MATCH)?,
            median: gpu.kernel(shaders::FLOW_MEDIAN)?,
            warp: gpu.kernel(shaders::FLOW_WARP)?,
            scratch: None,
        })
    }

    /// Writes the frame at time `t` in [0, 1] between `previous` and `next` (packed RGBA8,
    /// `size` pixels each) into `output`, and waits for the GPU.
    pub fn interpolate(
        &mut self,
        gpu: &mut Gpu,
        previous: &Buffer,
        next: &Buffer,
        size: (u32, u32),
        t: f32,
        output: &Buffer,
    ) -> Result<()> {
        ensure!((0.0..=1.0).contains(&t), "t must be in [0, 1], got {t}");
        ensure!(size.0 > 0 && size.1 > 0, "empty frame");
        let bytes = u64::from(size.0) * u64::from(size.1) * 4;
        for (name, buffer) in [("previous", previous), ("next", next), ("output", output)] {
            ensure!(
                buffer.size >= bytes,
                "{name} buffer holds {} bytes, needs {bytes}",
                buffer.size
            );
        }
        let levels = levels(size.0, size.1);
        if self
            .scratch
            .as_ref()
            .is_none_or(|(cached, _)| *cached != size)
        {
            let plane = |l: &Level| gpu.buffer(u64::from(l.width * l.height) * 4);
            let field = |l: &Level| gpu.buffer(u64::from(l.cols * l.rows) * 8);
            let scratch = Scratch {
                a: levels.iter().map(plane).collect::<Result<_>>()?,
                b: levels.iter().map(plane).collect::<Result<_>>()?,
                forward: levels.iter().map(field).collect::<Result<_>>()?,
                backward: levels.iter().map(field).collect::<Result<_>>()?,
                forward_final: field(&levels[0])?,
                backward_final: field(&levels[0])?,
            };
            self.scratch = Some((size, scratch));
        }
        let scratch = &self.scratch.as_ref().unwrap().1;
        let finest = levels[0];

        let size = [finest.width, finest.height];
        let mut steps: Vec<Step> = Vec::new();
        let mut push = |kernel, constants, inputs, buffers, groups| {
            steps.push(Step {
                kernel,
                constants,
                inputs,
                buffers,
                groups,
            });
        };

        push(
            &self.luma,
            size.to_vec(),
            vec![],
            vec![&scratch.a[0], previous],
            groups(finest.width, finest.height),
        );
        push(
            &self.luma,
            size.to_vec(),
            vec![],
            vec![&scratch.b[0], next],
            groups(finest.width, finest.height),
        );
        for i in 1..levels.len() {
            let (src, dst) = (levels[i - 1], levels[i]);
            let c = vec![src.width, src.height, dst.width, dst.height];
            push(
                &self.downsample,
                c.clone(),
                vec![],
                vec![&scratch.a[i - 1], &scratch.a[i]],
                groups(dst.width, dst.height),
            );
            push(
                &self.downsample,
                c,
                vec![],
                vec![&scratch.b[i - 1], &scratch.b[i]],
                groups(dst.width, dst.height),
            );
        }
        for i in (0..levels.len()).rev() {
            let l = levels[i];
            let (prior_cols, prior_rows, has_prior) =
                levels.get(i + 1).map_or((1, 1, 0), |p| (p.cols, p.rows, 1));
            let c = vec![
                l.width,
                l.height,
                l.cols,
                l.rows,
                prior_cols,
                prior_rows,
                has_prior,
                u32::from(i == 0),
            ];
            // With no coarser level the prior is unused; bind this level's own output as a placeholder.
            let prior_f = scratch.forward.get(i + 1).unwrap_or(&scratch.forward[i]);
            let prior_b = scratch.backward.get(i + 1).unwrap_or(&scratch.backward[i]);
            push(
                &self.matcher,
                c.clone(),
                vec![],
                vec![&scratch.a[i], &scratch.b[i], prior_f, &scratch.forward[i]],
                // One thread group per block.
                [l.cols, l.rows, 1],
            );
            push(
                &self.matcher,
                c,
                vec![],
                vec![&scratch.b[i], &scratch.a[i], prior_b, &scratch.backward[i]],
                // One thread group per block.
                [l.cols, l.rows, 1],
            );
        }
        let c = vec![finest.width, finest.height, finest.cols, finest.rows];
        push(
            &self.median,
            c.clone(),
            vec![],
            vec![
                &scratch.forward[0],
                &scratch.a[0],
                &scratch.b[0],
                &scratch.forward_final,
            ],
            groups(finest.cols, finest.rows),
        );
        push(
            &self.median,
            c,
            vec![],
            vec![
                &scratch.backward[0],
                &scratch.b[0],
                &scratch.a[0],
                &scratch.backward_final,
            ],
            groups(finest.cols, finest.rows),
        );
        push(
            &self.warp,
            vec![
                finest.width,
                finest.height,
                finest.cols,
                finest.rows,
                t.to_bits(),
            ],
            vec![],
            vec![
                &scratch.forward_final,
                &scratch.backward_final,
                output,
                previous,
                next,
            ],
            groups(finest.width, finest.height),
        );

        let dispatches: Vec<Dispatch> = steps
            .iter()
            .map(|step| Dispatch {
                kernel: step.kernel,
                constants: &step.constants,
                inputs: &step.inputs,
                buffers: &step.buffers,
                groups: step.groups,
            })
            .collect();
        gpu.run(&dispatches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framegen::flow::BlockFlow;
    use crate::metrics::psnr;

    fn texture(x: f32, y: f32) -> [u8; 3] {
        let r = 128.0
            + 60.0 * (x * 0.11).sin() * (y * 0.07).cos()
            + 40.0 * (x * 0.031 + y * 0.023).sin();
        let g = 128.0 + 70.0 * (x * 0.05 - y * 0.09).sin();
        let b = 128.0 + 70.0 * (y * 0.13 + x * 0.02).cos();
        [r, g, b].map(|v| v.clamp(0.0, 255.0) as u8)
    }

    fn shifted(w: u32, h: u32, dx: f32, dy: f32) -> RgbaImage {
        let pixels = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let [r, g, b] = texture(x as f32 + 0.5 - dx, y as f32 + 0.5 - dy);
                [r, g, b, 255]
            })
            .collect();
        RgbaImage::new(w, h, pixels).unwrap()
    }

    #[test]
    fn empty_frames_give_an_empty_frame_like_the_cpu() {
        let empty = RgbaImage::new(0, 5, Vec::new()).unwrap();
        let out = GpuFlow::new(AdapterChoice::Warp)
            .interpolate(&empty, &empty, 0.5)
            .unwrap();
        assert_eq!((out.width, out.height, out.pixels.len()), (0, 5, 0));
    }

    #[test]
    fn pyramid_shape_matches_the_cpu_reference() {
        let shapes: Vec<_> = levels(960, 540)
            .iter()
            .map(|l| (l.width, l.height))
            .collect();
        assert_eq!(
            shapes,
            [(960, 540), (480, 270), (240, 135), (120, 67), (60, 33)]
        );
    }

    #[test]
    fn live_path_scales_the_generated_frame_without_leaving_the_gpu() {
        use crate::layout::row_pitch;
        use crate::scale::{Scaler, Scaling, Target};

        // The pipeline `threescale scale --framegen 2` runs: upload two frames, interpolate
        // on the GPU, scale the result at 1:1 into a pitched target, read it back once.
        let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let mut flow = Flow::new(&gpu).unwrap();
        let mut scaling = Scaling::new(&gpu).unwrap();
        // 100x60 is not a multiple of 8, and the pitch is wider than a row.
        let (w, h) = (100u32, 60u32);
        let (a, b) = (shifted(w, h, 0.0, 0.0), shifted(w, h, 4.0, -2.0));
        let reference = BlockFlow.interpolate(&a, &b, 0.5).unwrap();
        let (previous, next) = (
            gpu.upload(&a.pixels).unwrap(),
            gpu.upload(&b.pixels).unwrap(),
        );
        let middle = gpu.buffer(a.pixels.len() as u64).unwrap();
        // Run twice so the cached scratch buffers are reused.
        for _ in 0..2 {
            flow.interpolate(&mut gpu, &previous, &next, (w, h), 0.5, &middle)
                .unwrap();
        }
        let pitch = row_pitch(w);
        let target = gpu.buffer(u64::from(pitch * h)).unwrap();
        let bytes = scaling
            .with_dispatches(
                &mut gpu,
                &middle,
                (w, h),
                Scaler::Fsr { sharpness: 0.2 },
                Target {
                    buffer: &target,
                    size: (w, h),
                    pitch_pixels: pitch / 4,
                },
                |gpu, dispatches| gpu.run_and_read(dispatches, &target),
            )
            .unwrap();
        let pixels = bytes
            .chunks(pitch as usize)
            .take(h as usize)
            .flat_map(|row| row[..w as usize * 4].to_vec())
            .collect();
        let shown = RgbaImage::new(w, h, pixels).unwrap();
        let agreement = psnr(&reference, &shown).unwrap();
        assert!(
            agreement > 45.0,
            "live path vs CPU reference {agreement:.2} dB"
        );
    }

    #[test]
    fn gpu_matches_the_cpu_reference_on_warp() {
        let mut gpu = GpuFlow::new(AdapterChoice::Warp);
        for (w, h, dx, dy, t) in [
            (128, 96, 6.0, -3.0, 0.5),
            (120, 72, 3.5, 2.0, 1.0 / 3.0),
            (96, 64, 0.0, 0.0, 0.5),
        ] {
            let (a, b) = (shifted(w, h, 0.0, 0.0), shifted(w, h, dx, dy));
            let reference = BlockFlow.interpolate(&a, &b, t).unwrap();
            let ported = gpu.interpolate(&a, &b, t).unwrap();
            let agreement = psnr(&reference, &ported).unwrap();
            assert!(
                agreement > 45.0,
                "{w}x{h} shift ({dx}, {dy}) t={t}: GPU vs CPU {agreement:.2} dB"
            );
        }
    }
}
