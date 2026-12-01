use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, Result, ensure};

/// Tightly packed 8-bit RGBA pixels, row-major, top row first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self> {
        ensure!(
            pixels.len() == (width * height * 4) as usize,
            "{width}x{height} RGBA needs {} bytes, got {}",
            width * height * 4,
            pixels.len()
        );
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn load_png(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut reader = png::Decoder::new(std::io::BufReader::new(file)).read_info()?;
        let mut pixels = vec![0; reader.output_buffer_size().context("PNG too large")?];
        let info = reader.next_frame(&mut pixels)?;
        ensure!(
            info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight,
            "{} must be 8-bit RGBA",
            path.display()
        );
        pixels.truncate(info.buffer_size());
        Self::new(info.width, info.height, pixels)
    }

    pub fn save_png(&self, path: &Path) -> Result<()> {
        let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(&self.pixels)?;
        Ok(())
    }
}

/// Where two images first differ, or why they cannot be compared.
#[derive(Debug, PartialEq, Eq)]
pub enum Mismatch {
    Size {
        expected: (u32, u32),
        actual: (u32, u32),
    },
    Pixel {
        x: u32,
        y: u32,
        expected: [u8; 4],
        actual: [u8; 4],
        differing_pixels: usize,
    },
}

pub fn compare(expected: &RgbaImage, actual: &RgbaImage) -> Option<Mismatch> {
    if (expected.width, expected.height) != (actual.width, actual.height) {
        return Some(Mismatch::Size {
            expected: (expected.width, expected.height),
            actual: (actual.width, actual.height),
        });
    }
    let pairs = || {
        expected
            .pixels
            .chunks_exact(4)
            .zip(actual.pixels.chunks_exact(4))
    };
    let first = pairs().position(|(e, a)| e != a)?;
    let (e, a) = pairs().nth(first).unwrap();
    Some(Mismatch::Pixel {
        x: first as u32 % expected.width,
        y: first as u32 / expected.width,
        expected: e.try_into().unwrap(),
        actual: a.try_into().unwrap(),
        differing_pixels: pairs().filter(|(e, a)| e != a).count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> RgbaImage {
        RgbaImage::new(width, height, rgba.repeat((width * height) as usize)).unwrap()
    }

    #[test]
    fn identical_images_match() {
        let image = solid(4, 3, [1, 2, 3, 255]);
        assert_eq!(compare(&image, &image.clone()), None);
    }

    #[test]
    fn one_changed_pixel_is_reported_with_its_position() {
        let expected = solid(4, 3, [1, 2, 3, 255]);
        let mut actual = expected.clone();
        let index = ((2 * 4) + 1) * 4;
        actual.pixels[index] = 9;
        assert_eq!(
            compare(&expected, &actual),
            Some(Mismatch::Pixel {
                x: 1,
                y: 2,
                expected: [1, 2, 3, 255],
                actual: [9, 2, 3, 255],
                differing_pixels: 1,
            })
        );
    }

    #[test]
    fn different_sizes_do_not_match() {
        assert!(matches!(
            compare(&solid(4, 3, [0; 4]), &solid(3, 4, [0; 4])),
            Some(Mismatch::Size { .. })
        ));
    }

    #[test]
    fn wrong_buffer_length_is_rejected() {
        assert!(RgbaImage::new(2, 2, vec![0; 15]).is_err());
    }

    #[test]
    fn png_round_trip_keeps_every_byte() {
        let path = std::env::temp_dir().join("threescale-roundtrip.png");
        let image = RgbaImage::new(2, 1, vec![10, 20, 30, 255, 40, 50, 60, 128]).unwrap();
        image.save_png(&path).unwrap();
        assert_eq!(RgbaImage::load_png(&path).unwrap(), image);
    }
}
