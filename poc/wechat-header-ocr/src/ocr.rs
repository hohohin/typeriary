use std::{ffi::c_void, ptr, slice};

use serde::Serialize;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult};
use windows::Storage::Streams::DataWriter;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, NOMIRRORBITMAP,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::{Error, HSTRING};

use crate::Result;
use crate::crop::{
    HeaderCropConfig, InputCropConfig, LeftAnchor, MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP,
    MIN_HEADER_INPUT_GAP_DIP, MIN_HEADER_WIDTH_DIP, ManualCropOverride, Rect, WindowRect, bgra_len,
    crop_bgra_rect, detect_header_content_top_y, detect_input_card_rect,
    detect_narrow_header_anchor, detect_right_pane_splitter_x, detect_sidebar_splitter_x,
    dip_to_px_i32, fallback_left_offset_px, input_text_rect_from_card, median_bgr,
    px_to_dip_rounded,
};
use crate::input_watcher::DraftFrame;
use crate::window::Window;

struct WinRtApartment;

impl Drop for WinRtApartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

pub struct Ocr {
    engine: OcrEngine,
    max_dimension: u32,
    _apartment: WinRtApartment,
}

impl Ocr {
    pub fn new() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        let apartment = WinRtApartment;
        let engine = Language::CreateLanguage(&HSTRING::from("zh-Hans-CN"))
            .and_then(|language| OcrEngine::TryCreateFromLanguage(&language))
            .or_else(|_| OcrEngine::TryCreateFromUserProfileLanguages())
            .map_err(|error| format!("Could not initialize Windows OCR with zh-Hans-CN or a user-profile OCR language: {error}"))?;
        Ok(Self {
            engine,
            max_dimension: OcrEngine::MaxImageDimension()?,
            _apartment: apartment,
        })
    }

    pub fn capture(&self, window: &Window, config: HeaderCropConfig) -> Result<Option<Band>> {
        let Some((position, dpi)) = window.geometry() else {
            return Ok(None);
        };
        let Some(header) = self.capture_header(config, (position, dpi))? else {
            return Ok(None);
        };
        // A window can move, resize, change DPI or disappear while the GDI call is in flight.
        Ok((window.geometry() == Some((position, dpi))).then_some(header.0))
    }

    pub fn capture_wechat(
        &self,
        window: &Window,
        header_config: HeaderCropConfig,
        input_config: InputCropConfig,
        mode: WeChatCaptureMode,
        manual_override: Option<ManualCropOverride>,
    ) -> Result<Option<WeChatFrame>> {
        let window_geometry = || match mode {
            WeChatCaptureMode::Watch => window.foreground_geometry(),
            WeChatCaptureMode::Inspect => window.geometry(),
        };
        let Some(geometry @ (position, dpi)) = window_geometry() else {
            return Ok(None);
        };
        let capture = |rect| {
            if window_geometry() != Some(geometry) {
                return Ok(None);
            }
            self.capture_band(rect)
        };
        let (header, header_geometry, manual_input) = if let Some(cfg) = manual_override {
            let Some((header_rect, input_rect)) = cfg.compute_rects(position, dpi) else {
                return Ok(None);
            };
            let Some(header) = capture(header_rect)? else {
                return Ok(None);
            };
            let header_geometry = HeaderGeometry::fixed(header_rect);
            (header, header_geometry, Some(input_rect))
        } else {
            if window_geometry() != Some(geometry) {
                return Ok(None);
            }
            let Some((header, header_geometry)) = self.capture_header(header_config, geometry)?
            else {
                return Ok(None);
            };
            (header, header_geometry, None)
        };
        if window_geometry() != Some(geometry) {
            return Ok(None);
        }
        let input_scan = read_input_scan(&header_geometry, geometry)?;
        let (input_rect, detected_input_card) = if let Some(rect) = manual_input {
            (rect, None)
        } else {
            let Some(input) =
                header_geometry.input_rect(input_config, geometry, input_scan.as_ref())
            else {
                return Ok(None);
            };
            input
        };
        let input = match input_scan.and_then(|scan| scan.crop(input_rect)) {
            Some(band) => {
                self.validate_crop_dimensions(band.rect)?;
                band
            }
            None => {
                let Some(band) = capture(input_rect)? else {
                    return Ok(None);
                };
                band
            }
        };
        if matches!(mode, WeChatCaptureMode::Watch) {
            // A conversation can change between GDI reads. Verify the header before committing.
            let Some(confirmation) = capture(header.rect)? else {
                return Ok(None);
            };
            if confirmation.rect != header.rect || confirmation.pixels != header.pixels {
                return Ok(None);
            }
        }
        if window_geometry() != Some(geometry) {
            return Ok(None);
        }

        let input_rect = input.rect;
        Ok(Some(WeChatFrame {
            geometry,
            header,
            header_layout_mode: header_geometry.layout_mode,
            detected_input_card,
            detected_splitter_dip: header_geometry
                .splitter_x
                .map(|x| px_to_dip_rounded(x, dpi)),
            detected_right_splitter_dip: header_geometry
                .right_splitter_x
                .map(|x| px_to_dip_rounded(x, dpi)),
            effective_left_dip: px_to_dip_rounded(
                header_geometry.crop_rect.left - position.bounds.left,
                dpi,
            ),
            effective_right_dip: px_to_dip_rounded(input_rect.right - position.bounds.left, dpi),
            input_rect,
            input: DraftFrame {
                pixels: input.pixels,
                width: input_rect.width().ok_or("Invalid input width")?,
                height: input_rect.height().ok_or("Invalid input height")?,
            },
        }))
    }

    fn capture_header(
        &self,
        config: HeaderCropConfig,
        geometry: (WindowRect, u32),
    ) -> Result<Option<(Band, HeaderGeometry)>> {
        let (position, dpi) = geometry;
        if let LeftAnchor::AutoSplitter { fallback_dip } = config.left {
            let Some(scan) = read_auto_scan(config, geometry)? else {
                return Ok(None);
            };
            let Some(header) = crop_auto_header(scan, config, geometry, fallback_dip) else {
                return Ok(None);
            };
            self.validate_crop_dimensions(header.0.rect)?;
            return Ok(Some(header));
        }

        let Some(crop_rect) = config.compute_header_rect(position, dpi) else {
            return Ok(None);
        };
        Ok(self
            .capture_band(crop_rect)?
            .map(|band| (band, HeaderGeometry::fixed(crop_rect))))
    }

    fn capture_band(&self, rect: Rect) -> Result<Option<Band>> {
        let Some(clipped) = clip_rect_to_bounds(rect, virtual_screen_rect()) else {
            return Ok(None);
        };
        self.validate_crop_dimensions(clipped)?;
        Ok(Some(read_screen_band(clipped)?))
    }

    fn validate_crop_dimensions(&self, rect: Rect) -> Result<()> {
        let width = rect.width().ok_or("Invalid crop width")?;
        let height = rect.height().ok_or("Invalid crop height")?;
        if width as u32 > self.max_dimension || height as u32 > self.max_dimension {
            return Err("Crop exceeds the Windows OCR image dimension limit".into());
        }
        Ok(())
    }

    pub fn recognize(&self, pixels: &[u8], width: i32, height: i32) -> Result<String> {
        Ok(self
            .recognize_bitmap(pixels, width, height)?
            .Text()?
            .to_string_lossy())
    }

    pub fn recognize_header(&self, header: &Band) -> Result<String> {
        let width = header.rect.width().ok_or("Invalid OCR width")?;
        let height = header.rect.height().ok_or("Invalid OCR height")?;
        self.recognize(&header.pixels, width, height)
    }

    pub fn recognize_input(&self, draft: DraftFrame) -> Result<Option<String>> {
        let result = self.recognize_bitmap(&draft.pixels, draft.width, draft.height)?;
        drop(draft);
        let mut text = String::new();
        for line in result.Lines()? {
            if let Some(line) = normalize_input_line(&line.Text()?.to_string_lossy()) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&line);
            }
        }
        Ok((!text.is_empty()).then_some(text))
    }

    fn recognize_bitmap(&self, pixels: &[u8], width: i32, height: i32) -> Result<OcrResult> {
        if bgra_len(width, height) != Some(pixels.len()) {
            return Err("Invalid BGRA buffer for OCR".into());
        }
        if width as u32 > self.max_dimension || height as u32 > self.max_dimension {
            return Err("Bitmap exceeds the Windows OCR image dimension limit".into());
        }
        let inverted = invert_dark_bgra(pixels);
        let pixels = inverted.as_deref().unwrap_or(pixels);
        let max_side = width.max(height) as u32;
        let upscale_pad = (self.max_dimension / 2).saturating_sub(max_side) / 2;
        let native_pad = (self.max_dimension - max_side) / 2;
        let pad_px = if upscale_pad > 0 {
            upscale_pad
        } else {
            native_pad
        }
        .min(12) as i32;
        let (padded, width, height) = pad_bgra_border(pixels, width, height, pad_px);
        let pixels = padded.as_slice();
        let upscaled;
        let (pixels, width, height) =
            if width as u32 <= self.max_dimension / 2 && height as u32 <= self.max_dimension / 2 {
                upscaled = upscale_bgra_2x(pixels, width, height);
                (upscaled.0.as_slice(), upscaled.1, upscaled.2)
            } else {
                (pixels, width, height)
            };
        let writer = DataWriter::new()?;
        writer.WriteBytes(pixels)?;
        let buffer = writer.DetachBuffer()?;
        let bitmap =
            SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, width, height)?;
        Ok(self.engine.RecognizeAsync(&bitmap)?.get()?)
    }
}

