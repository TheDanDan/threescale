# PR 0: Scaffold

Goal: a Rust workspace that builds on Windows CI, creates a Direct3D 12 device, and proves GPU output with a golden-image test, so every later PR lands on a verified base.

## Data shapes

- `engine::image::RgbaImage { width, height, pixels: Vec<u8> }`: tightly packed RGBA8, top row first. The single image type every test and tool compares.
- `engine::image::compare(expected, actual) -> Option<Mismatch>`: `None` means byte-identical. `Mismatch` names the first differing pixel and how many differ, or a size mismatch.
- `engine::gpu::Gpu`: owns device, direct queue and fence. `AdapterChoice::{Hardware, Warp}`.
- `Gpu::run_image_shader(dxil, width, height) -> RgbaImage`: root constants `(width, height)` at b0, a raw UAV at u0, 8x8 groups. Root descriptors only, so no descriptor heaps yet.
- Shaders compile at build time with DXC (Windows SDK) to DXIL and are embedded with `include_bytes!`.

## Files

- [x] `Cargo.toml`, `rust-toolchain.toml`, `.gitignore`, `LICENSE`, `README.md`
- [x] `engine/` (library: `gpu`, `image`, `shaders`, `build.rs`), `engine/tests/golden.rs`, `engine/tests/golden/test_pattern.png`
- [x] `app/` (binary `threescale`)
- [x] `shaders/common/test_pattern.hlsl`
- [x] `.github/workflows/build.yml`

## Verification

- [ ] Unit: `compare` detects one changed pixel with its position, size mismatches, and wrong buffer lengths; PNG round trip is lossless. (Passes on Linux and Windows.)
- [ ] Golden: the test pattern shader on WARP matches `test_pattern.png` byte for byte. The PNG was generated independently from the formula in Python, so a match proves the whole path: DXC, root signature, dispatch, barrier, copy, readback.
- [ ] Live: `cargo run -p threescale -- --warp` prints the adapter and exits 0 on CI; `cargo run -p threescale` on a real GPU.
- [ ] Perf: n/a.

## Review (adversarial pass before coding)

Findings that changed the plan, each checked by a run:

1. A workspace member named `core` (as in the first draft layout) shadows Rust's built-in `core` crate. `cargo new --lib core` accepts it, which makes the clash silent. Renamed to `engine`.
2. The GPU code cannot compile on Linux, but the image comparison is pure Rust. Only `gpu` and `shaders` are `cfg(windows)`, so the comparator tests run on any host.
3. The golden image must not come from the code under test, or a wrong shader would bless itself. It was written by a separate Python script from the formula.
4. The windows crate (0.101) moved `ID3DBlob` and `DXGI_SAMPLE_DESC` out of the D3D12 module. Found by `cargo clippy --target x86_64-pc-windows-msvc` on Linux before CI.

Still unproven until CI runs: that `windows-latest` ships `dxc.exe` with `dxil.dll` (signed DXIL), and that WARP's D3D12 driver is present on the runner.
