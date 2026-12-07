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

## The window

Run `threescale` with no arguments, or double-click `threescale.exe`. Pick the window to scale, a mode (scale only,
games with x2 frame generation, or video) and a scaler, then press Start or Ctrl+Shift+F11. The log underneath shows
what the command line would print, including the audio delay to set in your player in video mode.

## Video (media mode)

```
cargo run --release -p threescale -- scale --window "<player window title>" --framegen media
cargo run --release -p threescale -- demo --fps 24        # a test source, if you have no video handy
```

Media mode shows one frame on every display refresh, each interpolated at the right moment of the video, so 24 fps
film on a 60 Hz display moves evenly instead of in a 3:2 pattern. The picture runs a little behind the audio; the
app prints by how much, so you can set the same audio delay in your player. DRM-protected streams (Netflix and
similar in a browser) capture as black. See `docs/plans/pr-11-media-mode.md`.

## Frame generation bench

```
cargo run --release -p fgbench -- synth corpus          # five synthetic clips with known in-between frames
cargo run --release -p fgbench -- run corpus --runs 5 --csv results.csv
```

Add real clips as folders of PNG frames next to the synthetic ones. See `docs/plans/pr-1-fgbench.md`.
