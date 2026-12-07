//! Compiles every HLSL file under `shaders/` to DXIL with DXC from the Windows SDK.
//! Set `DXC` to a dxc.exe path to override the search.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Our own shaders build with HLSL 2021 and warnings as errors.
const STRICT: Language = Language::Strict;
/// Shaders that include the vendored FSR 1 headers, which target older HLSL and are not ours
/// to change: HLSL 2018, warnings allowed.
const VENDORED: Language = Language::Vendored;

#[derive(Clone, Copy)]
enum Language {
    Strict,
    Vendored,
}

const SHADERS: &[(&str, &str, Language)] = &[
    ("common/test_pattern.hlsl", "cs_6_0", STRICT),
    ("common/copy.hlsl", "cs_6_0", STRICT),
    ("common/unpack_bgra.hlsl", "cs_6_0", STRICT),
    ("framegen/luma.hlsl", "cs_6_0", STRICT),
    ("framegen/downsample.hlsl", "cs_6_0", STRICT),
    ("framegen/flow_match.hlsl", "cs_6_0", STRICT),
    ("framegen/flow_median.hlsl", "cs_6_0", STRICT),
    ("framegen/flow_warp.hlsl", "cs_6_0", STRICT),
    ("scale/blit.hlsl", "cs_6_0", STRICT),
    ("scale/fsr_easu.hlsl", "cs_6_0", VENDORED),
    ("scale/fsr_rcas.hlsl", "cs_6_0", VENDORED),
];

fn main() {
    let shader_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shaders");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=THREESCALE_ALLOW_EMPTY_SHADERS");
    println!("cargo:rerun-if-changed={}", shader_root.display());

    // Building for Windows without dxc would ship empty shaders that only fail at
    // runtime, so it is an error whatever the host is. Type-checking the Windows
    // code from another OS can opt out with THREESCALE_ALLOW_EMPTY_SHADERS=1.
    let targets_windows = env::var("CARGO_CFG_WINDOWS").is_ok();
    let allow_empty = env::var_os("THREESCALE_ALLOW_EMPTY_SHADERS").is_some();
    let dxc = find_dxc();

    for &(source, profile, language) in SHADERS {
        let input = shader_root.join(source);
        let output = out_dir.join(Path::new(source).with_extension("dxil"));
        fs::create_dir_all(output.parent().unwrap()).unwrap();

        match &dxc {
            Some(dxc) => compile(dxc, &shader_root, &input, &output, profile, language),
            None if targets_windows && !allow_empty => panic!(
                "dxc.exe not found. Install the Windows SDK or set DXC to the path of dxc.exe \
                 (or THREESCALE_ALLOW_EMPTY_SHADERS=1 to type-check without shaders)."
            ),
            None => {
                println!(
                    "cargo:warning=dxc.exe not found, writing an empty {source}; shaders will not run"
                );
                fs::write(&output, []).unwrap();
            }
        }
    }
}

fn compile(
    dxc: &Path,
    root: &Path,
    input: &Path,
    output: &Path,
    profile: &str,
    language: Language,
) {
    let mut command = Command::new(dxc);
    command.args(["-T", profile, "-E", "main"]);
    match language {
        Language::Strict => command.args(["-HV", "2021", "-WX"]),
        Language::Vendored => command.args(["-HV", "2018"]),
    };
    let status = command
        .arg("-I")
        .arg(input.parent().unwrap())
        .arg("-I")
        .arg(root.join("third_party"))
        .arg("-Fo")
        .arg(output)
        .arg(input)
        .status()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", dxc.display()));
    assert!(status.success(), "dxc failed on {}", input.display());
}

fn find_dxc() -> Option<PathBuf> {
    if let Some(path) = env::var_os("DXC") {
        return Some(PathBuf::from(path));
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.join("x64/dxc.exe").is_file())
        .collect();
    versions.sort();
    versions.pop().map(|path| path.join("x64/dxc.exe"))
}
