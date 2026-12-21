use serde::Serialize;

pub const MAX_HEADER_DIP: u32 = 96;
const AUTO_HEADER_DIP: u32 = 72;
const BASE_DPI: u64 = 96;
const MIN_WINDOW_WIDTH_DIP: u32 = 480;
const MIN_WINDOW_HEIGHT_DIP: u32 = 240;
pub(crate) const MIN_HEADER_WIDTH_DIP: u32 = 48;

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
    pub right_inset_dip: Option<u32>,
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
            right_inset_dip: None,
            top_inset_dip: 0,
            height_dip: AUTO_HEADER_DIP,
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
        if !matches!(self.left, LeftAnchor::AutoSplitter { .. })
            || window_rect.minimized
            || dpi == 0
        {
            return None;
        }
        let bounds = window_rect.bounds;
        if bounds.width()? < dip_to_px_i32(MIN_HEADER_WIDTH_DIP, dpi)
            || bounds.height()? < dip_to_px_i32(MIN_WINDOW_HEIGHT_DIP, dpi)
        {
            return None;
        }
        self.vertical_band(bounds, dpi, AUTO_HEADER_DIP.min(MAX_HEADER_DIP))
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

        let mut right = width - dip_to_px_i32(self.right_inset_dip.unwrap_or(140), dpi);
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

        Some(Rect {
            left: bounds.left + left_offset_px,
            right: bounds.left + right,
            ..self.vertical_band(bounds, dpi, MAX_HEADER_DIP)?
        })
    }

    fn vertical_band(self, bounds: Rect, dpi: u32, limit_dip: u32) -> Option<Rect> {
        let height = bounds.height()? as u64;
        // Bound the bottom relative to the window top, including any top inset.
        let bottom_dip = self
            .top_inset_dip
            .saturating_add(self.height_dip)
            .min(limit_dip);
        let top = dip_to_px(self.top_inset_dip, dpi).min(height) as i32;
        let bottom = dip_to_px(bottom_dip, dpi).min(height) as i32;
        if bottom <= top {
            return None;
        }

        Some(Rect {
            top: bounds.top + top,
            bottom: bounds.top + bottom,
            ..bounds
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

pub fn crop_bgra_rect(pixels: &[u8], scan_rect: Rect, target: Rect) -> Option<Vec<u8>> {
    let (width, height) = (scan_rect.width()?, scan_rect.height()?);
    if bgra_len(width, height) != Some(pixels.len()) || target.intersect(scan_rect)? != target {
        return None;
    }
    let (target_width, target_height) = (target.width()?, target.height()?);
    let mut cropped = Vec::with_capacity(bgra_len(target_width, target_height)?);
    let byte_range =
        (target.left - scan_rect.left) as usize * 4..(target.right - scan_rect.left) as usize * 4;
    let first_row = (target.top - scan_rect.top) as usize;
    for row in pixels
        .chunks_exact(width as usize * 4)
        .skip(first_row)
        .take(target_height as usize)
    {
        cropped.extend_from_slice(&row[byte_range.clone()]);
    }
    Some(cropped)
}

pub(crate) fn median_bgr<'a>(pixels: impl Iterator<Item = &'a [u8]>) -> Option<[u8; 3]> {
    let mut channels: [Vec<u8>; 3] = Default::default();
    for pixel in pixels {
        for (channel, &value) in channels.iter_mut().zip(pixel) {
            channel.push(value);
        }
    }
    let count = channels[0].len();
    (count > 0).then(|| {
        channels
            .each_mut()
            .map(|c| *c.select_nth_unstable(count / 2).1)
    })
}

pub(crate) fn max_rgb_diff(a: &[u8], b: &[u8]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[derive(Clone, Copy)]
struct BgraView<'a> {
    pixels: &'a [u8],
    width: usize,
}

impl<'a> BgraView<'a> {
    fn new(pixels: &'a [u8], width: i32, height: i32) -> Option<Self> {
        (bgra_len(width, height) == Some(pixels.len())).then_some(Self {
            pixels,
            width: width as usize,
        })
    }

    fn pixel(&self, col: usize, row: usize) -> &'a [u8] {
        let offset = (row * self.width + col) * 4;
        &self.pixels[offset..offset + 3]
    }
}

pub fn detect_header_content_top_y(scan_pixels: &[u8], width: i32, height: i32, dpi: u32) -> i32 {
    let end = (height / 2).min(dip_to_px_i32(36, dpi));
    if end <= 4 {
        return 0;
    }
    let Some(image) = BgraView::new(scan_pixels, width, height) else {
        return 0;
    };
    let cols = image.width / 4..image.width - image.width / 4;
    let top_bar = median_bgr(cols.clone().map(|x| image.pixel(x, 2))).unwrap();
    (4..end)
        .find(|&y| {
            cols.clone()
                .filter(|&x| max_rgb_diff(image.pixel(x, y as usize), &top_bar) >= 5)
                .count()
                * 100
                >= cols.len() * 60
        })
        .unwrap_or(0)
}

struct ColumnStats {
    bgr: [u8; 3],
    luma: u8,
    uniform_percent: usize,
}

struct SplitterScan<'a> {
    image: BgraView<'a>,
    rows: std::ops::Range<usize>,
    scan_left: i64,
    window_width: i64,
}

