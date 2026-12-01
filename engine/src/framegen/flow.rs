//! Candidate A: our own optical flow. CPU reference implementation.
//!
//! 1. Build luma pyramids for both frames.
//! 2. Estimate block motion coarse to fine (8x8 blocks, small search around the
//!    upsampled coarser vector, a bias towards zero so static HUDs stay put),
//!    with sub-pixel refinement and a 3x3 median at the finest level.
//! 3. Do it in both directions (previous->next and next->previous).
//! 4. For each output pixel, approximate where it came from in each frame
//!    (the Super SloMo linear combination of both flows), sample both frames,
//!    and weight each side by time and by forward-backward consistency, which
//!    down-weights pixels that are occluded on that side.
//!
//! Every step is a per-block or per-pixel loop with no shared writes, so it maps
//! one-to-one onto compute shaders. This version is the quality reference the
//! GPU port must match.

use anyhow::Result;

use super::{Interpolator, same_size};
use crate::image::RgbaImage;

const BLOCK: usize = 8;
const SEARCH_RADIUS: isize = 4;
const COARSE_SEARCH_RADIUS: isize = 8;
const MIN_LEVEL_SIZE: usize = 48;
/// Extra cost per pixel of vector change, in luma units, so flat areas do not wander.
const SMOOTHNESS: f32 = 0.5;
/// Forward-backward disagreement, in pixels, at which a side's weight halves.
const CONSISTENCY_SCALE: f32 = 1.0;

pub struct BlockFlow;

impl Interpolator for BlockFlow {
    fn name(&self) -> &str {
        "flow-cpu"
    }

    fn interpolate(&mut self, previous: &RgbaImage, next: &RgbaImage, t: f32) -> Result<RgbaImage> {
        same_size(previous, next)?;
        let a = Pyramid::new(Plane::luma(previous));
        let b = Pyramid::new(Plane::luma(next));
        let forward = estimate(&a, &b);
        let backward = estimate(&b, &a);
        Ok(warp(previous, next, &forward, &backward, t))
    }
}

/// Single-channel f32 image.
#[derive(Clone)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl Plane {
    pub fn luma(image: &RgbaImage) -> Self {
        let data = image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| 0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2]))
            .collect();
        Self {
            width: image.width as usize,
            height: image.height as usize,
            data,
        }
    }

    fn downsample(&self) -> Self {
        let (width, height) = (self.width / 2, self.height / 2);
        let mut data = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let at = |dx, dy| self.data[(2 * y + dy) * self.width + 2 * x + dx];
                data.push((at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) * 0.25);
            }
        }
        Self {
            width,
            height,
            data,
        }
    }

    fn get(&self, x: isize, y: isize) -> f32 {
        let x = x.clamp(0, self.width as isize - 1) as usize;
        let y = y.clamp(0, self.height as isize - 1) as usize;
        self.data[y * self.width + x]
    }
}

struct Pyramid {
    /// Finest level first.
    levels: Vec<Plane>,
}

impl Pyramid {
    fn new(base: Plane) -> Self {
        let mut levels = vec![base];
        loop {
            let last = levels.last().unwrap();
            if last.width.min(last.height) / 2 < MIN_LEVEL_SIZE {
                break;
            }
            let next = last.downsample();
            levels.push(next);
        }
        Self { levels }
    }
}

/// One motion vector per BLOCK x BLOCK block, in pixels of the level it belongs to.
#[derive(Clone)]
pub struct FlowField {
    pub cols: usize,
    pub rows: usize,
    pub vectors: Vec<[f32; 2]>,
}

impl FlowField {
    fn at(&self, col: isize, row: isize) -> [f32; 2] {
        let col = col.clamp(0, self.cols as isize - 1) as usize;
        let row = row.clamp(0, self.rows as isize - 1) as usize;
        self.vectors[row * self.cols + col]
    }

