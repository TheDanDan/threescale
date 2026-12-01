//! Image quality metrics for comparing a synthesised frame with the real one.
//! Both ignore alpha, because captured game frames are opaque.

use anyhow::{Result, ensure};

use crate::image::RgbaImage;

/// Peak signal-to-noise ratio over RGB in dB. Identical images give infinity.
pub fn psnr(reference: &RgbaImage, test: &RgbaImage) -> Result<f64> {
    same_size(reference, test)?;
    let (sum, count) = reference
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(test.pixels.as_chunks::<4>().0)
        .flat_map(|(a, b)| (0..3).map(move |c| f64::from(a[c]) - f64::from(b[c])))
        .fold((0.0, 0u64), |(sum, count), d| (sum + d * d, count + 1));
    let mse = sum / count as f64;
    Ok(if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    })
}

/// Mean structural similarity on BT.601 luma with 8x8 uniform windows at every
/// position. 1.0 means identical structure.
pub fn ssim(reference: &RgbaImage, test: &RgbaImage) -> Result<f64> {
    same_size(reference, test)?;
    const WINDOW: usize = 8;
    let (width, height) = (reference.width as usize, reference.height as usize);
    ensure!(
        width >= WINDOW && height >= WINDOW,
        "SSIM needs at least {WINDOW}x{WINDOW} pixels"
    );

    let x = luma(reference);
    let y = luma(test);
    let sums = [
        SummedArea::new(width, height, |i| x[i]),
        SummedArea::new(width, height, |i| y[i]),
        SummedArea::new(width, height, |i| x[i] * x[i]),
        SummedArea::new(width, height, |i| y[i] * y[i]),
        SummedArea::new(width, height, |i| x[i] * y[i]),
    ];
    let c1 = (0.01 * 255.0_f64).powi(2);
    let c2 = (0.03 * 255.0_f64).powi(2);
    let n = (WINDOW * WINDOW) as f64;

    let mut total = 0.0;
    let mut windows = 0u64;
    for top in 0..=height - WINDOW {
        for left in 0..=width - WINDOW {
            let [sx, sy, sxx, syy, sxy] = sums.each_ref().map(|s| s.window(left, top, WINDOW) / n);
            let var_x = sxx - sx * sx;
            let var_y = syy - sy * sy;
            let cov = sxy - sx * sy;
            total += ((2.0 * sx * sy + c1) * (2.0 * cov + c2))
                / ((sx * sx + sy * sy + c1) * (var_x + var_y + c2));
            windows += 1;
        }
    }
    Ok(total / windows as f64)
}

fn luma(image: &RgbaImage) -> Vec<f64> {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.299 * f64::from(p[0]) + 0.587 * f64::from(p[1]) + 0.114 * f64::from(p[2]))
        .collect()
}

/// Summed-area table with a zero border row and column.
struct SummedArea {
    stride: usize,
    table: Vec<f64>,
}

impl SummedArea {
    fn new(width: usize, height: usize, value: impl Fn(usize) -> f64) -> Self {
        let stride = width + 1;
        let mut table = vec![0.0; stride * (height + 1)];
        for y in 0..height {
            let mut row = 0.0;
            for x in 0..width {
                row += value(y * width + x);
                table[(y + 1) * stride + x + 1] = table[y * stride + x + 1] + row;
            }
        }
        Self { stride, table }
    }

    fn window(&self, left: usize, top: usize, size: usize) -> f64 {
        let at = |x: usize, y: usize| self.table[y * self.stride + x];
        at(left + size, top + size) - at(left, top + size) - at(left + size, top) + at(left, top)
    }
}

fn same_size(a: &RgbaImage, b: &RgbaImage) -> Result<()> {
    ensure!(
        (a.width, a.height) == (b.width, b.height),
        "images differ in size: {}x{} vs {}x{}",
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

    fn pattern(width: u32, height: u32, offset: u8) -> RgbaImage {
        let pixels = (0..width * height)
            .flat_map(|i| {
                let v = ((i * 37) % 200) as u8 + offset;
                [v, v / 2, 255 - v, 255]
            })
            .collect();
        RgbaImage::new(width, height, pixels).unwrap()
    }

    #[test]
    fn identical_images_have_infinite_psnr_and_unit_ssim() {
        let image = pattern(16, 16, 0);
        assert_eq!(psnr(&image, &image).unwrap(), f64::INFINITY);
        assert!((ssim(&image, &image).unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn psnr_of_off_by_one_everywhere_is_48_13_db() {
        let reference = RgbaImage::new(4, 4, vec![100; 64]).unwrap();
        let test = RgbaImage::new(4, 4, vec![101; 64]).unwrap();
        assert!((psnr(&reference, &test).unwrap() - 48.1308).abs() < 1e-3);
    }

    #[test]
    fn psnr_ignores_alpha() {
        let reference = RgbaImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
        let test = RgbaImage::new(1, 1, vec![1, 2, 3, 0]).unwrap();
        assert_eq!(psnr(&reference, &test).unwrap(), f64::INFINITY);
    }

    #[test]
    fn ssim_drops_when_structure_changes() {
        let reference = pattern(32, 32, 0);
        let brighter = pattern(32, 32, 10);
        let flat = RgbaImage::new(32, 32, vec![128; 32 * 32 * 4]).unwrap();
        let shifted = ssim(&reference, &brighter).unwrap();
        let destroyed = ssim(&reference, &flat).unwrap();
        assert!(
            shifted > 0.9,
            "a brightness shift keeps structure: {shifted}"
        );
        assert!(destroyed < 0.1, "a flat image has none: {destroyed}");
    }
}
