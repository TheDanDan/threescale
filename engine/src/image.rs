use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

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

    /// Loads any 8- or 16-bit PNG (grey, grey+alpha, RGB, RGBA, palette) as RGBA8.
    /// Video tools such as ffmpeg write RGB without alpha by default.
    pub fn load_png(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info()?;
        let mut buffer = vec![0; reader.output_buffer_size().context("PNG too large")?];
        let info = reader.next_frame(&mut buffer)?;
        buffer.truncate(info.buffer_size());
        let pixels = match info.color_type {
            png::ColorType::Rgba => buffer,
            png::ColorType::Rgb => buffer
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            png::ColorType::GrayscaleAlpha => buffer
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            png::ColorType::Grayscale => buffer.iter().flat_map(|&v| [v, v, v, 255]).collect(),
            png::ColorType::Indexed => bail!("{}: palette was not expanded", path.display()),
        };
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
    let (expected_pixels, _) = expected.pixels.as_chunks::<4>();
    let (actual_pixels, _) = actual.pixels.as_chunks::<4>();
    let pairs = || expected_pixels.iter().zip(actual_pixels);
    let first = pairs().position(|(e, a)| e != a)?;
    Some(Mismatch::Pixel {
        x: first as u32 % expected.width,
        y: first as u32 / expected.width,
        expected: expected_pixels[first],
        actual: actual_pixels[first],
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
    fn rgb_png_without_alpha_loads_as_opaque_rgba() {
        let path = std::env::temp_dir().join("threescale-rgb.png");
        let file = File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(BufWriter::new(file), 2, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[10, 20, 30, 40, 50, 60])
            .unwrap();
        assert_eq!(
            RgbaImage::load_png(&path).unwrap().pixels,
            vec![10, 20, 30, 255, 40, 50, 60, 255]
        );
    }

    #[test]
    fn png_round_trip_keeps_every_byte() {
        let path = std::env::temp_dir().join("threescale-roundtrip.png");
        let image = RgbaImage::new(2, 1, vec![10, 20, 30, 255, 40, 50, 60, 128]).unwrap();
        image.save_png(&path).unwrap();
        assert_eq!(RgbaImage::load_png(&path).unwrap(), image);
    }
}
