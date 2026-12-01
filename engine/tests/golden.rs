//! Golden-image tests. They run on WARP so the output is identical on every machine.
//! Set THREESCALE_BLESS=1 to rewrite the golden PNGs from the current output.
#![cfg(windows)]

use std::path::PathBuf;

use engine::gpu::{AdapterChoice, Gpu};
use engine::image::{RgbaImage, compare};
use engine::shaders;

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.png"))
}

fn check_golden(name: &str, actual: &RgbaImage) {
    let path = golden_path(name);
    if std::env::var_os("THREESCALE_BLESS").is_some() {
        actual.save_png(&path).unwrap();
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap();
    if let Some(mismatch) = compare(&expected, actual) {
        let actual_path = path.with_extension("actual.png");
        actual.save_png(&actual_path).unwrap();
        panic!(
            "{name} differs from {}: {mismatch:?}. Output saved to {}",
            path.display(),
            actual_path.display()
        );
    }
}

#[test]
fn test_pattern_matches_golden_on_warp() {
    let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
    let image = gpu.run_image_shader(shaders::TEST_PATTERN, 64, 48).unwrap();
    check_golden("test_pattern", &image);
}
