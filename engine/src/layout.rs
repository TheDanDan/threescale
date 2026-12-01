//! Where the scaled game image goes on the output. Pure arithmetic, tested everywhere.

/// A pixel rectangle on the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The largest rectangle with the source's aspect ratio that fits the output, centred.
pub fn fit(source: (u32, u32), output: (u32, u32)) -> Rect {
    let (sw, sh) = (u64::from(source.0.max(1)), u64::from(source.1.max(1)));
    let (ow, oh) = (u64::from(output.0), u64::from(output.1));
    // Compare ow/oh with sw/sh without floating point.
    let (width, height) = if ow * sh <= oh * sw {
        (ow, (ow * sh + sw / 2) / sw)
    } else {
        ((oh * sw + sh / 2) / sh, oh)
    };
    // An extreme aspect ratio must still get at least one pixel each way.
    let (width, height) = (
        width.clamp(1, ow.max(1)) as u32,
        height.clamp(1, oh.max(1)) as u32,
    );
    Rect {
        x: output.0.saturating_sub(width) / 2,
        y: output.1.saturating_sub(height) / 2,
        width,
        height,
    }
}

/// The source scaled by the largest whole-number factor that fits, centred: every source
/// pixel becomes an identical square. Shrinks with `fit` if even 1x does not fit.
pub fn fit_integer(source: (u32, u32), output: (u32, u32)) -> Rect {
    let factor = (output.0 / source.0.max(1)).min(output.1 / source.1.max(1));
    if factor == 0 || source.0 == 0 || source.1 == 0 {
        return fit(source, output);
    }
    let (width, height) = (source.0 * factor, source.1 * factor);
    Rect {
        x: (output.0 - width) / 2,
        y: (output.1 - height) / 2,
        width,
        height,
    }
}

/// Bytes per output row, rounded up to the 256-byte pitch D3D12 copies require.
pub fn row_pitch(width: u32) -> u32 {
    (width * 4).div_ceil(256) * 256
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_aspect_fills_the_output() {
        assert_eq!(
            fit((1280, 720), (2560, 1440)),
            Rect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440
            }
        );
    }

    #[test]
    fn wider_source_is_letterboxed_top_and_bottom() {
        assert_eq!(
            fit((2, 1), (256, 256)),
            Rect {
                x: 0,
                y: 64,
                width: 256,
                height: 128
            }
        );
    }

    #[test]
    fn taller_source_is_pillarboxed() {
        assert_eq!(
            fit((1280, 1024), (2560, 1440)),
            Rect {
                x: 380,
                y: 0,
                width: 1800,
                height: 1440
            }
        );
    }

    #[test]
    fn extreme_aspect_ratios_keep_at_least_one_pixel() {
        assert_eq!(
            fit((10000, 1), (1920, 1080)),
            Rect {
                x: 0,
                y: 539,
                width: 1920,
                height: 1
            }
        );
        assert_eq!(
            fit((1, 10000), (1920, 1080)),
            Rect {
                x: 959,
                y: 0,
                width: 1,
                height: 1080
            }
        );
    }

    #[test]
    fn integer_fit_uses_the_largest_whole_factor() {
        assert_eq!(
            fit_integer((3, 2), (10, 10)),
            Rect {
                x: 0,
                y: 2,
                width: 9,
                height: 6
            }
        );
        assert_eq!(
            fit_integer((1280, 720), (2560, 1440)),
            Rect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440
            }
        );
        assert_eq!(
            fit_integer((1280, 720), (1920, 1080)),
            Rect {
                x: 320,
                y: 180,
                width: 1280,
                height: 720
            }
        );
        assert_eq!(
            fit_integer((3840, 2160), (1920, 1080)),
            fit((3840, 2160), (1920, 1080))
        );
    }

    #[test]
    fn pitch_is_aligned() {
        assert_eq!(row_pitch(64), 256);
        assert_eq!(row_pitch(65), 512);
        assert_eq!(row_pitch(1920), 7680);
    }
}
