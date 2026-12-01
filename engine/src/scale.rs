//! Scalers: how a captured frame is resized onto the output.

use std::str::FromStr;

use anyhow::{Result, bail};

use crate::layout::{Rect, fit, fit_integer};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scaler {
    /// Nearest neighbour to the largest aspect-correct size.
    Nearest,
    /// Nearest neighbour at the largest whole-number factor that fits: pixel-perfect.
    Integer,
    Bilinear,
    /// AMD FSR 1: EASU edge-adaptive upscale, then RCAS sharpening. `sharpness` is in
    /// stops: 0 is the strongest, each +1 halves it. Downscaling falls back to bilinear.
    Fsr {
        sharpness: f32,
    },
}

impl Scaler {
    pub const DEFAULT_FSR_SHARPNESS: f32 = 0.2;

    /// Where a `source`-sized frame goes on an `output`-sized surface.
    pub fn placement(&self, source: (u32, u32), output: (u32, u32)) -> Rect {
        match self {
            Scaler::Integer => fit_integer(source, output),
            _ => fit(source, output),
        }
    }

    /// The scaler that actually runs: a plain copy at 1:1, and FSR only when upscaling.
    pub fn effective(&self, source: (u32, u32), rect: Rect) -> Scaler {
        match self {
            // 1:1 is a copy; FSR would still filter and sharpen the image.
            _ if (rect.width, rect.height) == source => Scaler::Nearest,
            Scaler::Fsr { .. } if rect.width < source.0 || rect.height < source.1 => {
                Scaler::Bilinear
            }
            other => *other,
        }
    }
}

impl FromStr for Scaler {
    type Err = anyhow::Error;

    /// `nearest`, `integer`, `bilinear`, `fsr` or `fsr:<sharpness stops>`.
    fn from_str(text: &str) -> Result<Self> {
        Ok(match text.to_ascii_lowercase().as_str() {
            "nearest" => Scaler::Nearest,
            "integer" => Scaler::Integer,
            "bilinear" => Scaler::Bilinear,
            "fsr" => Scaler::Fsr {
                sharpness: Self::DEFAULT_FSR_SHARPNESS,
            },
            other => match other.strip_prefix("fsr:").map(str::parse::<f32>) {
                Some(Ok(sharpness)) if (0.0..=8.0).contains(&sharpness) => {
                    Scaler::Fsr { sharpness }
                }
                Some(_) => {
                    bail!("FSR sharpness must be a number of stops from 0 to 8, got {text:?}")
                }
                None => bail!(
                    "unknown scaler {text:?}; use nearest, integer, bilinear, fsr or fsr:<0-8>"
                ),
            },
        })
    }
}

#[cfg(windows)]
pub use gpu::{Scaling, Target};

#[cfg(windows)]
mod gpu {
    use anyhow::Result;

    use super::Scaler;
    use crate::gpu::{Buffer, Dispatch, Gpu, Input, Kernel};
    use crate::layout::Rect;
    use crate::shaders;

    /// The scaling kernels, plus the FSR intermediate between EASU and RCAS.
    pub struct Scaling {
        blit: Kernel,
        easu: Kernel,
        rcas: Kernel,
        intermediate: Option<(Buffer, u64)>,
    }

