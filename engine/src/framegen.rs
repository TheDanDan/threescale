//! Frame generation backends. Every backend answers one question: given two real
//! frames, what does the frame at time `t` between them look like?

use anyhow::{Result, ensure};

use crate::image::RgbaImage;

pub mod flow;
#[cfg(windows)]
pub mod gpu_flow;

pub trait Interpolator {
    /// Short, stable name used in bench tables and CSV files.
    fn name(&self) -> &str;

    /// Synthesises the frame at `t` in (0, 1), where 0 is `previous` and 1 is `next`.
    fn interpolate(&mut self, previous: &RgbaImage, next: &RgbaImage, t: f32) -> Result<RgbaImage>;
}

/// Shows the previous real frame again. The floor every backend must beat.
pub struct RepeatPrevious;

impl Interpolator for RepeatPrevious {
    fn name(&self) -> &str {
        "repeat"
    }

    fn interpolate(
        &mut self,
        previous: &RgbaImage,
        next: &RgbaImage,
        _t: f32,
    ) -> Result<RgbaImage> {
        same_size(previous, next)?;
        Ok(previous.clone())
    }
}

/// Cross-fades the two frames. No motion, so moving edges ghost.
pub struct LinearBlend;

impl Interpolator for LinearBlend {
    fn name(&self) -> &str {
        "blend"
    }

    fn interpolate(&mut self, previous: &RgbaImage, next: &RgbaImage, t: f32) -> Result<RgbaImage> {
        same_size(previous, next)?;
        let weight = (t.clamp(0.0, 1.0) * 256.0).round() as u32;
        let pixels = previous
            .pixels
            .iter()
            .zip(&next.pixels)
            .map(|(&a, &b)| {
                ((u32::from(a) * (256 - weight) + u32::from(b) * weight + 128) >> 8) as u8
            })
            .collect();
        RgbaImage::new(previous.width, previous.height, pixels)
    }
}

/// Every backend the bench knows, in table order: the two baselines, then candidates.
pub fn backends() -> Vec<Box<dyn Interpolator>> {
    #[allow(unused_mut)]
    let mut all: Vec<Box<dyn Interpolator>> = vec![
        Box::new(RepeatPrevious),
        Box::new(LinearBlend),
        Box::new(flow::BlockFlow),
    ];
    #[cfg(windows)]
    for divisor in [1, 2] {
        all.push(Box::new(gpu_flow::GpuFlow::with_divisor(
            crate::gpu::AdapterChoice::Any,
            divisor,
        )));
    }
    all
}

pub(crate) fn same_size(a: &RgbaImage, b: &RgbaImage) -> Result<()> {
    ensure!(
        (a.width, a.height) == (b.width, b.height),
        "frames differ in size: {}x{} vs {}x{}",
        a.width,
        a.height,
        b.width,
        b.height
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(value: u8) -> RgbaImage {
        RgbaImage::new(2, 2, vec![value; 16]).unwrap()
    }

    #[test]
    fn blend_midpoint_is_the_average() {
        let out = LinearBlend
            .interpolate(&solid(0), &solid(200), 0.5)
            .unwrap();
        assert!(out.pixels.iter().all(|&v| v == 100));
    }

    #[test]
    fn blend_endpoints_return_the_inputs() {
        assert_eq!(
            LinearBlend
                .interpolate(&solid(10), &solid(90), 0.0)
                .unwrap(),
            solid(10)
        );
        assert_eq!(
            LinearBlend
                .interpolate(&solid(10), &solid(90), 1.0)
                .unwrap(),
            solid(90)
        );
    }

    #[test]
    fn mismatched_sizes_are_rejected() {
        let small = RgbaImage::new(1, 1, vec![0; 4]).unwrap();
        assert!(RepeatPrevious.interpolate(&solid(0), &small, 0.5).is_err());
        assert!(LinearBlend.interpolate(&solid(0), &small, 0.5).is_err());
    }
}