pub struct Band {
    pub rect: Rect,
    pub pixels: Vec<u8>,
}

impl Band {
    fn crop(self, rect: Rect) -> Option<Self> {
        let pixels = crop_bgra_rect(&self.pixels, self.rect, rect)?;
        Some(Self { rect, pixels })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderLayoutMode {
    Wide,
    Narrow,
    Fallback,
    Manual,
}

struct HeaderGeometry {
    crop_rect: Rect,
    layout_mode: HeaderLayoutMode,
    chat_left_px: i32,
    splitter_x: Option<i32>,
    right_splitter_x: Option<i32>,
}

impl HeaderGeometry {
    fn fixed(crop_rect: Rect) -> Self {
        Self {
            crop_rect,
            layout_mode: HeaderLayoutMode::Manual,
            chat_left_px: 0,
            splitter_x: None,
            right_splitter_x: None,
        }
    }

    fn input_rect(
        &self,
        input_config: InputCropConfig,
        (position, dpi): (WindowRect, u32),
        scan: Option<&Band>,
    ) -> Option<(Rect, Option<Rect>)> {
        if self.layout_mode == HeaderLayoutMode::Manual {
            return Some((
                input_config.compute_input_rect(position, dpi, self.crop_rect)?,
                None,
            ));
        }
        if let Some(card) =
            scan.and_then(|scan| detect_input_card_rect(&scan.pixels, scan.rect, dpi))
        {
            let text = input_text_rect_from_card(card, position, dpi, self.crop_rect)?;
            return Some((text, Some(card)));
        }
        let left = if self.layout_mode == HeaderLayoutMode::Wide {
            self.chat_left_px.checked_add(dip_to_px_i32(8, dpi))?
        } else {
            self.chat_left_px
        };
        Some((
            input_config.compute_input_rect_with_bounds(
                position,
                dpi,
                self.crop_rect,
                left,
                right_crop_limit(self.right_splitter_x, dpi),
            )?,
            None,
        ))
    }

    fn input_scan_rect(&self, (position, dpi): (WindowRect, u32)) -> Option<Rect> {
        if self.layout_mode == HeaderLayoutMode::Manual {
            return None;
        }
        let bounds = position.bounds;
        let px = |dip| dip_to_px_i32(dip, dpi);
        let width = bounds.width()?;
        let rect = Rect {
            left: bounds.left.checked_add(self.chat_left_px)?,
            top: bounds
                .bottom
                .saturating_sub(px(MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP))
                .max(
                    self.crop_rect
                        .bottom
                        .saturating_add(px(MIN_HEADER_INPUT_GAP_DIP)),
                ),
            right: bounds.left
                + right_crop_limit(self.right_splitter_x, dpi)
                    .unwrap_or(width)
                    .min(width),
            bottom: bounds.bottom.saturating_sub(px(8)),
        };
        rect.intersect(bounds)
    }
}

pub enum WeChatCaptureMode {
    Watch,
    Inspect,
}

pub struct WeChatFrame {
    pub geometry: (WindowRect, u32),
    pub header: Band,
    pub header_layout_mode: HeaderLayoutMode,
    pub detected_input_card: Option<Rect>,
    pub detected_splitter_dip: Option<u32>,
    pub detected_right_splitter_dip: Option<u32>,
    pub effective_left_dip: u32,
    /// Actual input crop right edge, measured from the window's left edge.
    pub effective_right_dip: u32,
    pub input_rect: Rect,
    pub input: DraftFrame,
}

fn right_crop_limit(splitter: Option<i32>, dpi: u32) -> Option<i32> {
    splitter.map(|x| x.saturating_sub(dip_to_px_i32(12, dpi)))
}

fn auto_header_geometry(
    scan: &Band,
    config: HeaderCropConfig,
    (position, dpi): (WindowRect, u32),
    fallback_dip: u32,
) -> Option<HeaderGeometry> {
    let bounds = position.bounds;
    let width = bounds.width()?;
    let px = |dip| dip_to_px_i32(dip, dpi);
    let content_top =
        detect_header_content_top_y(&scan.pixels, scan.rect.width()?, scan.rect.height()?, dpi);
    let (layout_mode, chat_left_px, title_left_px, splitter_x) =
        if let Some(anchor) = detect_narrow_header_anchor(&scan.pixels, scan.rect, bounds, dpi) {
            (
                HeaderLayoutMode::Narrow,
                anchor.chat_left_px,
                anchor.title_left_px,
                None,
            )
        } else if let Some(x) = detect_sidebar_splitter_x(&scan.pixels, scan.rect, bounds, dpi) {
            (HeaderLayoutMode::Wide, x, x.checked_add(px(10))?, Some(x))
        } else {
            let left = fallback_left_offset_px(width, dpi, fallback_dip);
            (HeaderLayoutMode::Fallback, left, left, None)
        };
    let right_splitter_x =
        detect_right_pane_splitter_x(&scan.pixels, scan.rect, bounds, dpi, title_left_px);
    let mut right = (width - px(config.right_inset_dip.unwrap_or(0)))
        .min(right_crop_limit(right_splitter_x, dpi).unwrap_or(width));
    if config.max_width_dip > 0 {
        right = right.min(title_left_px.saturating_add(px(config.max_width_dip)));
    }
    let mut crop_rect = Rect {
        left: bounds.left.checked_add(title_left_px)?,
        right: bounds.left.checked_add(right)?,
        ..scan.rect
    }
    .intersect(scan.rect)?;
    if crop_rect.width()? < px(MIN_HEADER_WIDTH_DIP) {
        return None;
    }
    if content_top > 0 {
        let top = crop_rect
            .top
            .saturating_add(content_top)
            .saturating_add(px(2));
        if crop_rect.bottom - top >= px(24) {
            crop_rect.top = top;
        }
    }
    Some(HeaderGeometry {
        crop_rect,
        layout_mode,
        chat_left_px,
        splitter_x,
        right_splitter_x,
    })
}

fn crop_auto_header(
    scan: Band,
    config: HeaderCropConfig,
    geometry: (WindowRect, u32),
    fallback_dip: u32,
) -> Option<(Band, HeaderGeometry)> {
    let header = auto_header_geometry(&scan, config, geometry, fallback_dip)?;
    Some((scan.crop(header.crop_rect)?, header))
}

fn read_auto_scan(
    config: HeaderCropConfig,
    (position, dpi): (WindowRect, u32),
) -> Result<Option<Band>> {
    config
        .compute_header_scan_rect(position, dpi)
        .and_then(|rect| rect.intersect(virtual_screen_rect()))
        .map(read_screen_band)
        .transpose()
}

fn read_input_scan(header: &HeaderGeometry, geometry: (WindowRect, u32)) -> Result<Option<Band>> {
    header
        .input_scan_rect(geometry)
        .and_then(|rect| rect.intersect(virtual_screen_rect()))
        .map(read_screen_band)
        .transpose()
}

pub fn preview_wechat_rects(
    window: &Window,
    header_config: HeaderCropConfig,
    input_config: InputCropConfig,
    manual_override: Option<ManualCropOverride>,
) -> Result<Option<(WindowRect, u32, Rect, Rect)>> {
    let Some(geometry @ (position, dpi)) = window.foreground_geometry() else {
        return Ok(None);
    };
    let rects = if let Some(cfg) = manual_override {
        cfg.compute_rects(position, dpi)
    } else {
        let header = if let LeftAnchor::AutoSplitter { fallback_dip } = header_config.left {
            read_auto_scan(header_config, geometry)?
                .and_then(|scan| auto_header_geometry(&scan, header_config, geometry, fallback_dip))
        } else {
            header_config
                .compute_header_rect(position, dpi)
                .map(HeaderGeometry::fixed)
        };
        if let Some(header) = header {
            if window.foreground_geometry() != Some(geometry) {
                return Ok(None);
            }
            let scan = read_input_scan(&header, geometry)?;
            header
                .input_rect(input_config, geometry, scan.as_ref())
                .map(|(input, _)| (header.crop_rect, input))
        } else {
            None
        }
    };
    let desktop = virtual_screen_rect();
    Ok(rects.and_then(|(header, input)| {
        let clipped = (
            position,
            dpi,
            header.intersect(desktop)?,
            input.intersect(desktop)?,
        );
        (window.foreground_geometry() == Some(geometry)).then_some(clipped)
    }))
}

fn read_screen_band(rect: Rect) -> Result<Band> {
    let width = rect.width().ok_or("Invalid crop width")?;
    let height = rect.height().ok_or("Invalid crop height")?;
    let screen = ScreenDc::new()?;
    let pixels = copy_band(screen.dc, (rect.left, rect.top), width, height)?;
    Ok(Band { rect, pixels })
}

pub(crate) fn virtual_screen_rect() -> Rect {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        Rect {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn clip_rect_to_bounds(rect: Rect, bounds: Rect) -> Option<Rect> {
    rect.intersect(bounds)
}

pub fn mean_luma(pixels: &[u8]) -> u8 {
    if pixels.is_empty() || !pixels.len().is_multiple_of(4) {
        return 0;
    }
    let rgb_sum: u64 = pixels
        .chunks_exact(4)
        .map(|pixel| u64::from(pixel[0]) + u64::from(pixel[1]) + u64::from(pixel[2]))
        .sum();
    (rgb_sum / (3 * (pixels.len() / 4) as u64)) as u8
}

pub fn pad_bgra_border(pixels: &[u8], width: i32, height: i32, pad_px: i32) -> (Vec<u8>, i32, i32) {
    let dimensions = || {
        let added = pad_px.checked_mul(2)?;
        let padded_width = width.checked_add(added)?;
        let padded_height = height.checked_add(added)?;
        Some((
            padded_width,
            padded_height,
            bgra_len(padded_width, padded_height)?,
        ))
    };
    if pad_px <= 0 || bgra_len(width, height) != Some(pixels.len()) {
        return (pixels.to_vec(), width, height);
    }
    let Some((padded_width, padded_height, len)) = dimensions() else {
        return (pixels.to_vec(), width, height);
    };
    let row_bytes = width as usize * 4;
    let last_row = pixels.len() - row_bytes;
    let top = pixels[..row_bytes].chunks_exact(4);
    let rest = &pixels[row_bytes..];
    let (middle, bottom) = rest.split_at(last_row.saturating_sub(row_bytes));
    let sides = middle.chunks_exact(row_bytes).flat_map(|row| {
        let first = &row[..4];
        let last = (width > 1).then(|| &row[row_bytes - 4..]);
        std::iter::once(first).chain(last)
    });
    let edges = top.chain(bottom.chunks_exact(4)).chain(sides);
    let [b, g, r] = median_bgr(edges.filter(|pixel| pixel[3] == 255)).unwrap_or([255; 3]);
    let mut padded = Vec::with_capacity(len);
    for _ in 0..len / 4 {
        padded.extend_from_slice(&[b, g, r, 255]);
    }
    let padded_stride = padded_width as usize * 4;
    let pad = pad_px as usize;
    for (y, row) in pixels.chunks_exact(row_bytes).enumerate() {
        let start = (y + pad) * padded_stride + pad * 4;
        padded[start..start + row_bytes].copy_from_slice(row);
    }
    (padded, padded_width, padded_height)
}

pub fn invert_dark_bgra(pixels: &[u8]) -> Option<Vec<u8>> {
    if pixels.is_empty() || !pixels.len().is_multiple_of(4) || mean_luma(pixels) >= 128 {
        return None;
    }
    let mut inverted = pixels.to_vec();
    let mut histogram = [0usize; 256];
    for pixel in inverted.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[255 - pixel[0], 255 - pixel[1], 255 - pixel[2], 255]);
        let luma = (u16::from(pixel[0]) + u16::from(pixel[1]) + u16::from(pixel[2])) / 3;
        histogram[usize::from(luma)] += 1;
    }
    let count = pixels.len() / 4;
    let percentile = |rank| {
        let mut seen = 0;
        histogram
            .iter()
            .position(|n| {
                seen += n;
                seen >= rank
            })
            .unwrap_or(255) as u8
    };
    let hi = percentile(count - count / 10).clamp(160, 255);
    let lo = percentile(count.div_ceil(500)).min(hi.saturating_sub(32));
    let range = hi - lo;
    if range >= 32 && (lo > 8 || hi < 248) {
        for pixel in inverted.chunks_exact_mut(4) {
            for channel in &mut pixel[..3] {
                *channel =
                    (u32::from(channel.saturating_sub(lo)) * 255 / u32::from(range)).min(255) as u8;
            }
        }
    }
    Some(inverted)
}

pub fn upscale_bgra_2x(pixels: &[u8], width: i32, height: i32) -> (Vec<u8>, i32, i32) {
    let Some((out_width, out_height)) = width.checked_mul(2).zip(height.checked_mul(2)) else {
        return (Vec::new(), 0, 0);
    };
    let Some(out_len) = bgra_len(out_width, out_height) else {
        return (Vec::new(), 0, 0);
    };
    if bgra_len(width, height) != Some(pixels.len()) {
        return (Vec::new(), 0, 0);
    }

    let stride = width as usize * 4;
    let out_stride = out_width as usize * 4;
    let mut output = vec![0; out_len];
    // Place the source pixels on even coordinates and interpolate halfway between them.
    for (y, rows) in output.chunks_exact_mut(2 * out_stride).enumerate() {
        let (upper, lower) = rows.split_at_mut(out_stride);
        let top = y * stride;
        let bottom = (y + 1).min(height as usize - 1) * stride;
        for x in (0..stride).step_by(4) {
            let right = (x + 4).min(stride - 4);
            for channel in 0..4 {
                let nw = u16::from(pixels[top + x + channel]);
                let ne = u16::from(pixels[top + right + channel]);
                let sw = u16::from(pixels[bottom + x + channel]);
                let se = u16::from(pixels[bottom + right + channel]);
                let offset = 2 * x + channel;
                upper[offset] = nw as u8;
                upper[offset + 4] = (nw + ne).div_ceil(2) as u8;
                lower[offset] = (nw + sw).div_ceil(2) as u8;
                lower[offset + 4] = ((nw + ne + sw + se + 2) / 4) as u8;
            }
        }
    }
    (output, out_width, out_height)
}

struct ScreenDc {
    dc: HDC,
}

impl ScreenDc {
    fn new() -> Result<Self> {
        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            return Err(Error::from_win32().into());
        }
        Ok(Self { dc })
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe { ReleaseDC(None, self.dc) };
    }
}

pub(crate) struct BandDib {
    pub(crate) dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

impl BandDib {
    pub(crate) fn new(source: Option<HDC>, width: i32, height: i32) -> Result<Self> {
        let len = bgra_len(width, height).ok_or("Invalid crop buffer length")?;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut dib = Self {
            dc: unsafe { CreateCompatibleDC(source) },
            bitmap: HBITMAP::default(),
            previous: HGDIOBJ::default(),
            bits: ptr::null_mut(),
            len,
        };
        if dib.dc.is_invalid() {
            return Err(Error::from_win32().into());
        }
        let mut bits: *mut c_void = ptr::null_mut();
        dib.bitmap =
            unsafe { CreateDIBSection(Some(dib.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)? };
        if bits.is_null() {
            return Err("CreateDIBSection returned no pixel storage".into());
        }
        dib.bits = bits.cast();
        let previous = unsafe { SelectObject(dib.dc, dib.bitmap.into()) };
        if previous.is_invalid() {
            return Err(Error::from_win32().into());
        }
        dib.previous = previous;
        Ok(dib)
    }

    fn clear(&mut self) {
        unsafe { self.bits.write_bytes(0, self.len) };
    }

    pub(crate) fn pixels_mut(&mut self) -> &mut [u8] {
        // Callers flush any pending GDI drawing before accessing the bitmap storage.
        unsafe { slice::from_raw_parts_mut(self.bits, self.len) }
    }

    fn copy_pixels(&self) -> Vec<u8> {
        // The caller has flushed GDI before inspecting the selected bitmap.
        let mut pixels = unsafe { slice::from_raw_parts(self.bits, self.len) }.to_vec();
        // BI_RGB's fourth channel is reserved. Make it opaque and stable for OCR and hashing.
        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        pixels
    }
}

impl Drop for BandDib {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
        }
    }
}

fn copy_band(source: HDC, (x, y): (i32, i32), width: i32, height: i32) -> Result<Vec<u8>> {
    // The source and the in-memory destination are limited to the same clipped band.
    let mut dib = BandDib::new(Some(source), width, height)?;
    dib.clear();
    unsafe {
        BitBlt(
            dib.dc,
            0,
            0,
            width,
            height,
            Some(source),
            x,
            y,
            SRCCOPY | NOMIRRORBITMAP,
        )?;
        GdiFlush().ok()?;
    }
    Ok(dib.copy_pixels())
}

fn is_han(ch: char) -> bool {
    matches!(ch,
        '\u{3007}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ebef}' | '\u{2ebf0}'..='\u{2ee5f}'
        | '\u{2f800}'..='\u{2fa1f}' | '\u{30000}'..='\u{323af}'
    )
}

pub fn normalize_peer_name(input: &str) -> Option<String> {
    let mut name = String::new();
    let mut previous = None;
    let mut space_pending = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            space_pending = previous.is_some();
        } else if !ch.is_control() && !matches!(ch, '\u{200b}' | '\u{feff}') {
            if space_pending && !(previous.is_some_and(is_han) && is_han(ch)) {
                name.push(' ');
            }
            name.push(ch);
            previous = Some(ch);
            space_pending = false;
        }
    }
    (!name.is_empty()).then_some(name)
}

