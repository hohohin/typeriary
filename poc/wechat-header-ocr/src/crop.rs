use serde::{Deserialize, Serialize};

pub const MAX_HEADER_DIP: u32 = 96;
pub const MAX_INPUT_HEIGHT_DIP: u32 = 180;
const BASE_DPI: u64 = 96;
const MIN_WINDOW_WIDTH_DIP: u32 = 480;
const MIN_WINDOW_HEIGHT_DIP: u32 = 240;
pub(crate) const MIN_HEADER_WIDTH_DIP: u32 = 48;
pub(crate) const MIN_INPUT_WIDTH_DIP: u32 = 48;
pub(crate) const MIN_HEADER_INPUT_GAP_DIP: u32 = 80;
pub(crate) const MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP: u32 = 226;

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

    pub fn intersect(self, bounds: Self) -> Option<Self> {
        let rect = Self {
            left: self.left.max(bounds.left),
            top: self.top.max(bounds.top),
            right: self.right.min(bounds.right),
            bottom: self.bottom.min(bounds.bottom),
        };
        rect.width()?;
        rect.height()?;
        Some(rect)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WindowRect {
    pub bounds: Rect,
    pub minimized: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct HeaderCropConfig {
    pub left: LeftAnchor,
    pub right_inset_dip: u32,
    pub top_inset_dip: u32,
    pub height_dip: u32,
    pub max_width_dip: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LeftAnchor {
    AutoSplitter { fallback_dip: u32 },
    Ratio(f64),
    FixedDip(u32),
}

impl Default for LeftAnchor {
    fn default() -> Self {
        Self::AutoSplitter { fallback_dip: 305 }
    }
}

impl LeftAnchor {
    fn offset_px(self, width: i32, dpi: u32) -> Option<i32> {
        match self {
            Self::AutoSplitter { fallback_dip } => {
                Some(fallback_left_offset_px(width, dpi, fallback_dip))
            }
            Self::Ratio(ratio) if (0.0..1.0).contains(&ratio) => {
                Some((f64::from(width) * ratio).floor() as i32)
            }
            Self::Ratio(_) => None,
            Self::FixedDip(dip) => Some(dip_to_px_i32(dip, dpi)),
        }
    }
}

impl Default for HeaderCropConfig {
    fn default() -> Self {
        Self {
            left: LeftAnchor::default(),
            right_inset_dip: 140,
            top_inset_dip: 0,
            height_dip: 64,
            max_width_dip: 380,
        }
    }
}

fn dip_to_px(dip: u32, dpi: u32) -> u64 {
    u64::from(dip) * u64::from(dpi) / BASE_DPI
}

pub fn dip_to_px_i32(dip: u32, dpi: u32) -> i32 {
    dip_to_px(dip, dpi).min(i32::MAX as u64) as i32
}

pub fn px_to_dip_rounded(px: i32, dpi: u32) -> u32 {
    if px <= 0 || dpi == 0 {
        return 0;
    }
    let dpi = u64::from(dpi);
    ((px as u64 * BASE_DPI + dpi / 2) / dpi).min(u64::from(u32::MAX)) as u32
}

pub fn fallback_left_offset_px(window_width: i32, dpi: u32, fallback_dip: u32) -> i32 {
    if window_width <= 0 || dpi == 0 {
        return 0;
    }
    dip_to_px(fallback_dip, dpi).min(window_width as u64 * 45 / 100) as i32
}

impl HeaderCropConfig {
    pub fn compute_header_rect(self, window_rect: WindowRect, dpi: u32) -> Option<Rect> {
        let left = self.left.offset_px(window_rect.bounds.width()?, dpi)?;
        self.compute_header_rect_with_left(window_rect, dpi, left)
    }

    pub fn compute_header_scan_rect(self, window_rect: WindowRect, dpi: u32) -> Option<Rect> {
        if !matches!(self.left, LeftAnchor::AutoSplitter { .. }) {
            return None;
        }
        Self {
            max_width_dip: 0,
            ..self
        }
        .compute_header_rect_with_left(window_rect, dpi, 0)
    }

    pub fn compute_header_rect_with_left(
        self,
        window_rect: WindowRect,
        dpi: u32,
        left_offset_px: i32,
    ) -> Option<Rect> {
        self.compute_header_rect_with_bounds(window_rect, dpi, left_offset_px, None)
    }

    pub fn compute_header_rect_with_bounds(
        self,
        window_rect: WindowRect,
        dpi: u32,
        left_offset_px: i32,
        right_limit_px: Option<i32>,
    ) -> Option<Rect> {
        if window_rect.minimized || dpi == 0 || left_offset_px < 0 {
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

        let mut right = width - dip_to_px_i32(self.right_inset_dip, dpi);
        if let Some(limit) = right_limit_px {
            right = right.min(limit);
        }
        if self.max_width_dip > 0 {
            right =
                right.min(left_offset_px.saturating_add(dip_to_px_i32(self.max_width_dip, dpi)));
        }
        if right <= left_offset_px
            || ((right - left_offset_px) as u64) < dip_to_px(MIN_HEADER_WIDTH_DIP, dpi)
        {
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
            left: bounds.left + left_offset_px,
            top: bounds.top + top,
            right: bounds.left + right,
            bottom: bounds.top + bottom,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InputCropConfig {
    pub left: LeftAnchor,
    pub right_inset_dip: u32,
    pub bottom_inset_dip: u32,
    pub height_dip: u32,
}

impl Default for InputCropConfig {
    fn default() -> Self {
        Self {
            left: LeftAnchor::default(),
            right_inset_dip: 24,
            bottom_inset_dip: 44,
            height_dip: 96,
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
        let left = self.left.offset_px(window_rect.bounds.width()?, dpi)?;
        self.compute_input_rect_with_left(window_rect, dpi, header_rect, left)
    }

    pub fn compute_input_rect_with_left(
        self,
        window_rect: WindowRect,
        dpi: u32,
        header_rect: Rect,
        left_offset_px: i32,
    ) -> Option<Rect> {
        self.compute_input_rect_with_bounds(window_rect, dpi, header_rect, left_offset_px, None)
    }

    pub fn compute_input_rect_with_bounds(
        self,
        window_rect: WindowRect,
        dpi: u32,
        header_rect: Rect,
        left_offset_px: i32,
        right_limit_px: Option<i32>,
    ) -> Option<Rect> {
        if window_rect.minimized || dpi == 0 || left_offset_px < 0 {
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

        let right =
            (width - dip_to_px_i32(self.right_inset_dip, dpi)).min(right_limit_px.unwrap_or(width));
        if right <= left_offset_px
            || ((right - left_offset_px) as u64) < dip_to_px(MIN_INPUT_WIDTH_DIP, dpi)
        {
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
            left: bounds.left + left_offset_px,
            top,
            right: bounds.left + right,
            bottom,
        })
    }
}

pub(crate) const MIN_MANUAL_HEADER_HEIGHT_DIP: u32 = 16;
pub(crate) const MIN_MANUAL_INPUT_HEIGHT_DIP: u32 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualCropOverride {
    pub header_left_dip: u32,
    pub header_top_dip: u32,
    pub header_width_dip: u32,
    pub header_height_dip: u32,
    pub input_left_dip: u32,
    pub input_bottom_inset_dip: u32,
    pub input_width_dip: u32,
    pub input_height_dip: u32,
}

// Largest whole DIP coordinate that still fits after DIP-to-pixel conversion.
pub(crate) fn max_dip_within_px(px: i32, dpi: u32) -> u32 {
    if px < 0 || dpi == 0 {
        return 0;
    }
    (((px as u64 + 1) * BASE_DPI - 1) / u64::from(dpi)).min(u64::from(u32::MAX)) as u32
}

impl ManualCropOverride {
    pub fn clamp_for_window(mut self, window_rect: WindowRect, dpi: u32) -> Self {
        let bounds = window_rect.bounds;
        let width = max_dip_within_px(bounds.width().unwrap_or(0), dpi);
        let height = max_dip_within_px(bounds.height().unwrap_or(0), dpi);
        // Keep the minimum size even if the window is too small to compute valid rectangles.
        let header_limit = MAX_HEADER_DIP
            .min(height.saturating_sub(MIN_HEADER_INPUT_GAP_DIP + MIN_MANUAL_INPUT_HEIGHT_DIP));
        self.header_height_dip = self.header_height_dip.clamp(
            MIN_MANUAL_HEADER_HEIGHT_DIP,
            header_limit.max(MIN_MANUAL_HEADER_HEIGHT_DIP),
        );
        self.header_top_dip = self
            .header_top_dip
            .min(header_limit.saturating_sub(self.header_height_dip));
        let input_limit = MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP.min(height.saturating_sub(
            self.header_top_dip + self.header_height_dip + MIN_HEADER_INPUT_GAP_DIP,
        ));
        self.input_height_dip = self.input_height_dip.clamp(
            MIN_MANUAL_INPUT_HEIGHT_DIP,
            MAX_INPUT_HEIGHT_DIP
                .min(input_limit)
                .max(MIN_MANUAL_INPUT_HEIGHT_DIP),
        );
        self.input_bottom_inset_dip = self
            .input_bottom_inset_dip
            .min(input_limit.saturating_sub(self.input_height_dip));

        self.header_width_dip = self
            .header_width_dip
            .clamp(MIN_HEADER_WIDTH_DIP, width.max(MIN_HEADER_WIDTH_DIP));
        self.header_left_dip = self
            .header_left_dip
            .min(width.saturating_sub(self.header_width_dip));
        self.input_width_dip = self
            .input_width_dip
            .clamp(MIN_INPUT_WIDTH_DIP, width.max(MIN_INPUT_WIDTH_DIP));
        self.input_left_dip = self
            .input_left_dip
            .min(width.saturating_sub(self.input_width_dip));
        self
    }

    pub fn compute_rects(self, window_rect: WindowRect, dpi: u32) -> Option<(Rect, Rect)> {
        if window_rect.minimized || dpi == 0 {
            return None;
        }
        let bounds = window_rect.bounds;
        if (bounds.width()? as u64) < dip_to_px(MIN_HEADER_WIDTH_DIP.max(MIN_INPUT_WIDTH_DIP), dpi)
            || (bounds.height()? as u64)
                < dip_to_px(
                    MIN_MANUAL_HEADER_HEIGHT_DIP
                        + MIN_HEADER_INPUT_GAP_DIP
                        + MIN_MANUAL_INPUT_HEIGHT_DIP,
                    dpi,
                )
        {
            return None;
        }
        let cfg = self.clamp_for_window(window_rect, dpi);
        let px = |dip| dip_to_px_i32(dip, dpi);
        let header = Rect {
            left: bounds.left + px(cfg.header_left_dip),
            top: bounds.top + px(cfg.header_top_dip),
            right: bounds.left + px(cfg.header_left_dip) + px(cfg.header_width_dip),
            bottom: bounds.top + px(cfg.header_top_dip + cfg.header_height_dip),
        };
        let input = Rect {
            left: bounds.left + px(cfg.input_left_dip),
            top: bounds.bottom - px(cfg.input_bottom_inset_dip) - px(cfg.input_height_dip),
            right: bounds.left + px(cfg.input_left_dip) + px(cfg.input_width_dip),
            bottom: bounds.bottom - px(cfg.input_bottom_inset_dip),
        };
        if header.intersect(bounds)? != header
            || input.intersect(bounds)? != input
            || input.top - header.bottom < px(MIN_HEADER_INPUT_GAP_DIP)
        {
            return None;
        }
        Some((header, input))
    }

    pub fn from_rects(
        window_rect: WindowRect,
        dpi: u32,
        header: Rect,
        input: Rect,
    ) -> Option<Self> {
        let bounds = window_rect.bounds;
        bounds.width()?;
        bounds.height()?;
        if header.intersect(bounds)? != header || input.intersect(bounds)? != input {
            return None;
        }
        let dip = |px| max_dip_within_px(px, dpi);
        let header_top_dip = dip(header.top - bounds.top);
        let cfg = Self {
            header_left_dip: dip(header.left - bounds.left),
            header_top_dip,
            header_width_dip: dip(header.width()?),
            header_height_dip: dip(header.bottom - bounds.top) - header_top_dip,
            input_left_dip: dip(input.left - bounds.left),
            input_bottom_inset_dip: dip(bounds.bottom - input.bottom),
            input_width_dip: dip(input.width()?),
            input_height_dip: dip(input.height()?),
        }
        .clamp_for_window(window_rect, dpi);
        cfg.compute_rects(window_rect, dpi)?;
        Some(cfg)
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

pub fn crop_bgra_x(
    pixels: &[u8],
    width: i32,
    height: i32,
    x_start: i32,
    x_end: i32,
) -> Option<Vec<u8>> {
    if bgra_len(width, height) != Some(pixels.len())
        || x_start < 0
        || x_start >= x_end
        || x_end > width
    {
        return None;
    }
    let mut cropped = Vec::with_capacity(bgra_len(x_end - x_start, height)?);
    let byte_range = x_start as usize * 4..x_end as usize * 4;
    for row in pixels.chunks_exact(width as usize * 4) {
        cropped.extend_from_slice(&row[byte_range.clone()]);
    }
    Some(cropped)
}

pub(crate) fn max_rgb_diff(a: &[u8], b: &[u8]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

struct ColumnStats {
    bgr: [u8; 3],
    uniform_percent: usize,
}

struct SplitterScan<'a> {
    pixels: &'a [u8],
    width: usize,
    height: usize,
    scan_left: i64,
    window_width: i64,
}

impl<'a> SplitterScan<'a> {
    fn new(pixels: &'a [u8], rect: Rect, bounds: Rect, dpi: u32) -> Option<Self> {
        let (width, height) = (rect.width()?, rect.height()?);
        if height < 16 || dpi == 0 || bgra_len(width, height) != Some(pixels.len()) {
            return None;
        }
        Some(Self {
            pixels,
            width: width as usize,
            height: height as usize,
            scan_left: i64::from(rect.left) - i64::from(bounds.left),
            window_width: i64::from(bounds.width()?),
        })
    }

    fn columns(&self, start: i64, end: i64) -> Option<(usize, usize)> {
        let start = (start - self.scan_left).max(4);
        let end = (end - self.scan_left).min(self.width as i64 - 5);
        (start <= end).then_some((start as usize, end as usize))
    }

    fn row_range(&self) -> std::ops::Range<usize> {
        4..self.height - 4
    }

    fn pixel(&self, col: usize, row: usize) -> &[u8] {
        let offset = (row * self.width + col) * 4;
        &self.pixels[offset..offset + 3]
    }

    fn stats(
        &self,
        cols: std::ops::RangeInclusive<usize>,
        rows: impl Iterator<Item = usize> + Clone,
    ) -> Vec<ColumnStats> {
        let count = rows.clone().count();
        let mut samples: [Vec<u8>; 4] = std::array::from_fn(|_| Vec::with_capacity(count));
        cols.map(|col| {
            for channel in &mut samples {
                channel.clear();
            }
            for y in rows.clone() {
                let [b, g, r] = self.pixel(col, y).try_into().unwrap();
                let luma = ((u16::from(b) + u16::from(g) + u16::from(r)) / 3) as u8;
                for (channel, value) in samples.iter_mut().zip([b, g, r, luma]) {
                    channel.push(value);
                }
            }
            let [b, g, r, luma] = samples
                .each_mut()
                .map(|channel| *channel.select_nth_unstable(count / 2).1);
            let uniform = samples[3]
                .iter()
                .filter(|&&v| v.abs_diff(luma) <= 6)
                .count();
            ColumnStats {
                bgr: [b, g, r],
                uniform_percent: uniform * 100 / count,
            }
        })
        .collect()
    }

    fn offset(&self, col: usize) -> Option<i32> {
        i32::try_from(self.scan_left + col as i64).ok()
    }
}

pub fn detect_sidebar_splitter_x(
    scan_pixels: &[u8],
    scan_rect: Rect,
    window_bounds: Rect,
    dpi: u32,
) -> Option<i32> {
    let scan = SplitterScan::new(scan_pixels, scan_rect, window_bounds, dpi)?;
    let (start, end) = scan.columns(
        dip_to_px(180, dpi) as i64,
        (dip_to_px(520, dpi) as i64).min(scan.window_width * 60 / 100),
    )?;
    let rows = scan.row_range();
    let margins = (2..scan.height - 2).filter(|&y| y < 10 || y >= scan.height - 10);
    let margin_count = margins.clone().count();
    let first = start - 4;
    let full = scan.stats(first..=end + 4, rows.clone());
    let edges = scan.stats(first..=end + 4, margins.clone());
    let mut best = None;
    for col in start..=end {
        let (center, right) = (&full[col - first], &full[col + 3 - first]);
        if center.uniform_percent < 85 || right.uniform_percent < 85 {
            continue;
        }

        let (mut left_edges, mut right_edges) = (0, 0);
        for y in rows.clone() {
            let pixel = scan.pixel(col, y);
            let left = max_rgb_diff(pixel, scan.pixel(col - 3, y));
            let right = max_rgb_diff(pixel, scan.pixel(col + 3, y));
            left_edges += usize::from(left >= 3);
            right_edges += usize::from(right >= 3);
        }
        let left_margin_contrast = max_rgb_diff(&edges[col - 3 - first].bgr, &center.bgr);
        let is_line = right_edges * 100 >= rows.len() * 80
            && (left_edges * 100 >= rows.len() * 65 || left_margin_contrast >= 3);
        let left_margin = &edges[col - 4 - first];
        let step_strength = max_rgb_diff(&left_margin.bgr, &right.bgr);
        let is_step = left_margin.uniform_percent >= 80
            && step_strength >= 3
            && margins
                .clone()
                .filter(|&y| max_rgb_diff(scan.pixel(col - 1, y), scan.pixel(col, y)) >= 3)
                .count()
                * 100
                >= margin_count * 80;

        if is_line || is_step {
            // Rank with margin colors so the + button cannot boost a nearby column's score.
            let line_score = if is_line {
                u16::from(left_margin_contrast) + u16::from(max_rgb_diff(&center.bgr, &right.bgr))
            } else {
                0
            };
            let step_score = if is_step {
                let adjacent = max_rgb_diff(&edges[col - 1 - first].bgr, &edges[col - first].bgr);
                u16::from(step_strength.min(adjacent))
            } else {
                0
            };
            best = best.max(Some((line_score.max(step_score), col)));
        }
    }
    scan.offset(best?.1)
}

pub fn detect_right_pane_splitter_x(
    scan_pixels: &[u8],
    scan_rect: Rect,
    window_bounds: Rect,
    dpi: u32,
    left_offset_px: i32,
) -> Option<i32> {
    let scan = SplitterScan::new(scan_pixels, scan_rect, window_bounds, dpi)?;
    let (start, end) = scan.columns(
        i64::from(left_offset_px) + i64::from(dip_to_px_i32(260, dpi)),
        scan.window_width - i64::from(dip_to_px_i32(180, dpi)),
    )?;
    let rows = scan.row_range();
    let first = start - 3;
    let stats = scan.stats(first..=end + 4, rows.clone());
    for col in start..=end {
        let (center, left, right) = (
            &stats[col - first],
            &stats[col - 3 - first],
            &stats[col + 4 - first],
        );
        if center.uniform_percent < 85 || left.uniform_percent < 85 {
            continue;
        }
        let (mut left_edges, mut right_edges) = (0, 0);
        for y in rows.clone() {
            let pixel = scan.pixel(col, y);
            left_edges += usize::from(max_rgb_diff(pixel, scan.pixel(col - 3, y)) >= 3);
            right_edges += usize::from(max_rgb_diff(pixel, scan.pixel(col + 3, y)) >= 3);
        }
        let is_line = left_edges * 100 >= rows.len() * 80 && right_edges * 100 >= rows.len() * 65;
        // Require the center to reach the step before returning its X coordinate.
        let is_step = right.uniform_percent >= 85
            && max_rgb_diff(&left.bgr, &right.bgr) >= 3
            && max_rgb_diff(&left.bgr, &center.bgr) >= 3;
        if is_line || is_step {
            return scan.offset(col);
        }
    }
    None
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
                left: 105,
                top: 100,
                right: 485,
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
                left: 257,
                top: 100,
                right: 827,
                bottom: 196
            }
        );
    }

    #[test]
    fn caps_wide_titles_and_applies_the_right_splitter_to_both_bands() {
        let window = window(2305, 1399);
        let dpi = 144;
        let left = 477;
        let config = HeaderCropConfig::default();
        let header = config
            .compute_header_rect_with_left(window, dpi, left)
            .unwrap();
        assert_eq!(header.width(), Some(570));
        let uncapped = HeaderCropConfig {
            max_width_dip: 0,
            ..config
        };
        assert_eq!(
            uncapped
                .compute_header_rect_with_left(window, dpi, left)
                .unwrap()
                .right,
            window.bounds.right - 210
        );
        let right = 982;
        let header = config
            .compute_header_rect_with_bounds(window, dpi, left, Some(right))
            .unwrap();
        let input = InputCropConfig::default()
            .compute_input_rect_with_bounds(window, dpi, header, left, Some(right))
            .unwrap();
        assert_eq!(header.right, window.bounds.left + right);
        assert_eq!(input.right, header.right);
        assert!(
            config
                .compute_header_rect_with_bounds(window, dpi, left, Some(left + 71))
                .is_none()
        );
        assert!(
            InputCropConfig::default()
                .compute_input_rect_with_bounds(window, dpi, header, left, Some(left + 71))
                .is_none()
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
                left: LeftAnchor::Ratio(f64::NAN),
                ..Default::default()
            },
        ] {
            assert!(config.compute_header_rect(window, 96).is_none());
        }
    }

    #[test]
    fn scan_stays_in_the_top_band_and_is_only_available_for_auto_anchors() {
        let window = window(1500, 900);
        let config = HeaderCropConfig {
            top_inset_dip: 12,
            height_dip: u32::MAX,
            ..Default::default()
        };
        assert_eq!(
            config.compute_header_scan_rect(window, 144),
            Some(Rect {
                left: window.bounds.left,
                top: window.bounds.top + 18,
                right: window.bounds.right - 210,
                bottom: window.bounds.top + 144,
            })
        );
        for left in [LeftAnchor::Ratio(0.30), LeftAnchor::FixedDip(310)] {
            let config = HeaderCropConfig { left, ..config };
            assert!(config.compute_header_scan_rect(window, 144).is_none());
        }
    }

    #[test]
    fn explicit_anchors_and_offsets_use_the_same_width_constraints() {
        let window = window(1200, 900);
        let dpi = 144;
        let header = HeaderCropConfig::default();
        let input = InputCropConfig::default();
        for (left, offset) in [
            (LeftAnchor::Ratio(0.3), 360),
            (LeftAnchor::FixedDip(310), 465),
        ] {
            let header_config = HeaderCropConfig { left, ..header };
            let input_config = InputCropConfig { left, ..input };
            let rect = header_config.compute_header_rect(window, dpi).unwrap();
            assert_eq!(rect.left, window.bounds.left + offset);
            assert_eq!(
                input_config
                    .compute_input_rect(window, dpi, rect)
                    .unwrap()
                    .left,
                rect.left
            );
        }
        let rect = header
            .compute_header_rect_with_left(window, dpi, 477)
            .unwrap();
        assert_eq!(
            input
                .compute_input_rect_with_left(window, dpi, rect, 477)
                .unwrap()
                .left,
            rect.left
        );
        assert!(
            header
                .compute_header_rect_with_left(window, dpi, -1)
                .is_none()
        );
        assert!(
            input
                .compute_input_rect_with_left(window, dpi, rect, -1)
                .is_none()
        );
        assert!(
            header
                .compute_header_rect_with_left(window, dpi, 919)
                .is_none()
        );
        assert!(
            input
                .compute_input_rect_with_left(window, dpi, rect, 1093)
                .is_none()
        );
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
            assert_eq!(input.left, window.bounds.left + (305 * dpi / 96) as i32);
            assert_eq!(window.bounds.right - input.right, (24 * dpi / 96) as i32);
            assert_eq!(window.bounds.bottom - input.bottom, (44 * dpi / 96) as i32);
            assert_eq!(
                window.bounds.bottom - input.top,
                ((44 * dpi / 96) + (96 * dpi / 96)) as i32
            );
            assert_eq!(input.height().unwrap(), (96 * dpi / 96) as i32);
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
        assert_eq!(input.height(), Some(225));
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
        // 64 DIP header + 80 DIP gap + 96 DIP input + 44 DIP bottom inset.
        for (width, height, dpi, minimized, valid) in [
            (480, 284, 96, false, true),
            (480, 283, 96, false, false),
            (479, 284, 96, false, false),
            (480, 284, 96, true, false),
            (720, 426, 144, false, true),
            (720, 425, 144, false, false),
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
    fn fallback_scales_fixed_dip_and_caps_it_at_narrow_widths() {
        assert_eq!(fallback_left_offset_px(1200, 144, 305), 457);
        assert_eq!(fallback_left_offset_px(1800, 144, 305), 457);
        assert_eq!(fallback_left_offset_px(721, 144, 305), 324);
        assert_eq!(fallback_left_offset_px(1200, 144, u32::MAX), 540);
        assert_eq!(fallback_left_offset_px(0, 144, 305), 0);
        assert_eq!(fallback_left_offset_px(-1, 144, 305), 0);
        assert_eq!(fallback_left_offset_px(1200, 0, 305), 0);
        assert_eq!(px_to_dip_rounded(457, 144), 305);
        assert_eq!(px_to_dip_rounded(477, 144), 318);
        assert_eq!(px_to_dip_rounded(-1, 144), 0);
        assert_eq!(px_to_dip_rounded(457, 0), 0);
    }

    #[test]
    fn slices_only_requested_bgra_columns_in_each_row() {
        let pixels: Vec<u8> = (0..32).collect();
        assert_eq!(
            crop_bgra_x(&pixels, 4, 2, 1, 3),
            Some([&pixels[4..12], &pixels[20..28]].concat())
        );
        assert_eq!(crop_bgra_x(&pixels, 4, 2, 0, 4), Some(pixels.clone()));
        for (width, height, start, end) in [
            (4, 2, -1, 3),
            (4, 2, 1, 5),
            (4, 2, 2, 2),
            (4, 2, 3, 2),
            (4, 1, 1, 3),
            (0, 2, 1, 3),
        ] {
            assert!(crop_bgra_x(&pixels, width, height, start, end).is_none());
        }
    }

    fn synthetic_scan(
        window: WindowRect,
        dpi: u32,
        [sidebar, chat, search, icon_rail]: [[u8; 3]; 4],
        line: Option<[u8; 3]>,
    ) -> (Rect, Vec<u8>) {
        let rect = HeaderCropConfig::default()
            .compute_header_scan_rect(window, dpi)
            .unwrap();
        let height = rect.height().unwrap();
        let width = rect.width().unwrap();
        let splitter = dip_to_px_i32(310, dpi);
        let search_columns = dip_to_px_i32(190, dpi)..dip_to_px_i32(280, dpi);
        let search_rows = height / 4..height * 7 / 10;
        let mut pixels = Vec::with_capacity(bgra_len(width, height).unwrap());
        for y in 0..height {
            for x in 0..width {
                let [b, g, r] = if x < dip_to_px_i32(60, dpi) {
                    icon_rail
                } else if x == splitter {
                    line.unwrap_or(chat)
                } else if x >= splitter {
                    chat
                } else if search_rows.contains(&y) && search_columns.contains(&x) {
                    search
                } else {
                    sidebar
                };
                pixels.extend_from_slice(&[b, g, r, 255]);
            }
        }
        (rect, pixels)
    }

    #[test]
    fn detects_full_height_splitter_in_narrow_and_wide_light_and_dark_windows() {
        let dpi = 144;
        let splitter = dip_to_px_i32(310, dpi);
        for width_dip in [800, 1200] {
            let window = window(dip_to_px_i32(width_dip, dpi), 900);
            for (sidebar, chat, search, rail, line) in [
                (245, 255, 165, 110, 200),
                (34, 34, 100, 125, 22),
                (34, 58, 100, 125, 46),
            ] {
                let (rect, pixels) = synthetic_scan(
                    window,
                    dpi,
                    [[sidebar; 3], [chat; 3], [search; 3], [rail; 3]],
                    Some([line; 3]),
                );
                assert_eq!(
                    detect_sidebar_splitter_x(&pixels, rect, window.bounds, dpi),
                    Some(splitter)
                );
            }
        }
    }

    #[test]
    fn detects_the_exact_color_step_with_a_clipped_scan_origin() {
        let dpi = 144;
        let window = window(1200, 900);
        let (rect, pixels) = synthetic_scan(
            window,
            dpi,
            [[36, 32, 32], [32, 36, 32], [100; 3], [125; 3]],
            None,
        );
        let skip = dip_to_px_i32(160, dpi);
        let width = rect.width().unwrap();
        let pixels = crop_bgra_x(&pixels, width, rect.height().unwrap(), skip, width).unwrap();
        let clipped = Rect {
            left: rect.left + skip,
            ..rect
        };
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, clipped, window.bounds, dpi),
            Some(465)
        );
    }

    #[test]
    fn prefers_the_rightmost_equally_strong_full_height_line() {
        let window = window(1200, 800);
        let (rect, mut pixels) = synthetic_scan(
            window,
            96,
            [[245; 3], [245; 3], [160; 3], [110; 3]],
            Some([220; 3]),
        );
        for row in pixels.chunks_exact_mut(rect.width().unwrap() as usize * 4) {
            row[185 * 4..185 * 4 + 3].fill(220);
        }
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, window.bounds, 96),
            Some(310)
        );
    }

    #[test]
    fn detects_low_contrast_dark_splitter_next_to_plus_button() {
        let dpi = 144;
        let window = window(2305, 1399);
        let divider = 465usize;
        for (sidebar, line) in [(46, Some([42; 3])), (43, None)] {
            let (rect, mut pixels) =
                synthetic_scan(window, dpi, [[sidebar; 3], [46; 3], [72; 3], [55; 3]], line);
            for (y, row) in pixels
                .chunks_exact_mut(rect.width().unwrap() as usize * 4)
                .enumerate()
            {
                if (16..75).contains(&y) {
                    row[(divider - 4) * 4..(divider - 4) * 4 + 3].fill(72);
                    // The button covers the left probe for most rows, with a color near the line.
                    row[(divider - 3) * 4..(divider - 3) * 4 + 3].fill(43);
                    if (41..47).contains(&y) {
                        row[(divider - 12) * 4..(divider - 5) * 4].fill(72);
                    }
                }
            }
            assert_eq!(
                detect_sidebar_splitter_x(&pixels, rect, window.bounds, dpi),
                Some(divider as i32)
            );
        }
    }

    #[test]
    fn detects_leftmost_right_pane_splitter_in_a_1537_dip_window() {
        let dpi = 144;
        let window = window(2305, 1399);
        let full = HeaderCropConfig::default()
            .compute_header_scan_rect(window, dpi)
            .unwrap();
        let scan = Rect {
            left: full.left + 120,
            ..full
        };
        let divider = 1350;
        for pure_step in [false, true] {
            let mut pixels = Vec::new();
            for y in 0..scan.height().unwrap() {
                for x in scan.left..scan.right {
                    let x = x - window.bounds.left;
                    let gray = match x {
                        840 | 1700 => 30, // Before the search range or after the chat boundary.
                        1100 if (15..60).contains(&y) => 35,
                        x if x == divider && !pure_step => 43,
                        x if x >= divider && pure_step => 50,
                        _ => 46,
                    };
                    pixels.extend([gray, gray, gray, 255]);
                }
            }
            assert_eq!(
                detect_right_pane_splitter_x(&pixels, scan, window.bounds, dpi, 477),
                Some(divider)
            );
        }
    }

    #[test]
    fn manual_crop_round_trips_across_dpi_scales() {
        let window = window(2305, 1399);
        let cfg = ManualCropOverride {
            header_left_dip: 319,
            header_top_dip: 12,
            header_width_dip: 331,
            header_height_dip: 64,
            input_left_dip: 314,
            input_bottom_inset_dip: 47,
            input_width_dip: 537,
            input_height_dip: 103,
        };
        for dpi in [96, 120, 144, 157, 192] {
            let (header, input) = cfg.compute_rects(window, dpi).unwrap();
            assert_eq!(
                ManualCropOverride::from_rects(window, dpi, header, input),
                Some(cfg)
            );
        }
    }

    #[test]
    fn manual_crop_clamps_untrusted_values_and_keeps_the_privacy_gap() {
        let cfg = ManualCropOverride {
            header_left_dip: u32::MAX,
            header_top_dip: u32::MAX,
            header_width_dip: 0,
            header_height_dip: u32::MAX,
            input_left_dip: u32::MAX,
            input_bottom_inset_dip: u32::MAX,
            input_width_dip: 0,
            input_height_dip: u32::MAX,
        };
        for dpi in [96, 120, 144, 157, 192] {
            for height in [116, 240, 402, 1000] {
                let position = window(dip_to_px_i32(650, dpi), dip_to_px_i32(height, dpi));
                let clamped = cfg.clamp_for_window(position, dpi);
                let (header, input) = cfg.compute_rects(position, dpi).unwrap();
                assert_eq!(clamped.clamp_for_window(position, dpi), clamped);
                assert!(clamped.header_top_dip + clamped.header_height_dip <= MAX_HEADER_DIP);
                assert!(
                    clamped.input_bottom_inset_dip + clamped.input_height_dip
                        <= MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP
                );
                assert!((16..=96).contains(&clamped.header_height_dip));
                assert!((20..=180).contains(&clamped.input_height_dip));
                assert_eq!(header.right, header.right.min(position.bounds.right));
                assert_eq!(input.right, input.right.min(position.bounds.right));
                assert_eq!(header.width(), Some(dip_to_px_i32(48, dpi)));
                assert_eq!(input.width(), Some(dip_to_px_i32(48, dpi)));
                assert!(input.top - header.bottom >= dip_to_px_i32(80, dpi));
            }
        }
        assert!(cfg.compute_rects(window(999, 115), 96).is_none());
        assert!(cfg.compute_rects(window(47, 600), 96).is_none());
        assert!(cfg.compute_rects(window(999, 600), 0).is_none());
    }

    #[test]
    fn ignores_a_search_box_without_a_splitter_and_rejects_invalid_scans() {
        let window = window(1200, 900);
        let (rect, pixels) = synthetic_scan(window, 144, [[34; 3]; 4], None);
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, window.bounds, 144),
            None
        );
        let (rect, pixels) =
            synthetic_scan(window, 144, [[34; 3], [34; 3], [100; 3], [125; 3]], None);
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, window.bounds, 144),
            None
        );
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, window.bounds, 0),
            None
        );
        assert_eq!(
            detect_sidebar_splitter_x(&pixels[..16], rect, window.bounds, 144),
            None
        );
        let short = Rect {
            bottom: rect.top + 15,
            ..rect
        };
        let len = bgra_len(short.width().unwrap(), 15).unwrap();
        assert_eq!(
            detect_sidebar_splitter_x(&pixels[..len], short, window.bounds, 144),
            None
        );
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
