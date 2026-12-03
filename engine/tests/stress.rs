//! Concurrency stress for the GPU layer: each scenario runs on many threads at once, each
//! thread with its own `Gpu`. These found a crash inside WARP's shader JIT when several
//! threads made the first dispatch of a pipeline together; `Gpu` now serializes WARP
//! submissions, and these guard that. Ignored by default: CI runs them with `--ignored`.
#![cfg(windows)]

use engine::framegen::gpu_flow::Flow;
use engine::gpu::{AdapterChoice, Gpu};
use engine::layout::row_pitch;
use engine::scale::{Scaler, Scaling, Target};

const THREADS: usize = 12;
const ROUNDS: usize = 15;

fn on_many_threads(scenario: fn(usize)) {
    let handles: Vec<_> = (0..THREADS)
        .map(|t| std::thread::spawn(move || (0..ROUNDS).for_each(|r| scenario(t * ROUNDS + r))))
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
}

fn frame(w: u32, h: u32, seed: usize) -> Vec<u8> {
    (0..w * h * 4)
        .map(|i| (i as usize * 31 + seed * 7) as u8)
        .collect()
}

fn scale_once(scaler: Scaler, seed: usize) {
    let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
    let mut scaling = Scaling::new(&gpu).unwrap();
    let (w, h, out) = (61, 37, (203u32, 97u32));
    let source = gpu.upload(&frame(w, h, seed)).unwrap();
    let pitch = row_pitch(out.0);
    let target = gpu.buffer(u64::from(pitch * out.1)).unwrap();
    let target_desc = Target {
        buffer: &target,
        size: out,
        pitch_pixels: pitch / 4,
    };
    scaling
        .with_dispatches(&mut gpu, &source, (w, h), scaler, target_desc, |gpu, d| {
            gpu.run_and_read(d, &target)
        })
        .unwrap();
}

#[test]
#[ignore]
fn devices_alone() {
    on_many_threads(|_| {
        let gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        drop(gpu);
    });
}

#[test]
#[ignore]
fn uploads_and_readbacks() {
    on_many_threads(|seed| {
        let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let data = frame(64, 48, seed);
        let buffer = gpu.upload(&data).unwrap();
        assert_eq!(
            &gpu.run_and_read(&[], &buffer).unwrap()[..data.len()],
            &data[..]
        );
    });
}

#[test]
#[ignore]
fn kernels_alone() {
    on_many_threads(|_| {
        let gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        Scaling::new(&gpu).unwrap();
    });
}

#[test]
#[ignore]
fn bilinear_scaling() {
    on_many_threads(|seed| scale_once(Scaler::Bilinear, seed));
}

#[test]
#[ignore]
fn fsr_scaling() {
    on_many_threads(|seed| scale_once(Scaler::Fsr { sharpness: 0.2 }, seed));
}

#[test]
#[ignore]
fn flow_interpolation() {
    on_many_threads(|seed| {
        let mut gpu = Gpu::new(AdapterChoice::Warp).unwrap();
        let mut flow = Flow::new(&gpu).unwrap();
        let (w, h) = (100, 60);
        let a = gpu.upload(&frame(w, h, seed)).unwrap();
        let b = gpu.upload(&frame(w, h, seed + 1)).unwrap();
        let out = gpu.buffer(u64::from(w * h * 4)).unwrap();
        flow.interpolate(&mut gpu, &a, &b, (w, h), 0.5, &out)
            .unwrap();
    });
}