fn normalize_input_line(input: &str) -> Option<String> {
    let visible: String = input
        .chars()
        .filter(|&ch| {
            !matches!(
                ch,
                '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            )
        })
        .collect();
    normalize_peer_name(&visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{BLACKNESS, PatBlt, WHITENESS};

    #[test]
    fn gdi_destination_clips_to_the_in_memory_header() {
        let (x, y, width, height) = (32, 8, 48, 16);
        let source = BandDib::new(None, 120, 240).unwrap();
        unsafe {
            // Draw a synthetic window with a white header and black surroundings.
            PatBlt(source.dc, 0, 0, 120, 240, BLACKNESS).ok().unwrap();
            PatBlt(source.dc, x, y, width, height, WHITENESS)
                .ok()
                .unwrap();
            GdiFlush().ok().unwrap();
            // RGB A5 is valid image content, regardless of the reserved byte.
            source
                .bits
                .add(((y * 120 + x) * 4) as usize)
                .write_bytes(0xa5, 4);
        }
        let pixels = copy_band(source.dc, (x, y), width, height).unwrap();
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        assert_eq!(&pixels[..4], &[0xa5, 0xa5, 0xa5, 255]);
        assert!(pixels[4..].iter().all(|&byte| byte == 255));
    }

    #[test]
    fn clips_a_maximized_header_to_the_desktop() {
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let header = Rect {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 56,
        };
        let clipped = clip_rect_to_bounds(header, desktop).unwrap();
        assert_eq!(
            clipped,
            Rect {
                bottom: 56,
                ..desktop
            }
        );
        assert_eq!((clipped.width(), clipped.height()), (Some(1920), Some(56)));
    }

    #[test]
    fn clips_against_a_negative_desktop_origin() {
        let desktop = Rect {
            left: -1920,
            top: -1080,
            right: 1920,
            bottom: 1080,
        };
        let band = Rect {
            left: -1600,
            top: -200,
            right: -1000,
            bottom: -120,
        };
        assert_eq!(clip_rect_to_bounds(band, desktop), Some(band));
        assert_eq!(
            clip_rect_to_bounds(
                Rect {
                    bottom: 1100,
                    top: 1040,
                    ..band
                },
                desktop
            ),
            Some(Rect {
                top: 1040,
                bottom: 1080,
                ..band
            })
        );
    }

    #[test]
    fn rejects_fully_offscreen_or_edge_touching_crops() {
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let offscreen = Rect {
            left: -700,
            top: 100,
            right: -100,
            bottom: 164,
        };
        assert_eq!(clip_rect_to_bounds(offscreen, desktop), None);
        assert_eq!(
            clip_rect_to_bounds(
                Rect {
                    right: 0,
                    ..offscreen
                },
                desktop
            ),
            None
        );
        assert_eq!(
            clip_rect_to_bounds(
                Rect {
                    top: 1080,
                    bottom: 1144,
                    ..desktop
                },
                desktop
            ),
            None
        );
    }

    #[test]
    fn mean_luma_averages_rgb_and_ignores_alpha() {
        assert_eq!(mean_luma(&[0, 0, 0, 255]), 0);
        assert_eq!(mean_luma(&[255, 255, 255, 0]), 255);
        assert_eq!(mean_luma(&[0, 30, 60, 255, 90, 120, 150, 0]), 75);
    }

    #[test]
    fn mean_luma_rejects_empty_and_incomplete_bgra() {
        assert_eq!(mean_luma(&[]), 0);
        assert_eq!(mean_luma(&[255; 3]), 0);
        assert_eq!(mean_luma(&[255; 5]), 0);
    }

    #[test]
    fn inverts_dark_bgra_and_makes_every_pixel_opaque() {
        assert_eq!(
            invert_dark_bgra(&[0, 0, 0, 0, 254, 253, 252, 32]),
            Some(vec![255, 255, 255, 255, 1, 2, 3, 255])
        );
    }

    #[test]
    fn stretches_dark_wechat_background_and_text_to_white_and_black() {
        for text_pixels in [1, 10] {
            let mut pixels = [46, 46, 46, 0].repeat(100 - text_pixels);
            let text_start = pixels.len();
            pixels.extend([204, 204, 204, 0].repeat(text_pixels));
            let inverted = invert_dark_bgra(&pixels).unwrap();
            assert!(
                inverted[..text_start]
                    .chunks_exact(4)
                    .all(|p| p[..3].iter().all(|&v| v >= 245) && p[3] == 255)
            );
            assert!(
                inverted[text_start..]
                    .chunks_exact(4)
                    .all(|p| p[..3].iter().all(|&v| v <= 20) && p[3] == 255)
            );
        }
    }

    #[test]
    fn preserves_antialiasing_for_sparse_dark_wechat_text() {
        let pixels = [
            [30, 30, 30, 255].repeat(96),
            [140, 140, 140, 255].repeat(2),
            [225, 225, 225, 255].repeat(2),
        ]
        .concat();
        let inverted = invert_dark_bgra(&pixels).unwrap();
        for (index, pixel) in inverted.chunks_exact(4).enumerate() {
            let expected = match index {
                0..96 => 245..=255,
                96..98 => 80..=180,
                _ => 0..=15,
            };
            assert!(pixel[..3].iter().all(|value| expected.contains(value)));
        }
    }

    #[test]
    fn leaves_light_and_invalid_bgra_unchanged() {
        for pixels in [&[128, 128, 128, 0][..], &[245; 8], &[], &[20; 3], &[20; 5]] {
            assert_eq!(invert_dark_bgra(pixels), None);
        }
    }

    #[test]
    fn pads_all_four_edges_with_the_opaque_per_channel_median() {
        let pixels = [
            [8, 30, 60, 255],
            [255, 255, 255, 0],
            [30, 60, 8, 255],
            [60, 8, 30, 255],
            [0, 0, 0, 255],
            [7, 25, 90, 255],
            [240, 240, 240, 0],
            [20, 40, 50, 255],
            [250, 250, 250, 0],
        ]
        .concat();
        let (padded, width, height) = pad_bgra_border(&pixels, 3, 3, 2);
        assert_eq!((width, height), (7, 7));
        for (index, pixel) in padded.chunks_exact(4).enumerate() {
            let (x, y) = (index % 7, index / 7);
            if (2..5).contains(&x) && (2..5).contains(&y) {
                let offset = ((y - 2) * 3 + x - 2) * 4;
                assert_eq!(pixel, &pixels[offset..offset + 4]);
            } else {
                assert_eq!(pixel, [20, 30, 50, 255]);
            }
        }
        assert_eq!(pad_bgra_border(&pixels, 3, 3, 0), (pixels.clone(), 3, 3));
        assert_eq!(
            pad_bgra_border(&pixels, 3, 3, i32::MAX),
            (pixels.clone(), 3, 3)
        );
        assert_eq!(pad_bgra_border(&pixels, 3, 2, 12), (pixels, 3, 2));
        assert_eq!(
            pad_bgra_border(&[9, 8, 7, 255], 1, 1, 1),
            ([9, 8, 7, 255].repeat(9), 3, 3)
        );
    }

    #[test]
    fn auto_header_passes_only_the_cropped_columns_from_a_clipped_scan() {
        let position = WindowRect {
            bounds: Rect {
                left: -18,
                top: -8,
                right: 1182,
                bottom: 892,
            },
            minimized: false,
        };
        let dpi = 144;
        let config = HeaderCropConfig::default();
        let scan_rect = Rect {
            left: 0,
            top: 0,
            ..config.compute_header_scan_rect(position, dpi).unwrap()
        };
        let height = scan_rect.height().unwrap();
        let width = scan_rect.width().unwrap();
        for (splitter, effective_left) in [(Some(465), 480), (None, 457)] {
            let mut pixels = Vec::with_capacity(bgra_len(width, height).unwrap());
            for x in scan_rect.left..scan_rect.right {
                let offset = x - position.bounds.left;
                let color = match splitter {
                    Some(splitter) if offset < splitter => 34,
                    Some(splitter) if offset == splitter => 16,
                    _ => 44,
                };
                pixels.extend_from_slice(&[color, color, color, 255]);
            }
            let scan = Band {
                rect: scan_rect,
                pixels: pixels.repeat(height as usize),
            };
            let (band, header) = crop_auto_header(scan, config, (position, dpi), 305).unwrap();
            assert_eq!(header.splitter_x, splitter);
            assert_eq!(
                header.layout_mode,
                if splitter.is_some() {
                    HeaderLayoutMode::Wide
                } else {
                    HeaderLayoutMode::Fallback
                }
            );
            assert_eq!(header.crop_rect.left, position.bounds.left + effective_left);
            assert_eq!(
                band.rect,
                Rect {
                    left: header.crop_rect.left,
                    right: header.crop_rect.right,
                    ..scan_rect
                }
            );
            let len = bgra_len(band.rect.width().unwrap(), height).unwrap();
            assert_eq!(band.pixels.len(), len);
            assert!(
                band.pixels
                    .chunks_exact(4)
                    .all(|pixel| pixel == [44, 44, 44, 255])
            );
        }
    }

    #[test]
    fn auto_right_splitter_excludes_right_pane_pixels_from_both_crops() {
        let position = WindowRect {
            bounds: Rect {
                left: 850,
                top: 104,
                right: 3155,
                bottom: 1503,
            },
            minimized: false,
        };
        let dpi = 144;
        let config = HeaderCropConfig::default();
        let scan_rect = config.compute_header_scan_rect(position, dpi).unwrap();
        let row: Vec<_> = (0..scan_rect.width().unwrap())
            .flat_map(|x| {
                let gray = match x {
                    465 => 42,
                    920 => 43,
                    921.. => 50,
                    _ => 46,
                };
                [gray, gray, gray, 255]
            })
            .collect();
        let scan = Band {
            rect: scan_rect,
            pixels: row.repeat(scan_rect.height().unwrap() as usize),
        };
        let (band, geometry) = crop_auto_header(scan, config, (position, dpi), 305).unwrap();
        assert_eq!(geometry.splitter_x, Some(465));
        assert_eq!(geometry.right_splitter_x, Some(920));
        assert_eq!(band.rect.right, position.bounds.left + 920 - 18);
        assert!(
            band.pixels
                .chunks_exact(4)
                .all(|pixel| pixel == [46, 46, 46, 255])
        );
        let (input, card) = geometry
            .input_rect(InputCropConfig::default(), (position, dpi), None)
            .unwrap();
        assert_eq!(card, None);
        assert_eq!(input.right, band.rect.right);
    }

    #[test]
    fn narrow_article_pane_keeps_the_header_and_input_in_the_left_chat() {
        use crate::crop::tests::{wechat_input_pixels, wechat_narrow_article_header};

        let (position, rect, pixels) = wechat_narrow_article_header();
        let dpi = 144;
        let bounds = position.bounds;
        let window = (position, dpi);
        let scan = Band { rect, pixels };
        let (header, geometry) =
            crop_auto_header(scan, HeaderCropConfig::default(), window, 305).unwrap();
        assert_eq!(geometry.layout_mode, HeaderLayoutMode::Narrow);
        assert_eq!(geometry.splitter_x, None);
        assert_eq!(
            geometry.right_splitter_x.map(|x| px_to_dip_rounded(x, dpi)),
            Some(431)
        );
        let splitter = bounds.left + dip_to_px_i32(431, dpi);
        let chat_right = splitter - 18;
        assert_eq!(
            header.rect,
            Rect {
                left: bounds.left + 148,
                top: bounds.top + 51,
                right: chat_right,
                bottom: bounds.top + 108,
            }
        );
        let mut title_pixels = header.pixels.chunks_exact(4);
        assert!(title_pixels.clone().any(|p| p == [225, 225, 225, 255]));
        assert!(title_pixels.all(|p| p == [32, 30, 30, 255] || p == [225, 225, 225, 255]));

        let chat_scan = Rect {
            left: bounds.left + 84,
            top: bounds.bottom - 339,
            right: chat_right,
            bottom: bounds.bottom - 12,
        };
        let article_scan = Rect {
            left: splitter,
            right: bounds.right,
            ..chat_scan
        };
        let (chat_pixels, card) = wechat_input_pixels(chat_scan, false);
        let (article_pixels, _) = wechat_input_pixels(article_scan, true);
        let gap = [32, 30, 30, 255].repeat((splitter - chat_right) as usize);
        let mut pixels = Vec::new();
        for (chat_row, article_row) in chat_pixels
            .chunks_exact(chat_scan.width().unwrap() as usize * 4)
            .zip(article_pixels.chunks_exact(article_scan.width().unwrap() as usize * 4))
        {
            pixels.extend_from_slice(chat_row);
            pixels.extend_from_slice(&gap);
            pixels.extend_from_slice(article_row);
        }
        let full_input = Band {
            rect: Rect {
                right: bounds.right,
                ..chat_scan
            },
            pixels,
        };
        let scan_rect = geometry.input_scan_rect(window).unwrap();
        assert_eq!(scan_rect, chat_scan);
        let input_scan = full_input.crop(scan_rect).unwrap();
        let (input_rect, detected_card) = geometry
            .input_rect(InputCropConfig::default(), window, Some(&input_scan))
            .unwrap();
        assert_eq!(detected_card, Some(card));
        assert_eq!(
            input_rect,
            Rect {
                left: card.left + 12,
                top: card.top + 9,
                right: card.right - 12,
                bottom: card.bottom - 63,
            }
        );
        let input = input_scan.crop(input_rect).unwrap();
        let mut pixels = input.pixels.chunks_exact(4);
        assert!(pixels.clone().any(|p| p == [221, 221, 221, 255]));
        assert!(pixels.all(|p| p == [31, 30, 30, 255] || p == [221, 221, 221, 255]));
    }

    #[test]
    fn narrow_arrow_takes_priority_over_an_article_pane_divider_line() {
        let (position, rect, mut pixels) = crate::crop::tests::wechat_narrow_article_header();
        let dpi = 144;
        let splitter = dip_to_px_i32(431, dpi);
        let divider_byte = splitter as usize * 4;
        for row in pixels.chunks_exact_mut(rect.width().unwrap() as usize * 4) {
            row[divider_byte..divider_byte + 3].fill(20);
        }
        assert_eq!(
            detect_sidebar_splitter_x(&pixels, rect, position.bounds, dpi),
            Some(splitter)
        );
        let scan = Band { rect, pixels };
        let geometry =
            auto_header_geometry(&scan, HeaderCropConfig::default(), (position, dpi), 305).unwrap();
        assert_eq!(geometry.layout_mode, HeaderLayoutMode::Narrow);
        assert_eq!(geometry.splitter_x, None);
        assert_eq!(geometry.right_splitter_x, Some(splitter));
    }

    #[test]
    fn auto_layout_crops_wide_and_narrow_titles_and_only_the_card_text() {
        use crate::crop::tests::{wechat_header_pixels, wechat_input_pixels};

        let dpi = 144;
        let config = HeaderCropConfig::default();
        for (wide, window_width, chat_left, title_left, pane) in [
            (true, 950, 465, 480, None),
            (true, 2305, 465, 480, Some(920)),
            (false, 355, 66, 126, None),
        ] {
            let bounds = Rect {
                left: -200,
                top: 100,
                right: -200 + window_width,
                bottom: 950,
            };
            let position = WindowRect {
                bounds,
                minimized: false,
            };
            let scan_rect = config.compute_header_scan_rect(position, dpi).unwrap();
            assert_eq!(scan_rect.height(), Some(108));
            let scan = Band {
                rect: scan_rect,
                pixels: wechat_header_pixels(scan_rect, wide, false, pane),
            };
            let (header, geometry) = crop_auto_header(scan, config, (position, dpi), 305).unwrap();
            let expected_mode = if wide {
                HeaderLayoutMode::Wide
            } else {
                HeaderLayoutMode::Narrow
            };
            assert_eq!(geometry.layout_mode, expected_mode);
            assert_eq!(geometry.chat_left_px, chat_left);
            assert_eq!(geometry.right_splitter_x, pane);
            let right = bounds.left + pane.map(|x| x - 18).unwrap_or(window_width);
            assert_eq!(
                header.rect,
                Rect {
                    left: bounds.left + title_left,
                    top: bounds.top + 33,
                    right,
                    bottom: bounds.top + 108,
                }
            );
            assert!(
                header
                    .pixels
                    .chunks_exact(4)
                    .any(|p| p == [170, 169, 169, 255])
            );
            assert!(
                header
                    .pixels
                    .chunks_exact(4)
                    .all(|p| p == [31, 30, 30, 255] || p == [170, 169, 169, 255])
            );

            let input_scan = geometry.input_scan_rect((position, dpi)).unwrap();
            assert_eq!(
                input_scan,
                Rect {
                    left: bounds.left + chat_left,
                    top: bounds.bottom - 339,
                    right,
                    bottom: bounds.bottom - 12,
                }
            );
            let (pixels, card) = wechat_input_pixels(input_scan, false);
            let scan = Band {
                rect: input_scan,
                pixels,
            };
            let (text_rect, detected_card) = geometry
                .input_rect(InputCropConfig::default(), (position, dpi), Some(&scan))
                .unwrap();
            assert_eq!(detected_card, Some(card));
            assert_eq!(
                text_rect,
                Rect {
                    left: card.left + 12,
                    right: card.right - 12,
                    top: card.top + 9,
                    bottom: card.bottom - 63,
                }
            );
            let input = scan.crop(text_rect).unwrap();
            assert_eq!(
                input.pixels.len(),
                bgra_len(text_rect.width().unwrap(), text_rect.height().unwrap()).unwrap()
            );
            assert!(
                input
                    .pixels
                    .chunks_exact(4)
                    .any(|p| p == [221, 221, 221, 255])
            );
            assert!(
                input
                    .pixels
                    .chunks_exact(4)
                    .all(|p| p == [31, 30, 30, 255] || p == [221, 221, 221, 255])
            );
            assert_eq!(
                serde_json::to_value(geometry.layout_mode).unwrap(),
                if wide { "wide" } else { "narrow" }
            );
        }
    }

    #[test]
    fn narrow_mode_without_a_card_uses_the_configured_input_band() {
        let bounds = Rect {
            left: -200,
            top: 100,
            right: 155,
            bottom: 950,
        };
        let position = WindowRect {
            bounds,
            minimized: false,
        };
        let dpi = 144;
        let header = HeaderGeometry {
            crop_rect: Rect {
                left: bounds.left + 126,
                top: 133,
                bottom: 208,
                ..bounds
            },
            layout_mode: HeaderLayoutMode::Narrow,
            chat_left_px: 66,
            splitter_x: None,
            right_splitter_x: None,
        };
        let scan = header.input_scan_rect((position, dpi)).unwrap();
        let scan = Band {
            rect: scan,
            pixels: vec![0; bgra_len(scan.width().unwrap(), scan.height().unwrap()).unwrap()],
        };
        let (input, card) = header
            .input_rect(InputCropConfig::default(), (position, dpi), Some(&scan))
            .unwrap();
        assert_eq!(card, None);
        assert_eq!(
            input,
            Rect {
                left: bounds.left + 66,
                top: 740,
                right: bounds.right - 36,
                bottom: 884
            }
        );
        assert!(scan.crop(input).is_some());
    }

    #[test]
    fn normalizes_chinese_english_and_mixed_ocr() {
        for (input, expected) in [
            ("张 三", "张三"),
            ("产 品 讨 论 群 (12)", "产品讨论群 (12)"),
            (" Alice\t Morgan ", "Alice Morgan"),
            ("Project Atlas", "Project Atlas"),
            ("项 目 Alpha 群 (8)", "项目 Alpha 群 (8)"),
            ("项目 Alpha 群 (8)", "项目 Alpha 群 (8)"),
            ("𠮷\u{3000} 野", "𠮷野"),
            ("\u{feff}张\u{0007}\u{200b} 三", "张三"),
        ] {
            assert_eq!(normalize_peer_name(input).as_deref(), Some(expected));
        }
        assert_eq!(normalize_peer_name(" \n\u{0000}\u{feff}\u{200b} "), None);
    }

    #[test]
    fn winrt_ocr_recognizes_a_blank_in_memory_bitmap() {
        let ocr = Ocr::new().expect("initialize a Windows OCR language");
        let (width, height) = (160, 64);
        let white = vec![255; (width * height * 4) as usize];
        let text = ocr
            .recognize(&white, width, height)
            .expect("recognize blank bitmap");
        assert_eq!(normalize_peer_name(&text), None);
    }

    #[test]
    fn upscales_bgra_with_bilinear_samples_and_replicates_edges() {
        let input = [0, 4, 8, 0, 3, 12, 40, 64, 9, 20, 56, 128, 31, 28, 72, 255];
        let (output, width, height) = upscale_bgra_2x(&input, 2, 2);
        assert_eq!((width, height, output.len()), (4, 4, 64));
        let pixel = |x: usize, y: usize| {
            let offset = (y * 4 + x) * 4;
            &output[offset..offset + 4]
        };
        assert_eq!(pixel(0, 0), &input[0..4]);
        assert_eq!(pixel(1, 0), &[2, 8, 24, 32]);
        assert_eq!(pixel(0, 1), &[5, 12, 32, 64]);
        assert_eq!(pixel(1, 1), &[11, 16, 44, 112]);
        assert_eq!(pixel(3, 1), &[17, 20, 56, 160]);
        assert_eq!(pixel(1, 3), &[20, 24, 64, 192]);
        assert_eq!(pixel(3, 3), &input[12..16]);
        assert_eq!(
            upscale_bgra_2x(&[1, 2, 3, 255], 1, 1),
            ([1, 2, 3, 255].repeat(4), 2, 2)
        );
    }

    #[test]
    fn cleans_winrt_spaces_and_invisible_chars_in_input_lines() {
        assert_eq!(
            normalize_input_line(" \u{feff}今 \u{200d}天\u{0007}  Hello\t  world\u{2060} ")
                .as_deref(),
            Some("今天 Hello world")
        );
        assert_eq!(normalize_input_line(" \u{200b}\u{200c}\u{0000} "), None);
    }
}