    /// A pitched RGBA8 destination: `size` pixels, rows `pitch_pixels` apart.
    pub struct Target<'a> {
        pub buffer: &'a Buffer,
        pub size: (u32, u32),
        pub pitch_pixels: u32,
    }

    impl Scaling {
        pub fn new(gpu: &Gpu) -> Result<Self> {
            Ok(Self {
                blit: gpu.kernel(shaders::BLIT)?,
                easu: gpu.kernel(shaders::FSR_EASU)?,
                rcas: gpu.kernel(shaders::FSR_RCAS)?,
                intermediate: None,
            })
        }

        /// Builds the dispatches that scale `frame` (packed RGBA8, `size` pixels) into
        /// `target` with `scaler`, black outside the placement, and hands them to `submit`.
        pub fn with_dispatches<R>(
            &mut self,
            gpu: &mut Gpu,
            frame: &Input,
            size: (u32, u32),
            scaler: Scaler,
            target: Target,
            submit: impl FnOnce(&mut Gpu, &[Dispatch]) -> Result<R>,
        ) -> Result<R> {
            let rect = scaler.placement(size, target.size);
            let scaler = scaler.effective(size, rect);
            let (w, h) = target.size;
            let groups = [w.div_ceil(8), h.div_ceil(8), 1];
            let place = [rect.x, rect.y, rect.width, rect.height];
            match scaler {
                Scaler::Nearest | Scaler::Integer | Scaler::Bilinear => {
                    let mode = u32::from(scaler == Scaler::Bilinear);
                    let constants = [
                        size.0,
                        size.1,
                        w,
                        h,
                        target.pitch_pixels,
                        place[0],
                        place[1],
                        place[2],
                        place[3],
                        mode,
                    ];
                    submit(
                        gpu,
                        &[Dispatch {
                            kernel: &self.blit,
                            constants: &constants,
                            inputs: &[frame],
                            buffers: &[target.buffer],
                            groups,
                        }],
                    )
                }
                Scaler::Fsr { sharpness } => {
                    self.ensure_intermediate(gpu, rect)?;
                    let intermediate = &self.intermediate.as_ref().unwrap().0;
                    let easu = [size.0, size.1, rect.width, rect.height];
                    let rcas = [
                        w,
                        h,
                        target.pitch_pixels,
                        place[0],
                        place[1],
                        place[2],
                        place[3],
                        sharpness.to_bits(),
                    ];
                    submit(
                        gpu,
                        &[
                            Dispatch {
                                kernel: &self.easu,
                                constants: &easu,
                                inputs: &[frame],
                                buffers: &[intermediate],
                                groups: [rect.width.div_ceil(8), rect.height.div_ceil(8), 1],
                            },
                            Dispatch {
                                kernel: &self.rcas,
                                constants: &rcas,
                                inputs: &[],
                                buffers: &[target.buffer, intermediate],
                                groups,
                            },
                        ],
                    )
                }
            }
        }

        fn ensure_intermediate(&mut self, gpu: &Gpu, rect: Rect) -> Result<()> {
            let needed = u64::from(rect.width) * u64::from(rect.height) * 4;
            if self
                .intermediate
                .as_ref()
                .is_none_or(|(_, size)| *size < needed)
            {
                self.intermediate = Some((gpu.buffer(needed)?, needed));
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::gpu::AdapterChoice;
        use crate::image::RgbaImage;
        use crate::layout::row_pitch;
        use crate::metrics::psnr;

        fn scale(
            gpu: &mut Gpu,
            scaling: &mut Scaling,
            image: &RgbaImage,
            out: (u32, u32),
            scaler: Scaler,
        ) -> RgbaImage {
            let pitch = row_pitch(out.0);
            let buffer = gpu.buffer(u64::from(pitch) * u64::from(out.1)).unwrap();
            let frame = gpu.input(&image.pixels).unwrap();
            let target = Target {
                buffer: &buffer,
                size: out,
                pitch_pixels: pitch / 4,
            };
            let bytes = scaling
                .with_dispatches(
                    gpu,
                    &frame,
                    (image.width, image.height),
                    scaler,
                    target,
                    |gpu, d| gpu.run_and_read(d, &buffer),
                )
                .unwrap();
            let pixels = bytes
                .chunks(pitch as usize)
                .take(out.1 as usize)
                .flat_map(|row| row[..out.0 as usize * 4].to_vec())
                .collect();
            RgbaImage::new(out.0, out.1, pixels).unwrap()
        }

        fn image(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> RgbaImage {
            let pixels = (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .flat_map(|(x, y)| {
                    let [r, g, b] = f(x, y);
                    [r, g, b, 255]
                })
                .collect();
            RgbaImage::new(w, h, pixels).unwrap()
        }

        fn at(image: &RgbaImage, x: u32, y: u32) -> [u8; 3] {
            let i = ((y * image.width + x) * 4) as usize;
            [image.pixels[i], image.pixels[i + 1], image.pixels[i + 2]]
        }

        /// A smooth texture with edges, a stand-in for game content.
        fn scene(w: u32, h: u32) -> RgbaImage {
            image(w, h, |x, y| {
                let (fx, fy) = (x as f32, y as f32);
                let disc = ((fx - 40.0).powi(2) + (fy - 30.0).powi(2)).sqrt() < 18.0;
                let stripes = ((fx * 0.7 + fy * 0.3) / 6.0).floor() as i32 % 2 == 0;
                let base = (128.0 + 90.0 * (fx * 0.11).sin() * (fy * 0.07).cos()) as u8;
                if disc {
                    [230, 200, 40]
                } else if stripes {
                    [base, 60, 200 - base / 2]
                } else {
                    [40, base, 90]
                }
            })
        }

        fn downscale_2x(image: &RgbaImage) -> RgbaImage {
            let (w, h) = (image.width / 2, image.height / 2);
            let source = image;
            self::image(w, h, |x, y| {
                let mut sum = [0u32; 3];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = at(source, 2 * x + dx, 2 * y + dy);
                    for c in 0..3 {
                        sum[c] += u32::from(p[c]);
                    }
                }
                sum.map(|s| ((s + 2) / 4) as u8)
            })
        }

        #[test]
        fn nearest_and_integer_replicate_pixels_exactly() {
            let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
            let mut scaling = Scaling::new(&gpu).unwrap();
            let source = image(3, 2, |x, y| [x as u8 * 80, y as u8 * 120, 7]);
            // 3x2 into 10x10: integer factor 3 gives a 9x6 image at (0, 2).
            let out = scale(&mut gpu, &mut scaling, &source, (10, 10), Scaler::Integer);
            for y in 0..10 {
                for x in 0..10 {
                    let inside = x < 9 && (2..8).contains(&y);
                    let expected = if inside {
                        at(&source, x / 3, (y - 2) / 3)
                    } else {
                        [0, 0, 0]
                    };
                    assert_eq!(at(&out, x, y), expected, "integer at ({x}, {y})");
                }
            }
            // 3 wide to 5 wide is not a whole factor: pixel centres map 0,0,1,2,2.
            let out = scale(&mut gpu, &mut scaling, &source, (5, 4), Scaler::Nearest);
            let row: Vec<_> = (0..5).map(|x| at(&out, x, 0)).collect();
            let expected: Vec<_> = [0, 0, 1, 2, 2].iter().map(|&x| at(&source, x, 0)).collect();
            assert_eq!(row, expected, "nearest must sample pixel centres");
            let out = scale(&mut gpu, &mut scaling, &source, (6, 4), Scaler::Nearest);
            for y in 0..4 {
                for x in 0..6 {
                    assert_eq!(
                        at(&out, x, y),
                        at(&source, x / 2, y / 2),
                        "nearest at ({x}, {y})"
                    );
                }
            }
        }

        #[test]
        fn every_scaler_keeps_a_flat_colour_flat() {
            let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
            let mut scaling = Scaling::new(&gpu).unwrap();
            let flat = image(32, 18, |_, _| [90, 150, 210]);
            for scaler in [
                Scaler::Nearest,
                Scaler::Integer,
                Scaler::Bilinear,
                Scaler::Fsr { sharpness: 0.0 },
            ] {
                let out = scale(&mut gpu, &mut scaling, &flat, (64, 36), scaler);
                for y in 0..36 {
                    for x in 0..64 {
                        let p = at(&out, x, y);
                        assert!(
                            p.iter()
                                .zip([90u8, 150, 210])
                                .all(|(a, b)| a.abs_diff(b) <= 1),
                            "{scaler:?} at ({x}, {y}): {p:?}"
                        );
                    }
                }
            }
        }

        /// Bilinear and FSR placed with bars (odd sizes, non-zero rect offset), and the FSR
        /// intermediate reused across a shrink and a regrow, must equal the same scaler run into
        /// a target exactly the rect's size, with black outside.
        #[test]
        fn bars_and_intermediate_reuse_match_an_exact_target() {
            let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
            let mut scaling = Scaling::new(&gpu).unwrap();
            let fsr = Scaler::Fsr { sharpness: 0.2 };
            let big = scene(61, 37);
            let small = scene(23, 13);
            for scaler in [Scaler::Bilinear, fsr] {
                for (source, out) in [(&big, (203, 97)), (&small, (77, 59)), (&big, (203, 97))] {
                    let rect = scaler.placement((source.width, source.height), out);
                    assert!(rect.x > 0 || rect.y > 0, "{rect:?} has no bars");
                    let barred = scale(&mut gpu, &mut scaling, source, out, scaler);
                    let exact = scale(
                        &mut gpu,
                        &mut scaling,
                        source,
                        (rect.width, rect.height),
                        scaler,
                    );
                    for y in 0..out.1 {
                        for x in 0..out.0 {
                            let inside = (rect.x..rect.x + rect.width).contains(&x)
                                && (rect.y..rect.y + rect.height).contains(&y);
                            let expected = if inside {
                                at(&exact, x - rect.x, y - rect.y)
                            } else {
                                [0, 0, 0]
                            };
                            assert_eq!(
                                at(&barred, x, y),
                                expected,
                                "{scaler:?} {out:?} at ({x}, {y})"
                            );
                        }
                    }
                }
            }
        }

        #[test]
        fn one_to_one_leaves_the_image_unchanged() {
            let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
            let mut scaling = Scaling::new(&gpu).unwrap();
            let source = scene(61, 37);
            for scaler in [Scaler::Bilinear, Scaler::Fsr { sharpness: 0.0 }] {
                let out = scale(&mut gpu, &mut scaling, &source, (61, 37), scaler);
                assert_eq!(out.pixels, source.pixels, "{scaler:?} changed a 1:1 image");
            }
        }

        #[test]
        fn fsr_and_bilinear_reconstruct_a_2x_downscale() {
            let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
            let mut scaling = Scaling::new(&gpu).unwrap();
            let truth = scene(160, 96);
            let small = downscale_2x(&truth);
            let mut score = |scaler| {
                psnr(
                    &truth,
                    &scale(&mut gpu, &mut scaling, &small, (160, 96), scaler),
                )
                .unwrap()
            };
            let nearest = score(Scaler::Nearest);
            let bilinear = score(Scaler::Bilinear);
            let fsr = score(Scaler::Fsr { sharpness: 0.2 });
            println!(
                "2x reconstruction PSNR: nearest {nearest:.2}, bilinear {bilinear:.2}, fsr {fsr:.2}"
            );
            assert!(
                bilinear > nearest,
                "bilinear {bilinear:.2} should beat nearest {nearest:.2}"
            );
            assert!(
                fsr > nearest,
                "fsr {fsr:.2} should beat nearest {nearest:.2}"
            );
            assert!(
                fsr > bilinear - 1.0,
                "fsr {fsr:.2} should be close to or above bilinear {bilinear:.2}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaler_names_parse() {
        assert_eq!("integer".parse::<Scaler>().unwrap(), Scaler::Integer);
        assert_eq!(
            "FSR".parse::<Scaler>().unwrap(),
            Scaler::Fsr { sharpness: 0.2 }
        );
        assert_eq!(
            "fsr:1.5".parse::<Scaler>().unwrap(),
            Scaler::Fsr { sharpness: 1.5 }
        );
        assert!("fsr:-1".parse::<Scaler>().is_err());
        assert!("lanczos".parse::<Scaler>().is_err());
    }

    #[test]
    fn one_to_one_is_a_plain_copy_for_every_scaler() {
        // A 1920x1080 game on a 1920x1080 monitor is not an upscale: FSR must not run.
        let fsr = Scaler::Fsr { sharpness: 0.2 };
        let rect = fsr.placement((1920, 1080), (1920, 1080));
        assert_eq!(fsr.effective((1920, 1080), rect), Scaler::Nearest);
    }

    #[test]
    fn fsr_falls_back_to_bilinear_when_shrinking() {
        let fsr = Scaler::Fsr { sharpness: 0.2 };
        let rect = fsr.placement((3840, 2160), (1920, 1080));
        assert_eq!(fsr.effective((3840, 2160), rect), Scaler::Bilinear);
        let rect = fsr.placement((1280, 720), (1920, 1080));
        assert_eq!(fsr.effective((1280, 720), rect), fsr);
    }
}