    /// Bilinear sample at pixel position (x, y), with block centres as the samples.
    pub fn sample(&self, x: f32, y: f32) -> [f32; 2] {
        let fx = x / BLOCK as f32 - 0.5;
        let fy = y / BLOCK as f32 - 0.5;
        let (c0, r0) = (fx.floor(), fy.floor());
        let (wx, wy) = (fx - c0, fy - r0);
        let (c0, r0) = (c0 as isize, r0 as isize);
        let lerp =
            |a: [f32; 2], b: [f32; 2], w: f32| [a[0] + (b[0] - a[0]) * w, a[1] + (b[1] - a[1]) * w];
        let top = lerp(self.at(c0, r0), self.at(c0 + 1, r0), wx);
        let bottom = lerp(self.at(c0, r0 + 1), self.at(c0 + 1, r0 + 1), wx);
        lerp(top, bottom, wy)
    }
}

/// Coarse-to-fine flow from `from` to `to`.
fn estimate(from: &Pyramid, to: &Pyramid) -> FlowField {
    let mut prior: Option<FlowField> = None;
    for level in (0..from.levels.len()).rev() {
        let finest = level == 0;
        let field = match_blocks(
            &from.levels[level],
            &to.levels[level],
            prior.as_ref(),
            finest,
        );
        prior = Some(if finest { median3x3(&field) } else { field });
    }
    prior.unwrap()
}

fn match_blocks(from: &Plane, to: &Plane, prior: Option<&FlowField>, subpixel: bool) -> FlowField {
    let cols = from.width.div_ceil(BLOCK);
    let rows = from.height.div_ceil(BLOCK);
    let radius = if prior.is_some() {
        SEARCH_RADIUS
    } else {
        COARSE_SEARCH_RADIUS
    };
    let half = BLOCK as f32 / 2.0;
    let mut vectors = Vec::with_capacity(cols * rows);

    for row in 0..rows {
        for col in 0..cols {
            let (x0, y0) = ((col * BLOCK) as isize, (row * BLOCK) as isize);
            // The coarser level is half the size: its vector doubles, sampled at this block's centre.
            let guess = prior.map_or([0.0, 0.0], |p| {
                let v = p.sample((x0 as f32 + half) / 2.0, (y0 as f32 + half) / 2.0);
                [v[0] * 2.0, v[1] * 2.0]
            });
            let (gx, gy) = (guess[0].round() as isize, guess[1].round() as isize);
            let sad = |dx: isize, dy: isize| block_sad(from, to, x0, y0, dx, dy);
            let cost = |dx: isize, dy: isize| {
                sad(dx, dy) + SMOOTHNESS * BLOCK as f32 * ((dx - gx).abs() + (dy - gy).abs()) as f32
            };

            // Zero motion is always a candidate and wins ties, so static overlays stay put.
            let mut best = (0, 0);
            let mut best_cost = sad(0, 0);
            for dy in gy - radius..=gy + radius {
                for dx in gx - radius..=gx + radius {
                    let c = cost(dx, dy);
                    if c < best_cost {
                        best_cost = c;
                        best = (dx, dy);
                    }
                }
            }

            let (bx, by) = best;
            let centre = sad(bx, by);
            let mut vector = [bx as f32, by as f32];
            // An exact match needs no refinement; a parabola through it would only add noise.
            if subpixel && centre > 0.0 {
                vector[0] += parabola(sad(bx - 1, by), centre, sad(bx + 1, by));
                vector[1] += parabola(sad(bx, by - 1), centre, sad(bx, by + 1));
            }
            vectors.push(vector);
        }
    }
    FlowField {
        cols,
        rows,
        vectors,
    }
}

fn block_sad(from: &Plane, to: &Plane, x0: isize, y0: isize, dx: isize, dy: isize) -> f32 {
    let mut sum = 0.0;
    for y in y0..y0 + BLOCK as isize {
        for x in x0..x0 + BLOCK as isize {
            sum += (from.get(x, y) - to.get(x + dx, y + dy)).abs();
        }
    }
    sum
}

