//! ThreeScale engine. Everything that touches the GPU is Windows-only. Image
//! utilities, metrics and CPU baselines build everywhere so they test on any host.

pub mod framegen;
#[cfg(windows)]
pub mod gpu;
pub mod image;
pub mod metrics;
#[cfg(windows)]
pub mod shaders;
