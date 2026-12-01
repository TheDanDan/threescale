//! Synthetic clips with exact in-between frames. Each one isolates a failure mode
//! that real game footage mixes together. They are generated, not committed, so the
//! repo stays small and the corpus carries no third-party content.

use std::path::Path;

use anyhow::Result;
use engine::image::RgbaImage;

const WIDTH: u32 = 960;
const HEIGHT: u32 = 540;
const FRAMES: u32 = 25;

type Shade = fn(frame: u32, x: f64, y: f64) -> [u8; 3];

const CLIPS: &[(&str, Shade)] = &[
    ("pan", pan),
    ("sprite_over_hud", sprite_over_hud),
    ("particles", particles),
    ("zoom", zoom),
    ("scene_cut", scene_cut),
];

pub fn write_corpus(out: &Path) -> Result<()> {
    for (name, shade) in CLIPS {
        let dir = out.join(name);
        std::fs::create_dir_all(&dir)?;
        for frame in 0..FRAMES {
            render(*shade, frame)?.save_png(&dir.join(format!("frame_{frame:04}.png")))?;
        }
    }
    Ok(())
}

fn render(shade: Shade, frame: u32) -> Result<RgbaImage> {
    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let [r, g, b] = shade(frame, f64::from(x) + 0.5, f64::from(y) + 0.5);
            pixels.extend([r, g, b, 255]);
        }
    }
    RgbaImage::new(WIDTH, HEIGHT, pixels)
}

/// Detailed texture: smooth colour bands plus a fine checker, so both low and high
/// frequencies move.
fn texture(x: f64, y: f64, seed: f64) -> [u8; 3] {
    let checker = if ((x / 12.0).floor() + (y / 12.0).floor()) as i64 % 2 == 0 {
        40.0
    } else {
        0.0
    };
    let r = 110.0 + 70.0 * ((x * 0.021 + seed).sin() * (y * 0.013).cos()) + checker;
    let g = 110.0 + 70.0 * ((x * 0.008 - y * 0.017 + seed * 2.0).sin()) + checker;
    let b = 110.0 + 70.0 * ((y * 0.025 + seed * 3.0).cos()) + checker;
    [r, g, b].map(|v| v.clamp(0.0, 255.0) as u8)
}

/// Camera pan at a non-integer speed.
fn pan(frame: u32, x: f64, y: f64) -> [u8; 3] {
    texture(x + 7.5 * f64::from(frame), y, 0.0)
}

/// A moving square behind a static HUD. Good interpolation keeps the HUD sharp.
fn sprite_over_hud(frame: u32, x: f64, y: f64) -> [u8; 3] {
    let hud_bar = y < 40.0 || y > f64::from(HEIGHT) - 50.0;
    if hud_bar {
        let glyph = ((x / 9.0).floor() as i64 * 7 + (y / 9.0).floor() as i64 * 3) % 5 == 0;
        return if glyph { [240, 240, 240] } else { [20, 20, 30] };
    }
    let f = f64::from(frame);
    let (sx, sy) = (120.0 + 14.0 * f, 120.0 + 6.0 * f);
    if (sx..sx + 90.0).contains(&x) && (sy..sy + 90.0).contains(&y) {
        return [230, 80, 40];
    }
    let v = (40.0 + 0.1 * x + 0.05 * y) as u8;
    [v, v, v.saturating_add(30)]
}

/// Many small dots on their own straight paths.
fn particles(frame: u32, x: f64, y: f64) -> [u8; 3] {
    let f = f64::from(frame);
    for i in 0..150u32 {
        let h =
            |k: u32| f64::from(i.wrapping_mul(2_654_435_761).wrapping_add(k) % 10_000) / 10_000.0;
        let px = (h(1) * f64::from(WIDTH) + (h(2) - 0.5) * 30.0 * f).rem_euclid(f64::from(WIDTH));
        let py = (h(3) * f64::from(HEIGHT) + (h(4) - 0.5) * 30.0 * f).rem_euclid(f64::from(HEIGHT));
        if (x - px).abs() < 3.0 && (y - py).abs() < 3.0 {
            return [255, (200.0 * h(5)) as u8 + 55, 80];
        }
    }
    [10, 12, 30]
}

/// Zoom towards the centre, so motion varies across the frame.
fn zoom(frame: u32, x: f64, y: f64) -> [u8; 3] {
    let scale = 1.0 + 0.02 * f64::from(frame);
    let (cx, cy) = (f64::from(WIDTH) / 2.0, f64::from(HEIGHT) / 2.0);
    texture(cx + (x - cx) / scale, cy + (y - cy) / scale, 1.0)
}

/// A pan that cuts to a different scene halfway. No in-between frame can be right
/// across the cut; the bench shows how badly each backend fails there.
fn scene_cut(frame: u32, x: f64, y: f64) -> [u8; 3] {
    if frame < 13 {
        texture(x + 5.0 * f64::from(frame), y, 0.0)
    } else {
        texture(x, y - 5.0 * f64::from(frame), 2.5)
    }
}