/// Offset of the minimum of a parabola through three equally spaced costs, in [-0.5, 0.5].
fn parabola(left: f32, centre: f32, right: f32) -> f32 {
    let curvature = left - 2.0 * centre + right;
    if curvature <= f32::EPSILON {
        return 0.0;
    }
    ((left - right) / (2.0 * curvature)).clamp(-0.5, 0.5)
}

fn median3x3(field: &FlowField) -> FlowField {
    let mut vectors = Vec::with_capacity(field.vectors.len());
    for row in 0..field.rows as isize {
        for col in 0..field.cols as isize {
            let mut xs = [0.0; 9];
            let mut ys = [0.0; 9];
            for (i, (dc, dr)) in (-1..=1)
                .flat_map(|r| (-1..=1).map(move |c| (c, r)))
                .enumerate()
            {
                let v = field.at(col + dc, row + dr);
                xs[i] = v[0];
                ys[i] = v[1];
            }
            xs.sort_by(f32::total_cmp);
            ys.sort_by(f32::total_cmp);
            vectors.push([xs[4], ys[4]]);
        }
    }
    FlowField {
        cols: field.cols,
        rows: field.rows,
        vectors,
    }
}

fn warp(
    previous: &RgbaImage,
    next: &RgbaImage,
    forward: &FlowField,
    backward: &FlowField,
    t: f32,
) -> RgbaImage {
    let (width, height) = (previous.width as usize, previous.height as usize);
    let mut pixels = Vec::with_capacity(width * height * 4);
    let s = 1.0 - t;
    for y in 0..height {
        for x in 0..width {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let f01 = forward.sample(px, py);
            let f10 = backward.sample(px, py);
            let to_prev = [
                -s * t * f01[0] + t * t * f10[0],
                -s * t * f01[1] + t * t * f10[1],
            ];
            let to_next = [
                s * s * f01[0] - t * s * f10[0],
                s * s * f01[1] - t * s * f10[1],
            ];
            let (q0x, q0y) = (px + to_prev[0], py + to_prev[1]);
            let (q1x, q1y) = (px + to_next[0], py + to_next[1]);

            let e0 = round_trip_error(forward, backward, q0x, q0y) / CONSISTENCY_SCALE;
            let e1 = round_trip_error(backward, forward, q1x, q1y) / CONSISTENCY_SCALE;
            let w0 = s / (1.0 + e0 * e0);
            let w1 = t / (1.0 + e1 * e1);

            let c0 = sample_rgba(previous, q0x, q0y);
            let c1 = sample_rgba(next, q1x, q1y);
            for channel in 0..4 {
                let v = (w0 * c0[channel] + w1 * c1[channel]) / (w0 + w1);
                pixels.push(v.round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    RgbaImage {
        width: previous.width,
        height: previous.height,
        pixels,
    }
}

/// How far a pixel lands from where it started after following `there` then `back`.
fn round_trip_error(there: &FlowField, back: &FlowField, x: f32, y: f32) -> f32 {
    let v = there.sample(x, y);
    let w = back.sample(x + v[0], y + v[1]);
    ((v[0] + w[0]).powi(2) + (v[1] + w[1]).powi(2)).sqrt()
}

fn sample_rgba(image: &RgbaImage, x: f32, y: f32) -> [f32; 4] {
    let fx = (x - 0.5).clamp(0.0, image.width as f32 - 1.0);
    let fy = (y - 0.5).clamp(0.0, image.height as f32 - 1.0);
    let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
    let (x1, y1) = (
        (x0 + 1).min(image.width as usize - 1),
        (y0 + 1).min(image.height as usize - 1),
    );
    let (wx, wy) = (fx - x0 as f32, fy - y0 as f32);
    let at = |x: usize, y: usize, c: usize| {
        f32::from(image.pixels[(y * image.width as usize + x) * 4 + c])
    };
    std::array::from_fn(|c| {
        let top = at(x0, y0, c) * (1.0 - wx) + at(x1, y0, c) * wx;
        let bottom = at(x0, y1, c) * (1.0 - wx) + at(x1, y1, c) * wx;
        top * (1.0 - wy) + bottom * wy
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framegen::LinearBlend;
    use crate::metrics::psnr;

    /// Smooth texture with detail at several scales, evaluated at any real position.
    fn texture(x: f32, y: f32) -> [u8; 3] {
        let r = 128.0
            + 60.0 * (x * 0.11).sin() * (y * 0.07).cos()
            + 40.0 * (x * 0.031 + y * 0.023).sin();
        let g = 128.0 + 70.0 * (x * 0.05 - y * 0.09).sin();
        let b = 128.0 + 70.0 * (y * 0.13 + x * 0.02).cos();
        [r, g, b].map(|v| v.clamp(0.0, 255.0) as u8)
    }

    /// The texture moved by (dx, dy).
    fn shifted(dx: f32, dy: f32) -> RgbaImage {
        let (w, h) = (256u32, 192u32);
        let pixels = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let [r, g, b] = texture(x as f32 + 0.5 - dx, y as f32 + 0.5 - dy);
                [r, g, b, 255]
            })
            .collect();
        RgbaImage::new(w, h, pixels).unwrap()
    }

    fn interior_mean(field: &FlowField) -> [f32; 2] {
        let mut sum = [0.0, 0.0];
        let mut n = 0.0;
        for row in 4..field.rows - 4 {
            for col in 4..field.cols - 4 {
                let v = field.vectors[row * field.cols + col];
                sum[0] += v[0];
                sum[1] += v[1];
                n += 1.0;
            }
        }
        [sum[0] / n, sum[1] / n]
    }

    fn flow_between(a: &RgbaImage, b: &RgbaImage) -> FlowField {
        estimate(&Pyramid::new(Plane::luma(a)), &Pyramid::new(Plane::luma(b)))
    }

    #[test]
    fn static_frames_have_zero_flow() {
        let frame = shifted(0.0, 0.0);
        assert_eq!(interior_mean(&flow_between(&frame, &frame)), [0.0, 0.0]);
    }

    #[test]
    fn integer_translation_is_found_in_both_directions() {
        let (a, b) = (shifted(0.0, 0.0), shifted(6.0, -3.0));
        let f = interior_mean(&flow_between(&a, &b));
        let r = interior_mean(&flow_between(&b, &a));
        assert!(
            (f[0] - 6.0).abs() < 0.2 && (f[1] + 3.0).abs() < 0.2,
            "forward {f:?}"
        );
        assert!(
            (r[0] + 6.0).abs() < 0.2 && (r[1] - 3.0).abs() < 0.2,
            "backward {r:?}"
        );
    }

    #[test]
    fn large_motion_is_found_through_the_pyramid() {
        let f = interior_mean(&flow_between(&shifted(0.0, 0.0), &shifted(21.0, 9.0)));
        assert!(
            (f[0] - 21.0).abs() < 0.3 && (f[1] - 9.0).abs() < 0.3,
            "{f:?}"
        );
    }

    #[test]
    fn half_pixel_motion_is_resolved() {
        let f = interior_mean(&flow_between(&shifted(0.0, 0.0), &shifted(3.5, 0.0)));
        assert!((f[0] - 3.5).abs() < 0.25, "{f:?}");
    }

    #[test]
    fn midpoint_of_a_translation_is_near_exact_and_beats_blend() {
        let (a, mid, b) = (shifted(0.0, 0.0), shifted(4.0, 2.0), shifted(8.0, 4.0));
        let flow = psnr(&mid, &BlockFlow.interpolate(&a, &b, 0.5).unwrap()).unwrap();
        let blend = psnr(&mid, &LinearBlend.interpolate(&a, &b, 0.5).unwrap()).unwrap();
        assert!(
            flow > 45.0 && flow > blend + 6.0,
            "flow {flow:.2} dB vs blend {blend:.2} dB"
        );
    }
}
