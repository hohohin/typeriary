use std::{ffi::c_void, ptr, slice};

use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetWindowDC, HBITMAP, HDC, HGDIOBJ,
    IntersectClipRect, NOMIRRORBITMAP, NULLREGION, ReleaseDC, RestoreDC, SRCCOPY, SaveDC,
    SelectObject, SetViewportOrgEx,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{IsHungAppWindow, PW_RENDERFULLCONTENT};
use windows::core::{Error, HSTRING};

use crate::Result;
use crate::crop::{HeaderCropConfig, Rect};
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

    pub fn capture(&self, window: &Window, config: HeaderCropConfig) -> Result<Option<Header>> {
        let Some((position, dpi)) = window.geometry() else {
            return Ok(None);
        };
        let Some(rect) = config.compute_header_rect(position, dpi) else {
            return Ok(None);
        };
        let width = rect.width().ok_or("Invalid crop width")?;
        let height = rect.height().ok_or("Invalid crop height")?;
        if width as u32 > self.max_dimension || height as u32 > self.max_dimension {
            return Err("Header crop exceeds the Windows OCR image dimension limit".into());
        }

        let origin = (
            rect.left - position.bounds.left,
            rect.top - position.bounds.top,
        );
        let Some(pixels) = capture_pixels(window.hwnd, origin, width, height)? else {
            return Ok(None);
        };
        // A window can move, resize, change DPI or disappear while the GDI call is in flight.
        match window.geometry() {
            Some((current, current_dpi))
                if !current.minimized
                    && current.bounds == position.bounds
                    && current_dpi == dpi =>
            {
                Ok(Some(Header { rect, pixels }))
            }
            _ => Ok(None),
        }
    }

    pub fn recognize(&self, pixels: &[u8], width: i32, height: i32) -> Result<String> {
        let writer = DataWriter::new()?;
        writer.WriteBytes(pixels)?;
        let buffer = writer.DetachBuffer()?;
        let bitmap =
            SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, width, height)?;
        let result = self.engine.RecognizeAsync(&bitmap)?.get()?;
        Ok(result.Text()?.to_string_lossy())
    }
}

pub struct Header {
    pub rect: Rect,
    pub pixels: Vec<u8>,
}

struct WindowDc {
    hwnd: HWND,
    dc: HDC,
}

impl WindowDc {
    fn new(hwnd: HWND) -> Result<Self> {
        if hwnd.0.is_null() {
            return Err("A target window is required for capture".into());
        }
        let dc = unsafe { GetWindowDC(Some(hwnd)) };
        if dc.is_invalid() {
            return Err(Error::from_win32().into());
        }
        Ok(Self { hwnd, dc })
    }
}

impl Drop for WindowDc {
    fn drop(&mut self) {
        unsafe { ReleaseDC(Some(self.hwnd), self.dc) };
    }
}

struct HeaderDib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

impl HeaderDib {
    fn new(source: Option<HDC>, width: i32, height: i32) -> Result<Self> {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|bytes| *bytes <= isize::MAX as usize)
            .ok_or("Invalid header buffer length")?;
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
        unsafe { self.bits.write_bytes(0xa5, self.len) };
    }

    fn set_crop_origin(&self, x: i32, y: i32, width: i32, height: i32) -> bool {
        unsafe {
            SetViewportOrgEx(self.dc, -x, -y, None).as_bool()
                && IntersectClipRect(self.dc, x, y, x + width, y + height).0 > NULLREGION.0
        }
    }

    fn copy_pixels(&self) -> Option<Vec<u8>> {
        // The caller has flushed GDI before inspecting the selected bitmap.
        let pixels = unsafe { slice::from_raw_parts(self.bits, self.len) };
        if pixels.chunks_exact(4).any(|pixel| pixel == [0xa5; 4]) {
            return None;
        }
        let mut pixels = pixels.to_vec();
        // BI_RGB's fourth channel is reserved. Make it opaque and stable for OCR and hashing.
        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        Some(pixels)
    }
}

impl Drop for HeaderDib {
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

fn capture_pixels(
    hwnd: HWND,
    (x, y): (i32, i32),
    width: i32,
    height: i32,
) -> Result<Option<Vec<u8>>> {
    let source = WindowDc::new(hwnd)?;
    // The backing bitmap has room for just the header crop, including on the PrintWindow path.
    let mut dib = HeaderDib::new(Some(source.dc), width, height)?;
    dib.clear();

    if !unsafe { IsHungAppWindow(hwnd).as_bool() } {
        let saved = unsafe { SaveDC(dib.dc) };
        if saved != 0 {
            let printed = dib.set_crop_origin(x, y, width, height)
                && unsafe {
                    PrintWindow(hwnd, dib.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool()
                };
            unsafe {
                RestoreDC(dib.dc, saved).ok()?;
                GdiFlush().ok()?;
            }
            if printed && let Some(pixels) = dib.copy_pixels() {
                return Ok(Some(pixels));
            }
            dib.clear();
        }
    }

    unsafe {
        BitBlt(
            dib.dc,
            0,
            0,
            width,
            height,
            Some(source.dc),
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{BLACKNESS, PatBlt, WHITENESS};

    #[test]
    fn gdi_destination_clips_to_the_in_memory_header() {
        let (x, y, width, height) = (32, 8, 48, 16);
        let mut dib = HeaderDib::new(None, width, height).unwrap();
        dib.clear();
        assert!(dib.set_crop_origin(x, y, width, height));
        unsafe {
            // Draw a synthetic window with a white header and black surroundings.
            PatBlt(dib.dc, 0, 0, 120, 240, BLACKNESS).ok().unwrap();
            PatBlt(dib.dc, x, y, width, height, WHITENESS).ok().unwrap();
            GdiFlush().ok().unwrap();
        }
        let pixels = dib.copy_pixels().unwrap();
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        assert!(pixels.iter().all(|&byte| byte == 255));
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
}