impl<'a> SplitterScan<'a> {
    fn new_with_top(
        pixels: &'a [u8],
        rect: Rect,
        bounds: Rect,
        dpi: u32,
        content_top: i32,
    ) -> Option<Self> {
        let (width, height) = (rect.width()?, rect.height()?);
        let image = BgraView::new(pixels, width, height)?;
        if dpi == 0 || height - content_top < 20 {
            return None;
        }
        Some(Self {
            image,
            rows: (content_top + 4) as usize..(height - 4) as usize,
            scan_left: i64::from(rect.left) - i64::from(bounds.left),
            window_width: i64::from(bounds.width()?),
        })
    }

    fn new(pixels: &'a [u8], rect: Rect, bounds: Rect, dpi: u32) -> Option<Self> {
        let (width, height) = (rect.width()?, rect.height()?);
        let content_top = detect_header_content_top_y(pixels, width, height, dpi);
        Self::new_with_top(pixels, rect, bounds, dpi, content_top)
    }

    fn columns(&self, start: i64, end: i64) -> Option<(usize, usize)> {
        let start = (start - self.scan_left).max(4);
        let end = (end - self.scan_left).min(self.image.width as i64 - 5);
        (start <= end).then_some((start as usize, end as usize))
    }

    fn edge_rows(&self) -> impl Iterator<Item = usize> + Clone + '_ {
        self.rows
            .clone()
            .filter(|&y| y - self.rows.start < 8 || self.rows.end - y <= 8)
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
                let [b, g, r] = self.image.pixel(col, y).try_into().unwrap();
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
                luma,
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
    detect_sidebar_splitter_x_with_scan(&scan, dpi)
}

pub(crate) fn detect_sidebar_splitter_x_with_top(
    scan_pixels: &[u8],
    scan_rect: Rect,
    window_bounds: Rect,
    dpi: u32,
    content_top: i32,
) -> Option<i32> {
    let scan = SplitterScan::new_with_top(scan_pixels, scan_rect, window_bounds, dpi, content_top)?;
    detect_sidebar_splitter_x_with_scan(&scan, dpi)
}

