use serde::Serialize;

pub const MAX_HEADER_DIP: u32 = 96;
pub const MAX_INPUT_HEIGHT_DIP: u32 = 180;
const BASE_DPI: u64 = 96;
const MIN_WINDOW_WIDTH_DIP: u32 = 480;
const MIN_WINDOW_HEIGHT_DIP: u32 = 240;
const MIN_HEADER_WIDTH_DIP: u32 = 48;
const MIN_INPUT_WIDTH_DIP: u32 = 48;
const MIN_HEADER_INPUT_GAP_DIP: u32 = 80;
const MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP: u32 = 226;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(self) -> Option<i32> {
        self.right.checked_sub(self.left).filter(|size| *size > 0)
    }

    pub fn height(self) -> Option<i32> {
        self.bottom.checked_sub(self.top).filter(|size| *size > 0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WindowRect {
    pub bounds: Rect,
    pub minimized: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct HeaderCropConfig {
    pub left_ratio: f64,
    pub right_inset_dip: u32,
    pub top_inset_dip: u32,
    pub height_dip: u32,
}

impl Default for HeaderCropConfig {
    fn default() -> Self {
        Self {
            left_ratio: 0.30,
            right_inset_dip: 140,
            top_inset_dip: 0,
            height_dip: 64,
        }
    }
}

fn dip_to_px(dip: u32, dpi: u32) -> u64 {
    u64::from(dip) * u64::from(dpi) / BASE_DPI
}

impl HeaderCropConfig {
    pub fn compute_header_rect(self, window_rect: WindowRect, dpi: u32) -> Option<Rect> {
        if window_rect.minimized || dpi == 0 || !(0.0..1.0).contains(&self.left_ratio) {
            return None;
        }

        let bounds = window_rect.bounds;
        let width = bounds.width()?;
        let height = bounds.height()?;
        if (width as u64) < dip_to_px(MIN_WINDOW_WIDTH_DIP, dpi)
            || (height as u64) < dip_to_px(MIN_WINDOW_HEIGHT_DIP, dpi)
        {
            return None;
        }

        let left = (f64::from(width) * self.left_ratio).floor() as i32;
        let right = width - dip_to_px(self.right_inset_dip, dpi).min(width as u64) as i32;
        if right <= left || ((right - left) as u64) < dip_to_px(MIN_HEADER_WIDTH_DIP, dpi) {
            return None;
        }

        // Bound the bottom relative to the window top, including any top inset.
        let bottom_dip = self
            .top_inset_dip
            .saturating_add(self.height_dip)
            .min(MAX_HEADER_DIP);
        let top = dip_to_px(self.top_inset_dip, dpi).min(height as u64) as i32;
        let bottom = dip_to_px(bottom_dip, dpi).min(height as u64) as i32;
        if bottom <= top {
            return None;
        }

        Some(Rect {
            left: bounds.left + left,
            top: bounds.top + top,
            right: bounds.left + right,
            bottom: bounds.top + bottom,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InputCropConfig {
    pub left_ratio: f64,
    pub right_inset_dip: u32,
    pub bottom_inset_dip: u32,
    pub height_dip: u32,
}

impl Default for InputCropConfig {
    fn default() -> Self {
        Self {
            left_ratio: 0.30,
            right_inset_dip: 24,
            bottom_inset_dip: 54,
            height_dip: 80,
        }
    }
}

impl InputCropConfig {
    pub fn compute_input_rect(
        self,
        window_rect: WindowRect,
        dpi: u32,
        header_rect: Rect,
    ) -> Option<Rect> {
        if window_rect.minimized || dpi == 0 || !(0.0..1.0).contains(&self.left_ratio) {
            return None;
        }

        let bounds = window_rect.bounds;
        let width = bounds.width()?;
        let height = bounds.height()?;
        if (width as u64) < dip_to_px(MIN_WINDOW_WIDTH_DIP, dpi)
            || (height as u64) < dip_to_px(MIN_WINDOW_HEIGHT_DIP, dpi)
            || header_rect.top < bounds.top
            || header_rect.bottom > bounds.bottom
        {
            return None;
        }
        header_rect.height()?;

        let left = (f64::from(width) * self.left_ratio).floor() as i32;
        let right = width - dip_to_px(self.right_inset_dip, dpi).min(width as u64) as i32;
        if right <= left || ((right - left) as u64) < dip_to_px(MIN_INPUT_WIDTH_DIP, dpi) {
            return None;
        }

        // Keep the whole band near the bottom even with a custom bottom inset.
        let height_dip = self
            .height_dip
            .min(MAX_INPUT_HEIGHT_DIP)
            .min(MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP.saturating_sub(self.bottom_inset_dip));
        let inset = dip_to_px(self.bottom_inset_dip, dpi);
        let band_height = dip_to_px(height_dip, dpi);
        if band_height == 0 || inset + band_height > height as u64 {
            return None;
        }
        let bottom = bounds.bottom - inset as i32;
        let top = bottom - band_height as i32;
        if i64::from(top) - i64::from(header_rect.bottom)
            < dip_to_px(MIN_HEADER_INPUT_GAP_DIP, dpi) as i64
        {
            return None;
        }

        Some(Rect {
            left: bounds.left + left,
            top,
            right: bounds.left + right,
            bottom,
        })
    }
}

pub fn bgra_len(width: i32, height: i32) -> Option<usize> {
    if width <= 0 || height <= 0 {
        return None;
    }
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
        .filter(|&len| len <= isize::MAX as usize)
}

pub fn hash_bgra(pixels: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in pixels {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(width: i32, height: i32) -> WindowRect {
        WindowRect {
            bounds: Rect {
                left: -200,
                top: 100,
                right: -200 + width,
                bottom: 100 + height,
            },
            minimized: false,
        }
    }

    #[test]
    fn default_crop_uses_physical_screen_coordinates() {
        let rect = HeaderCropConfig::default()
            .compute_header_rect(window(1000, 600), 96)
            .unwrap();
        assert_eq!(
            rect,
            Rect {
                left: 100,
                top: 100,
                right: 660,
                bottom: 164
            }
        );
    }

    #[test]
    fn scales_dip_insets_and_height_at_150_percent() {
        let rect = HeaderCropConfig::default()
            .compute_header_rect(window(1500, 900), 144)
            .unwrap();
        assert_eq!(
            rect,
            Rect {
                left: 250,
                top: 100,
                right: 1090,
                bottom: 196
            }
        );
    }

    #[test]
    fn both_height_and_bottom_are_capped_even_with_an_inset() {
        for dpi in [96, 120, 144, 157, 192] {
            let window = window(2000, 1000);
            for top_inset_dip in [0, 10, 95] {
                let rect = HeaderCropConfig {
                    height_dip: u32::MAX,
                    top_inset_dip,
                    ..Default::default()
                }
                .compute_header_rect(window, dpi)
                .unwrap();
                assert!(rect.left >= window.bounds.left);
                assert!(rect.right <= window.bounds.right);
                assert!(rect.top >= window.bounds.top);
                assert!(rect.bottom <= window.bounds.bottom);
                assert_eq!(rect.bottom - window.bounds.top, dpi as i32);
                assert!(rect.height().unwrap() <= dpi as i32);
            }
        }
    }

    #[test]
    fn rejects_minimized_small_and_invalid_bounds() {
        let config = HeaderCropConfig::default();
        assert!(
            config
                .compute_header_rect(
                    WindowRect {
                        minimized: true,
                        ..window(1000, 600)
                    },
                    96
                )
                .is_none()
        );
        assert!(config.compute_header_rect(window(479, 600), 96).is_none());
        assert!(config.compute_header_rect(window(1000, 239), 96).is_none());
        assert!(config.compute_header_rect(window(600, 600), 144).is_none());
        assert!(config.compute_header_rect(window(0, 600), 96).is_none());
        assert!(config.compute_header_rect(window(1000, 600), 0).is_none());
    }

    #[test]
    fn rejects_empty_or_exhausted_header_band() {
        let window = window(1000, 600);
        for config in [
            HeaderCropConfig {
                right_inset_dip: u32::MAX,
                ..Default::default()
            },
            HeaderCropConfig {
                top_inset_dip: 96,
                ..Default::default()
            },
            HeaderCropConfig {
                height_dip: 0,
                ..Default::default()
            },
            HeaderCropConfig {
                left_ratio: f64::NAN,
                ..Default::default()
            },
        ] {
            assert!(config.compute_header_rect(window, 96).is_none());
        }
    }

    #[test]
    fn input_crop_leaves_bottom_and_right_insets_at_each_dpi() {
        let config = InputCropConfig::default();
        for dpi in [96, 120, 144, 157, 192] {
            let window = window(2000, 1200);
            let header = HeaderCropConfig::default()
                .compute_header_rect(window, dpi)
                .unwrap();
            let input = config.compute_input_rect(window, dpi, header).unwrap();
            assert_eq!(input.left, window.bounds.left + 600);
            assert_eq!(window.bounds.right - input.right, (24 * dpi / 96) as i32);
            assert_eq!(window.bounds.bottom - input.bottom, (54 * dpi / 96) as i32);
            assert_eq!(input.height().unwrap(), (80 * dpi / 96) as i32);
            assert!(input.top - header.bottom >= (80 * dpi / 96) as i32);
        }
    }

    #[test]
    fn input_height_and_distance_from_bottom_are_capped() {
        let window = window(1400, 900);
        let dpi = 120;
        let header = HeaderCropConfig::default()
            .compute_header_rect(window, dpi)
            .unwrap();
        let mut config = InputCropConfig {
            height_dip: u32::MAX,
            ..Default::default()
        };
        let input = config.compute_input_rect(window, dpi, header).unwrap();
        assert_eq!(input.height(), Some(215));
        config.bottom_inset_dip = 46;
        let input = config.compute_input_rect(window, dpi, header).unwrap();
        assert_eq!(input.height(), Some(225));
        config.bottom_inset_dip = 126;
        let input = config.compute_input_rect(window, dpi, header).unwrap();
        assert_eq!(input.height(), Some(125));
        assert!(window.bounds.bottom - input.top <= (226 * dpi / 96) as i32);
        config.bottom_inset_dip = u32::MAX;
        assert!(config.compute_input_rect(window, dpi, header).is_none());
    }

    #[test]
    fn input_requires_an_eighty_dip_gap_and_a_usable_window() {
        let config = InputCropConfig::default();
        // 64 DIP header + 80 DIP gap + 80 DIP input + 54 DIP bottom inset.
        for (width, height, dpi, minimized, valid) in [
            (480, 278, 96, false, true),
            (480, 277, 96, false, false),
            (479, 278, 96, false, false),
            (480, 278, 96, true, false),
            (720, 417, 144, false, true),
            (720, 416, 144, false, false),
        ] {
            let mut window = window(width, height);
            let header = Rect {
                bottom: window.bounds.top + (64 * dpi / 96) as i32,
                ..window.bounds
            };
            window.minimized = minimized;
            let input = config.compute_input_rect(window, dpi, header);
            assert_eq!(input.is_some(), valid);
            if let Some(input) = input {
                assert_eq!(input.top - header.bottom, (80 * dpi / 96) as i32);
            }
        }
    }

    #[test]
    fn pixel_hash_is_stable_and_detects_a_change() {
        assert_eq!(hash_bgra(&[]), 0xcbf2_9ce4_8422_2325);
        assert_eq!(hash_bgra(b"hello"), 0xa430_d846_80aa_bd0b);
        let pixels = [0, 30, 80, 255, 220, 210, 200, 255];
        let mut changed = pixels;
        changed[6] ^= 1;
        assert_eq!(hash_bgra(&pixels), hash_bgra(&pixels.to_vec()));
        assert_ne!(hash_bgra(&pixels), hash_bgra(&changed));
    }
}
