# 0001: Stack, licence and capture approach

- Windows first. Capture with Windows.Graphics.Capture and present through our own overlay window. No injection into game processes.
- Rust, Direct3D 12 through the `windows` crate, HLSL shaders compiled by DXC.
- MIT licence. Reused blocks (FidelityFX SDK, NIS, RIFE models, ONNX Runtime) are MIT. Magpie (GPLv3) is a reference only; no code is copied from it.
- Frame generation backend is chosen by an offline bake-off (PR 1 and PR 2), not up front.