fn detect_sidebar_splitter_x_with_scan(scan: &SplitterScan<'_>, dpi: u32) -> Option<i32> {
    let (start, end) = scan.columns(
        dip_to_px(180, dpi) as i64,
        (dip_to_px(520, dpi) as i64)
            .min((scan.window_width * 60 / 100).max(dip_to_px(320, dpi) as i64))
            .min(scan.window_width - dip_to_px(10 + MIN_HEADER_WIDTH_DIP, dpi) as i64),
    )?;
    let rows = scan.rows.clone();
    let margins = scan.edge_rows();
    let margin_count = margins.clone().count();
    let first = start - 4;
    let full = scan.stats(first..=end + 4, rows.clone());
    let edges = scan.stats(first..=end + 4, margins.clone());
    let mut best = None;
    for col in start..=end {
        let (center, right) = (&full[col - first], &full[col + 3 - first]);
        if right.uniform_percent < 80 {
            continue;
        }

        let (mut left_edges, mut right_edges, mut full_steps) = (0, 0, 0);
        for y in rows.clone() {
            let pixel = scan.image.pixel(col, y);
            let left = max_rgb_diff(pixel, scan.image.pixel(col - 3, y));
            let right_pixel = scan.image.pixel(col + 3, y);
            let adjacent = max_rgb_diff(pixel, scan.image.pixel(col - 1, y));
            left_edges += usize::from(left >= 3);
            right_edges += usize::from(max_rgb_diff(pixel, right_pixel) >= 3);
            full_steps += usize::from(
                adjacent >= 6
                    && max_rgb_diff(pixel, &right.bgr) < 6
                    && max_rgb_diff(right_pixel, &right.bgr) < 6,
            );
        }
        let left_margin_contrast = max_rgb_diff(&edges[col - 3 - first].bgr, &center.bgr);
        let is_legacy_candidate = center.uniform_percent >= 85 && right.uniform_percent >= 85;
        let is_line = is_legacy_candidate
            && right_edges * 100 >= rows.len() * 80
            && (left_edges * 100 >= rows.len() * 65 || left_margin_contrast >= 3);
        let left_margin = &edges[col - 4 - first];
        let step_strength = max_rgb_diff(&left_margin.bgr, &right.bgr);
        let is_step = is_legacy_candidate
            && left_margin.uniform_percent >= 80
            && step_strength >= 3
            && margins
                .clone()
                .filter(|&y| {
                    max_rgb_diff(scan.image.pixel(col - 1, y), scan.image.pixel(col, y)) >= 3
                })
                .count()
                * 100
                >= margin_count * 80;

        let is_full_step = step_strength >= 6 && full_steps * 100 >= rows.len() * 80;
        if is_line || is_step || is_full_step {
            // A dark chat can brighten at the right pane, past the usual sidebar.
            if !is_line
                && scan.scan_left + col as i64 > dip_to_px(380, dpi) as i64
                && left_margin.luma < 90
                && right.luma < 90
                && right.luma > left_margin.luma + 4
            {
                continue;
            }
            // Rank with margin colors so the + button cannot boost a nearby column's score.
            let line_score = if is_line {
                u16::from(left_margin_contrast) + u16::from(max_rgb_diff(&center.bgr, &right.bgr))
            } else {
                0
            };
            let step_score = if is_step || is_full_step {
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
    detect_right_pane_splitter_x_with_scan(&scan, dpi, left_offset_px)
}

pub(crate) fn detect_right_pane_splitter_x_with_top(
    scan_pixels: &[u8],
    scan_rect: Rect,
    window_bounds: Rect,
    dpi: u32,
    left_offset_px: i32,
    content_top: i32,
) -> Option<i32> {
    let scan = SplitterScan::new_with_top(scan_pixels, scan_rect, window_bounds, dpi, content_top)?;
    detect_right_pane_splitter_x_with_scan(&scan, dpi, left_offset_px)
}

fn detect_right_pane_splitter_x_with_scan(
    scan: &SplitterScan<'_>,
    dpi: u32,
    left_offset_px: i32,
) -> Option<i32> {
    let (start, end) = scan.columns(
        i64::from(left_offset_px) + i64::from(dip_to_px_i32(200, dpi)),
        scan.window_width - i64::from(dip_to_px_i32(120, dpi)),
    )?;
    let rows = scan.rows.clone();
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
            let pixel = scan.image.pixel(col, y);
            left_edges += usize::from(max_rgb_diff(pixel, scan.image.pixel(col - 3, y)) >= 3);
            right_edges += usize::from(max_rgb_diff(pixel, scan.image.pixel(col + 3, y)) >= 3);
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NarrowHeaderAnchor {
    pub chat_left_px: i32,
    pub title_left_px: i32,
}

pub fn detect_narrow_header_anchor(
    scan_pixels: &[u8],
    scan_rect: Rect,
    window_bounds: Rect,
    dpi: u32,
) -> Option<NarrowHeaderAnchor> {
    let scan = SplitterScan::new(scan_pixels, scan_rect, window_bounds, dpi)?;
    detect_narrow_header_anchor_with_scan(&scan, dpi)
}

pub(crate) fn detect_narrow_header_anchor_with_top(
    scan_pixels: &[u8],
    scan_rect: Rect,
    window_bounds: Rect,
    dpi: u32,
    content_top: i32,
) -> Option<NarrowHeaderAnchor> {
    let scan = SplitterScan::new_with_top(scan_pixels, scan_rect, window_bounds, dpi, content_top)?;
    detect_narrow_header_anchor_with_scan(&scan, dpi)
}

fn detect_narrow_header_anchor_with_scan(
    scan: &SplitterScan<'_>,
    dpi: u32,
) -> Option<NarrowHeaderAnchor> {
    let px = |dip| dip_to_px_i32(dip, dpi) as i64;
    let scan_col = |x: i64| (x - scan.scan_left).clamp(0, scan.image.width as i64) as usize;
    let bg_cols = scan_col(px(100))..scan_col(px(180).min(scan.window_width - px(20)));
    let chat_bg = median_bgr(
        scan.edge_rows()
            .flat_map(|y| bg_cols.clone().map(move |x| scan.image.pixel(x, y))),
    )?;
    let is_chat = |x, y| max_rgb_diff(scan.image.pixel(x, y), &chat_bg) < 6;
    let is_clean_column =
        |x| scan.rows.clone().filter(|&y| is_chat(x, y)).count() * 100 >= scan.rows.len() * 80;
    let clean_width = px(4).max(1) as usize;
    let rail = (scan_col(px(36)).max(1)..=scan_col(px(84)).min(scan.image.width - 1))
        .find(|&x| {
            x + clean_width <= scan.image.width
                && scan.rows.clone().filter(|&y| !is_chat(x - 1, y)).count() * 100
                    >= scan.rows.len() * 75
                && (x..x + clean_width).all(is_clean_column)
        })
        .unwrap_or_else(|| scan_col(px(48)).min(scan.image.width - 1));
    let first_col = (rail + clean_width).min(scan.image.width);
    let last_col = (rail + px(76) as usize).min(scan.image.width - 1);
    let contrast: Vec<_> = (first_col..=last_col)
        .map(|x| {
            scan.rows
                .clone()
                .map(|y| max_rgb_diff(scan.image.pixel(x, y), &chat_bg))
                .max()
                .unwrap()
        })
        .collect();
    let start = contrast.iter().position(|&contrast| contrast >= 6)?;
    if first_col + start > rail + px(48) as usize {
        return None;
    }
    let mut end = start + 1;
    while end < contrast.len() {
        if contrast[end] >= 6 {
            end += 1;
        } else if contrast.get(end + 1).is_some_and(|&contrast| contrast >= 6) {
            end += 2;
        } else {
            break;
        }
    }
    if !(px(4) as usize..=px(44) as usize).contains(&(end - start))
        || !contrast
            .get(end..end + clean_width)?
            .iter()
            .all(|&contrast| contrast < 6)
    {
        return None;
    }
    let mut strokes = contrast[start..end]
        .iter()
        .enumerate()
        .filter_map(|(col, &contrast)| (contrast >= 45).then_some(col));
    let (first_stroke, last_stroke) = (strokes.next()?, strokes.next_back()?);
    if last_stroke - first_stroke + 1 > px(16) as usize {
        return None;
    }
    let mut title_start = end + clean_width;
    if end - start <= px(16) as usize {
        // A bare arrow leaves a wider gap before the title than the hovered button.
        let title_search_end = (title_start + px(16) as usize).min(contrast.len());
        if let Some(gap) = contrast[title_start..title_search_end]
            .iter()
            .position(|&contrast| contrast >= 6)
        {
            title_start += gap;
        }
    }
    Some(NarrowHeaderAnchor {
        chat_left_px: scan.offset(rail)?,
        title_left_px: scan.offset(first_col + title_start)?,
    })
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
pub(crate) mod tests {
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
                bottom: 172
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
                bottom: 208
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
        assert_eq!(header.right, window.bounds.left + right);
        assert!(
            config
                .compute_header_rect_with_bounds(window, dpi, left, Some(left + 71))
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
                right_inset_dip: Some(u32::MAX),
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
                right: window.bounds.right,
                bottom: window.bounds.top + 108,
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
        for (left, offset) in [
            (LeftAnchor::Ratio(0.3), 360),
            (LeftAnchor::FixedDip(310), 465),
        ] {
            let header_config = HeaderCropConfig { left, ..header };
            let rect = header_config.compute_header_rect(window, dpi).unwrap();
            assert_eq!(rect.left, window.bounds.left + offset);
        }
        assert!(
            header
                .compute_header_rect_with_left(window, dpi, 477)
                .is_some()
        );
        assert!(
            header
                .compute_header_rect_with_left(window, dpi, -1)
                .is_none()
        );
        assert!(
            header
                .compute_header_rect_with_left(window, dpi, 919)
                .is_none()
        );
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
    fn slices_only_requested_bgra_rows_and_columns() {
        let scan = window(4, 4).bounds;
        let pixels: Vec<u8> = (0..64).collect();
        let target = Rect {
            left: scan.left + 1,
            right: scan.right - 1,
            top: scan.top + 1,
            bottom: scan.bottom - 1,
        };
        assert_eq!(
            crop_bgra_rect(&pixels, scan, target),
            Some([&pixels[20..28], &pixels[36..44]].concat())
        );
        assert_eq!(crop_bgra_rect(&pixels, scan, scan), Some(pixels.clone()));
        assert_eq!(crop_bgra_rect(&pixels[..63], scan, target), None);
        for invalid in [
            Rect {
                left: scan.left - 1,
                ..target
            },
            Rect {
                right: scan.right + 1,
                ..target
            },
            Rect {
                top: scan.top - 1,
                ..target
            },
            Rect {
                bottom: scan.bottom + 1,
                ..target
            },
            Rect {
                right: target.left,
                ..target
            },
            Rect {
                top: target.bottom,
                ..target
            },
        ] {
            assert_eq!(crop_bgra_rect(&pixels, scan, invalid), None);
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
        let clipped = Rect {
            left: rect.left + skip,
            ..rect
        };
        let pixels = crop_bgra_rect(&pixels, rect, clipped).unwrap();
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
                        770 | 1700 => 30, // Before the search range or after the chat boundary.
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
    fn right_pane_splitter_can_be_200_dip_from_the_title_or_120_dip_from_the_right() {
        let dpi = 144;
        let window = window(1204, 1400);
        let scan = HeaderCropConfig::default()
            .compute_header_scan_rect(window, dpi)
            .unwrap();
        let title_left = 150;
        for splitter in [450, 1024] {
            let row: Vec<_> = (0..scan.width().unwrap())
                .flat_map(|x| {
                    let gray = if x < splitter { 30 } else { 44 };
                    [gray, gray, gray, 255]
                })
                .collect();
            let pixels = row.repeat(scan.height().unwrap() as usize);
            assert_eq!(
                detect_right_pane_splitter_x(&pixels, scan, window.bounds, dpi, title_left),
                Some(splitter)
            );
        }
    }

    pub(crate) fn wechat_narrow_article_header() -> (WindowRect, Rect, Vec<u8>) {
        // The window bounds and DPI from the inspect capture, with the bare arrow from the JPEG.
        let window = WindowRect {
            bounds: Rect {
                left: 484,
                top: 102,
                right: 1688,
                bottom: 1502,
            },
            minimized: false,
        };
        let dpi = 144;
        let rect = HeaderCropConfig::default()
            .compute_header_scan_rect(window, dpi)
            .unwrap();
        let (width, height) = (rect.width().unwrap(), rect.height().unwrap());
        let splitter = dip_to_px_i32(431, dpi);
        let arrow_width = dip_to_px_i32(7, dpi);
        let title_start = 114 + arrow_width + dip_to_px_i32(16, dpi);
        let mut pixels = Vec::with_capacity(bgra_len(width, height).unwrap());
        for y in 0..height {
            let arrow_x = 114 + (y - 73).abs() / 2;
            for x in 0..width {
                let color = if y < 48 || x < 84 {
                    [41, 39, 39]
                } else if (57..=89).contains(&y) && (arrow_x..arrow_x + 2).contains(&x) {
                    [173; 3]
                } else if (62..83).contains(&y)
                    && (title_start..title_start + 132).contains(&x)
                    && ((x - title_start) % 22 < 2 || y % 7 < 2)
                {
                    [225; 3]
                } else if (62..83).contains(&y)
                    && (splitter + 40..splitter + 180).contains(&x)
                    && (x % 20 < 3 || y % 6 == 0)
                {
                    [196; 3]
                } else if x >= splitter {
                    [44; 3]
                } else {
                    [32, 30, 30]
                };
                pixels.extend_from_slice(&[color[0], color[1], color[2], 255]);
            }
        }
        (window, rect, pixels)
    }

    #[test]
    fn detects_the_bare_arrow_and_article_splitter_in_the_inspected_narrow_window() {
        let (window, rect, pixels) = wechat_narrow_article_header();
        let dpi = 144;
        let anchor = detect_narrow_header_anchor(&pixels, rect, window.bounds, dpi).unwrap();
        assert_eq!(
            anchor,
            NarrowHeaderAnchor {
                chat_left_px: 84,
                title_left_px: 148,
            }
        );
        let splitter =
            detect_right_pane_splitter_x(&pixels, rect, window.bounds, dpi, anchor.title_left_px);
        assert_eq!(splitter, Some(dip_to_px_i32(431, dpi)));
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, window.bounds, dpi),
            None
        );
    }

    #[test]
    fn sidebar_direction_guard_only_rejects_late_dark_brightening_steps() {
        let dpi = 144;
        let window = window(1204, 1400);
        let rect = HeaderCropConfig::default()
            .compute_header_scan_rect(window, dpi)
            .unwrap();
        let late = dip_to_px_i32(431, dpi);
        let early = dip_to_px_i32(380, dpi);
        for (splitter, left, right, line, expected) in [
            (late, 30, 44, None, None),
            (early, 30, 44, None, Some(early)),
            (late, 59, 30, None, Some(late)),
            (late, 30, 34, None, Some(late)),
            (late, 30, 44, Some(20), Some(late)),
            (late, 222, 250, None, Some(late)),
        ] {
            let row: Vec<_> = (0..rect.width().unwrap())
                .flat_map(|x| {
                    let gray = if x < splitter {
                        left
                    } else if x == splitter {
                        line.unwrap_or(right)
                    } else {
                        right
                    };
                    [gray, gray, gray, 255]
                })
                .collect();
            let pixels = row.repeat(rect.height().unwrap() as usize);
            assert_eq!(
                detect_sidebar_splitter_x(&pixels, rect, window.bounds, dpi),
                expected,
                "splitter={splitter}, left={left}, right={right}, line={line:?}"
            );
        }
    }

    pub(crate) fn wechat_header_pixels(
        rect: Rect,
        wide: bool,
        light: bool,
        pane: Option<i32>,
    ) -> Vec<u8> {
        let (outer, sidebar, chat, rail, button, ink, third) = if light {
            (
                [232; 3], [222; 3], [250; 3], [214; 3], [232; 3], [72; 3], [233; 3],
            )
        } else {
            (
                [41, 40, 40],
                [61, 59, 59],
                [31, 30, 30],
                [52; 3],
                [42, 41, 41],
                [170, 169, 169],
                [50; 3],
            )
        };
        let title_start = if wide { 486 } else { 136 };
        let button_shape = |x, y| {
            (81..117).contains(&x) && (43..76).contains(&y)
                || (78..120).contains(&x) && (46..73).contains(&y)
        };
        let (width, height) = (rect.width().unwrap(), rect.height().unwrap());
        let mut result = Vec::with_capacity(bgra_len(width, height).unwrap());
        for y in 0..height {
            for x in 0..width {
                let color = if y < 30 {
                    outer
                } else if x < 66 {
                    rail
                } else if wide && x < 465 {
                    if (47..74).contains(&y) && ((277..423).contains(&x) || (430..465).contains(&x))
                    {
                        let plus = (446..449).contains(&x) && (53..68).contains(&y)
                            || (440..455).contains(&x) && (59..62).contains(&y);
                        if plus { ink } else { button }
                    } else {
                        sidebar
                    }
                } else if !wide && button_shape(x, y) {
                    let stroke_x = 91 + (y - 59).abs() / 2;
                    if (50..=68).contains(&y) && (stroke_x..stroke_x + 2).contains(&x) {
                        ink
                    } else {
                        button
                    }
                } else if (50..71).contains(&y)
                    && (title_start..title_start + 117).contains(&x)
                    && ((x - title_start) % 24 < 2 || y % 7 < 2)
                {
                    ink
                } else if pane.is_some_and(|edge| x >= edge) {
                    third
                } else {
                    chat
                };
                result.extend_from_slice(&[color[0], color[1], color[2], 255]);
            }
        }
        result
    }

    #[test]
    fn finds_the_inner_title_band_and_wide_step_below_the_outer_bar() {
        let window = window(635, 850);
        let rect = Rect {
            bottom: window.bounds.top + 97,
            ..window.bounds
        };
        for light in [false, true] {
            let pixels = wechat_header_pixels(rect, true, light, None);
            assert_eq!(detect_header_content_top_y(&pixels, 635, 97, 144), 30);
            assert_eq!(
                detect_sidebar_splitter_x(&pixels, rect, window.bounds, 144),
                Some(465)
            );
        }
        assert_eq!(
            detect_header_content_top_y(&[40; 32 * 96 * 4], 32, 96, 144),
            0
        );
        assert_eq!(detect_header_content_top_y(&[], 635, 97, 144), 0);
    }

    #[test]
    fn wide_step_accepts_an_eighty_percent_clean_right_probe() {
        let window = window(635, 850);
        let rect = Rect {
            bottom: window.bounds.top + 97,
            ..window.bounds
        };
        let mut pixels = wechat_header_pixels(rect, true, false, None);
        for row in pixels.chunks_exact_mut(635 * 4).skip(40).take(11) {
            row[468 * 4..469 * 4].copy_from_slice(&[170, 169, 169, 255]);
        }
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, window.bounds, 144),
            Some(465)
        );
    }

    #[test]
    fn anchors_narrow_title_after_the_button_even_when_the_scan_origin_is_clipped() {
        let window = window(355, 850);
        let full = Rect {
            bottom: window.bounds.top + 100,
            ..window.bounds
        };
        let clipped = Rect {
            left: full.left + 19,
            ..full
        };
        for light in [false, true] {
            let pixels = wechat_header_pixels(full, false, light, None);
            let pixels = crop_bgra_rect(&pixels, full, clipped).unwrap();
            assert_eq!(
                detect_sidebar_splitter_x(&pixels, clipped, window.bounds, 144),
                None
            );
            assert_eq!(
                detect_narrow_header_anchor(&pixels, clipped, window.bounds, 144),
                Some(NarrowHeaderAnchor {
                    chat_left_px: 66,
                    title_left_px: 126
                })
            );
            let mut missing_button = pixels;
            let stride = clipped.width().unwrap() as usize * 4;
            for row in missing_button.chunks_exact_mut(stride).skip(30) {
                let bg = row[(125 - 19) * 4..(126 - 19) * 4].to_vec();
                for pixel in row[(78 - 19) * 4..(120 - 19) * 4].chunks_exact_mut(4) {
                    pixel.copy_from_slice(&bg);
                }
            }
            assert_eq!(
                detect_narrow_header_anchor(&missing_button, clipped, window.bounds, 144),
                None
            );
        }
    }

    #[test]
    fn wide_light_and_dark_search_boxes_are_not_narrow_anchors() {
        let dpi = 144;
        let window = window(1204, 1400);
        let rect = HeaderCropConfig::default()
            .compute_header_scan_rect(window, dpi)
            .unwrap();
        for (light, search_width) in [(false, 300), (true, 300), (false, 56), (true, 56)] {
            let mut pixels = wechat_header_pixels(rect, true, light, None);
            let (button, ink) = if light { (232, 72) } else { (46, 169) };
            let stride = rect.width().unwrap() as usize * 4;
            for (y, row) in pixels
                .chunks_exact_mut(stride)
                .enumerate()
                .skip(44)
                .take(32)
            {
                for (x, pixel) in row
                    .chunks_exact_mut(4)
                    .enumerate()
                    .skip(90)
                    .take(search_width)
                {
                    let lens = (102..115).contains(&x)
                        && (50..63).contains(&y)
                        && ((x as i32 - 108).pow(2) + (y as i32 - 56).pow(2) >= 19);
                    let handle = (111..120).contains(&x)
                        && (60..66).contains(&y)
                        && (x as i32 - y as i32 - 52).abs() <= 1;
                    let label = (123..143).contains(&x)
                        && (52..69).contains(&y)
                        && (y % 6 == 0 || x % 9 < 2);
                    let gray = if lens || handle || label { ink } else { button };
                    pixel.copy_from_slice(&[gray, gray, gray, 255]);
                }
            }
            assert_eq!(
                detect_narrow_header_anchor(&pixels, rect, window.bounds, dpi),
                None,
                "light={light}, search_width={search_width}"
            );
        }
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
        assert_eq!(hash_bgra(&pixels), hash_bgra(pixels.as_ref()));
        assert_ne!(hash_bgra(&pixels), hash_bgra(&changed));
    }
}
