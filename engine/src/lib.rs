//! ThreeScale engine. Everything that touches the GPU is Windows-only. Image
//! utilities, metrics and CPU baselines build everywhere so they test on any host.

#[cfg(windows)]
pub mod capture;
pub mod flow_scale;
pub mod framegen;
#[cfg(windows)]
pub mod gpu;
pub mod image;
pub mod layout;
pub mod media;
pub mod metrics;
#[cfg(windows)]
pub mod overlay;
pub mod pacing;
pub mod scale;
#[cfg(windows)]
pub mod shaders;
