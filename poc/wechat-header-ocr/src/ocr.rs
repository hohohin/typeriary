use std::{ffi::c_void, ptr, slice};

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
    HeaderCropConfig, InputCropConfig, LeftAnchor, ManualCropOverride, Rect, WindowRect, bgra_len,
    crop_bgra_x, detect_right_pane_splitter_x, detect_sidebar_splitter_x, dip_to_px_i32,
    fallback_left_offset_px, px_to_dip_rounded,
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
        let (header, input_rect, header_geometry) = if let Some(cfg) = manual_override {
            let Some((header_rect, input_rect)) = cfg.compute_rects(position, dpi) else {
                return Ok(None);
            };
            let Some(header) = capture(header_rect)? else {
                return Ok(None);
            };
            (header, input_rect, HeaderGeometry::fixed(header_rect))
        } else {
            if window_geometry() != Some(geometry) {
                return Ok(None);
            }
            let Some((header, header_geometry)) = self.capture_header(header_config, geometry)?
            else {
                return Ok(None);
            };
            let Some(input_rect) =
                header_geometry.input_rect(header_config, input_config, geometry)
            else {
                return Ok(None);
            };
            (header, input_rect, header_geometry)
        };
        let Some(input) = capture(input_rect)? else {
            return Ok(None);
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

struct HeaderGeometry {
    crop_rect: Rect,
    splitter_x: Option<i32>,
    right_splitter_x: Option<i32>,
}

impl HeaderGeometry {
    fn fixed(crop_rect: Rect) -> Self {
        Self {
            crop_rect,
            splitter_x: None,
            right_splitter_x: None,
        }
    }

    fn input_rect(
        &self,
        header_config: HeaderCropConfig,
        input_config: InputCropConfig,
        (position, dpi): (WindowRect, u32),
    ) -> Option<Rect> {
        if matches!(header_config.left, LeftAnchor::AutoSplitter { .. }) {
            input_config.compute_input_rect_with_bounds(
                position,
                dpi,
                self.crop_rect,
                self.crop_rect.left - position.bounds.left,
                right_crop_limit(self.right_splitter_x, dpi),
            )
        } else {
            input_config.compute_input_rect(position, dpi, self.crop_rect)
        }
    }
}

pub enum WeChatCaptureMode {
    Watch,
    Inspect,
}

pub struct WeChatFrame {
    pub geometry: (WindowRect, u32),
    pub header: Band,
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
    let splitter_x = detect_sidebar_splitter_x(&scan.pixels, scan.rect, bounds, dpi);
    let left = match splitter_x {
        Some(x) => x.checked_add(dip_to_px_i32(8, dpi))?,
        None => fallback_left_offset_px(bounds.width()?, dpi, fallback_dip),
    };
    let right_splitter_x = detect_right_pane_splitter_x(&scan.pixels, scan.rect, bounds, dpi, left);
    let crop_rect = config.compute_header_rect_with_bounds(
        position,
        dpi,
        left,
        right_crop_limit(right_splitter_x, dpi),
    )?;
    Some(HeaderGeometry {
        crop_rect,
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
    let crop_rect = header.crop_rect;
    let rect = clip_rect_to_bounds(crop_rect, scan.rect)?;
    if (rect.top, rect.bottom) != (scan.rect.top, scan.rect.bottom) {
        return None;
    }
    let pixels = crop_bgra_x(
        &scan.pixels,
        scan.rect.width()?,
        scan.rect.height()?,
        rect.left - scan.rect.left,
        rect.right - scan.rect.left,
    )?;
    Some((Band { rect, pixels }, header))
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
        header.and_then(|header| {
            Some((
                header.crop_rect,
                header.input_rect(header_config, input_config, geometry)?,
            ))
        })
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
    let lo = percentile(count.div_ceil(20)).min(hi.saturating_sub(32));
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
    fn leaves_light_and_invalid_bgra_unchanged() {
        for pixels in [&[128, 128, 128, 0][..], &[245; 8], &[], &[20; 3], &[20; 5]] {
            assert_eq!(invert_dark_bgra(pixels), None);
        }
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
        for (splitter, effective_left) in [(Some(465), 477), (None, 457)] {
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
        let input = geometry
            .input_rect(config, InputCropConfig::default(), (position, dpi))
            .unwrap();
        assert_eq!(input.right, band.rect.right);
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
