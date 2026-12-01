# ThreeScale

An open source (MIT) Windows app that upscales any game window to full screen and generates in-between frames, without injecting into the game.

Status: early scaffold. See `docs/plans/` for what each PR builds and how it is verified.

## Build

Requirements: Windows 10 2004+ or Windows 11, Rust stable (MSVC), and the Windows SDK (for `dxc.exe`). Set `DXC` to a `dxc.exe` path to use a different compiler.

```
cargo test --workspace          # unit tests + golden-image tests on WARP
cargo run -p threescale         # creates a D3D12 device on your GPU and exits
cargo run -p threescale -- --warp
```

Golden images live in `engine/tests/golden/`. When a change to a shader is intended, rerun the tests with `THREESCALE_BLESS=1` to rewrite them, and review the PNG diff in the PR.

## Licence

MIT. Do not copy code from GPL projects (Magpie included) or anything from Lossless Scaling.
