macro_rules! shader {
    ($path:literal) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/", $path, ".dxil"))
    };
}

pub const TEST_PATTERN: &[u8] = shader!("common/test_pattern");
pub const COPY: &[u8] = shader!("common/copy");
pub const UNPACK_BGRA: &[u8] = shader!("common/unpack_bgra");
pub const LUMA: &[u8] = shader!("framegen/luma");
pub const DOWNSAMPLE: &[u8] = shader!("framegen/downsample");
pub const FLOW_MATCH: &[u8] = shader!("framegen/flow_match");
pub const FLOW_MEDIAN: &[u8] = shader!("framegen/flow_median");
pub const FLOW_WARP: &[u8] = shader!("framegen/flow_warp");
pub const BLIT: &[u8] = shader!("scale/blit");
pub const FSR_EASU: &[u8] = shader!("scale/fsr_easu");
pub const FSR_RCAS: &[u8] = shader!("scale/fsr_rcas");
