//! PR 0 entry point: proves a Direct3D 12 device can be created, then exits.
//! Capture, scaling, frame generation and the overlay arrive in later PRs.

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use engine::gpu::{AdapterChoice, Gpu};

    let choice = if std::env::args().any(|arg| arg == "--warp") {
        AdapterChoice::Warp
    } else {
        AdapterChoice::Hardware
    };
    let gpu = Gpu::new(choice)?;
    println!(
        "ThreeScale {}: Direct3D 12 device ready on {}",
        env!("CARGO_PKG_VERSION"),
        gpu.adapter_name
    );
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ThreeScale runs on Windows only.");
    std::process::exit(1);
}
