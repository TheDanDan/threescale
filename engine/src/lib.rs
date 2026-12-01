//! ThreeScale engine. Everything that touches the GPU is Windows-only. The
//! image utilities build everywhere so they can be unit tested on any host.

#[cfg(windows)]
pub mod gpu;
pub mod image;
#[cfg(windows)]
pub mod shaders;
