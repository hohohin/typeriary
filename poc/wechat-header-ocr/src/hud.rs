use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{
    COLORREF, ERROR_SUCCESS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
    SetLastError, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
    DeleteObject, DrawTextW, GdiFlush, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromRect, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowDisplayAffinity, HTCLIENT,
    HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage,
    RegisterClassW, SM_SWAPBUTTON, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor, SetTimer, SetWindowDisplayAffinity, SetWindowLongW,
    SetWindowPos, ShowWindow, ULW_ALPHA, UnregisterClassW, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Error, PCWSTR, w};

use crate::Result;
use crate::crop::{
    MAX_HEADER_DIP, MAX_INPUT_HEIGHT_DIP, MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP,
    MIN_HEADER_INPUT_GAP_DIP, MIN_HEADER_WIDTH_DIP, MIN_INPUT_WIDTH_DIP,
    MIN_MANUAL_HEADER_HEIGHT_DIP, MIN_MANUAL_INPUT_HEIGHT_DIP, ManualCropOverride, Rect,
    WindowRect, bgra_len, dip_to_px_i32, max_dip_within_px, px_to_dip_rounded,
};
use crate::ocr::{BandDib, virtual_screen_rect};

pub type HudShared = Arc<Mutex<HudState>>;

pub struct HudState {
    pub visible: bool,
    pub window_rect: Rect,
    pub dpi: u32,
    pub header_rect: Rect,
    pub input_rect: Rect,
    pub adjust_mode: bool,
    pub manual_override: Option<ManualCropOverride>,
    pub crop_config_path: Option<PathBuf>,
    target_id: usize,
}

impl HudState {
    pub fn new(
        crop_config_path: Option<PathBuf>,
        manual_override: Option<ManualCropOverride>,
    ) -> Self {
        let empty = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        Self {
            visible: false,
            window_rect: empty,
            dpi: 96,
            header_rect: empty,
            input_rect: empty,
            adjust_mode: false,
            manual_override,
            crop_config_path,
            target_id: 0,
        }
    }

    pub fn publish(
        &mut self,
        window: HWND,
        (position, dpi, header, input): (WindowRect, u32, Rect, Rect),
        sampled_override: Option<ManualCropOverride>,
    ) -> bool {
        // A drag or reset can finish while the monitoring thread is capturing this frame.
        if self.manual_override != sampled_override {
            return false;
        }
        self.target_id = window.0 as usize;
        self.window_rect = position.bounds;
        self.dpi = dpi;
        self.header_rect = header;
        self.input_rect = input;
        self.visible = true;
        true
    }

    fn snapshot(&self) -> View {
        View {
            visible: self.visible && unsafe { GetForegroundWindow() }.0 as usize == self.target_id,
            target_id: self.target_id,
            window: self.window_rect,
            dpi: self.dpi,
            header: self.header_rect,
            input: self.input_rect,
            adjust: self.adjust_mode,
            manual: self.manual_override.is_some(),
        }
    }
}

pub fn load_crop_override(path: &Path) -> Option<ManualCropOverride> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn save_crop_override(path: &Path, override_cfg: Option<ManualCropOverride>) -> Result<()> {
    let Some(cfg) = override_cfg else {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        };
    };
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let file_name = path
        .file_name()
        .ok_or("Crop config path needs a file name")?;
    let mut temp_name = file_name.to_os_string();
    temp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let temp_path = path.with_file_name(temp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)?;
    let written = (|| -> Result<()> {
        serde_json::to_writer_pretty(&mut file, &cfg)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    })();
    drop(file);
    let saved = written.and_then(|()| Ok(fs::rename(&temp_path, path)?));
    if saved.is_err() {
        let _ = fs::remove_file(temp_path);
    }
    saved
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BandId {
    Header,
    Input,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Edge {
    Move,
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

fn handles(rect: Rect) -> [(Edge, POINT); 8] {
    let (left, top, right, bottom) = (rect.left, rect.top, rect.right - 1, rect.bottom - 1);
    let (x, y) = (left + (right - left) / 2, top + (bottom - top) / 2);
    [
        (Edge::TopLeft, POINT { x: left, y: top }),
        (Edge::TopRight, POINT { x: right, y: top }),
        (
            Edge::BottomRight,
            POINT {
                x: right,
                y: bottom,
            },
        ),
        (Edge::BottomLeft, POINT { x: left, y: bottom }),
        (Edge::Top, POINT { x, y: top }),
        (Edge::Right, POINT { x: right, y }),
        (Edge::Bottom, POINT { x, y: bottom }),
        (Edge::Left, POINT { x: left, y }),
    ]
}

fn near(point: POINT, center: POINT, radius: i32) -> bool {
    point.x.abs_diff(center.x) <= radius as u32 && point.y.abs_diff(center.y) <= radius as u32
}

fn hit_test_boxes(header: Rect, input: Rect, dpi: u32, point: POINT) -> Option<(BandId, Edge)> {
    let slop = dip_to_px_i32(5, dpi).max(1);
    for (band, rect) in [(BandId::Header, header), (BandId::Input, input)] {
        if let Some((edge, _)) = handles(rect)
            .into_iter()
            .find(|&(_, center)| near(point, center, slop))
        {
            return Some((band, edge));
        }
        if contains(rect, point) {
            let edge = if point.y - rect.top < slop {
                Edge::Top
            } else if rect.bottom - point.y <= slop {
                Edge::Bottom
            } else if point.x - rect.left < slop {
                Edge::Left
            } else if rect.right - point.x <= slop {
                Edge::Right
            } else {
                Edge::Move
            };
            return Some((band, edge));
        }
    }
    None
}

fn contains(rect: Rect, point: POINT) -> bool {
    (rect.left..rect.right).contains(&point.x) && (rect.top..rect.bottom).contains(&point.y)
}

fn orange(alpha: u8) -> [u8; 4] {
    [0, (u16::from(alpha) * 140 / 255) as u8, alpha, alpha]
}

fn paint_rect(pixels: &mut [u8], canvas: Rect, rect: Rect, color: [u8; 4]) {
    let Some(rect) = rect.intersect(canvas) else {
        return;
    };
    let stride = canvas.width().unwrap() as usize * 4;
    for y in rect.top..rect.bottom {
        let row = (y - canvas.top) as usize * stride;
        let start = row + (rect.left - canvas.left) as usize * 4;
        let end = row + (rect.right - canvas.left) as usize * 4;
        for pixel in pixels[start..end].chunks_exact_mut(4) {
            pixel.copy_from_slice(&color);
        }
    }
}

fn render_overlay_bgra(
    pixels: &mut [u8],
    canvas: Rect,
    header: Rect,
    input: Rect,
    dpi: u32,
    adjust_mode: bool,
) -> Option<()> {
    let width = canvas.width()?;
    if bgra_len(width, canvas.height()?) != Some(pixels.len()) {
        return None;
    }
    pixels.fill(0);
    let border = dip_to_px_i32(2, dpi).max(1);
    let dash = dip_to_px_i32(8, dpi).max(1);
    let period = dash + dip_to_px_i32(5, dpi).max(1);
    let radius = dip_to_px_i32(4, dpi).max(1);
    let fill = orange(if adjust_mode { 64 } else { 46 });
    let stroke = orange(if adjust_mode { 255 } else { 245 });
    for rect in [header, input] {
        let Some(clipped) = rect.intersect(canvas) else {
            continue;
        };
        for y in clipped.top..clipped.bottom {
            let edge_y = y - rect.top < border || rect.bottom - y <= border;
            let row = (y - canvas.top) as usize * width as usize;
            for x in clipped.left..clipped.right {
                let edge_x = x - rect.left < border || rect.right - x <= border;
                let color = if (edge_y && (x - rect.left) % period < dash)
                    || (edge_x && (y - rect.top) % period < dash)
                {
                    stroke
                } else if !edge_y && !edge_x {
                    fill
                } else {
                    continue;
                };
                let offset = (row + (x - canvas.left) as usize) * 4;
                pixels[offset..offset + 4].copy_from_slice(&color);
            }
        }
        if adjust_mode {
            for (_, POINT { x, y }) in handles(rect) {
                paint_rect(pixels, canvas, around(x, y, radius), orange(255));
                paint_rect(pixels, canvas, around(x, y, radius / 2), [255; 4]);
            }
        }
    }
    Some(())
}

fn around(x: i32, y: i32, radius: i32) -> Rect {
    Rect {
        left: x.saturating_sub(radius),
        top: y.saturating_sub(radius),
        right: x.saturating_add(radius + 1),
        bottom: y.saturating_add(radius + 1),
    }
}

#[derive(Clone, Copy)]
enum AxisDrag {
    Fixed,
    Move,
    Start,
    End,
}

impl Edge {
    fn axes(self) -> (AxisDrag, AxisDrag) {
        use AxisDrag::{End, Fixed, Move, Start};
        match self {
            Self::Move => (Move, Move),
            Self::TopLeft => (Start, Start),
            Self::Top => (Fixed, Start),
            Self::TopRight => (End, Start),
            Self::Right => (End, Fixed),
            Self::BottomRight => (End, End),
            Self::Bottom => (Fixed, End),
            Self::BottomLeft => (Start, End),
            Self::Left => (Start, Fixed),
        }
    }
}

fn drag_axis(
    (start, length): (u32, u32),
    movement: AxisDrag,
    delta: i64,
    min: u32,
    max: u32,
    limit: u32,
) -> (u32, u32) {
    let end = start + length;
    let within = |value: i64, lo: u32, hi: u32| value.clamp(i64::from(lo), i64::from(hi)) as u32;
    match movement {
        AxisDrag::Fixed => (start, length),
        AxisDrag::Move => (within(i64::from(start) + delta, 0, limit - length), length),
        AxisDrag::Start => {
            let new_start = within(i64::from(start) + delta, end.saturating_sub(max), end - min);
            (new_start, end - new_start)
        }
        AxisDrag::End => (
            start,
            within(i64::from(length) + delta, min, max.min(limit - start)),
        ),
    }
}

fn apply_drag(
    base: ManualCropOverride,
    window: WindowRect,
    dpi: u32,
    (band, edge): (BandId, Edge),
    origin: POINT,
    cursor: POINT,
) -> Option<ManualCropOverride> {
    base.compute_rects(window, dpi)?;
    let mut cfg = base.clamp_for_window(window, dpi);
    let dx = i64::from(cursor.x) - i64::from(origin.x);
    let dy = i64::from(cursor.y) - i64::from(origin.y);
    let to_dip = |px: i64| {
        px.signum()
            * i64::from(px_to_dip_rounded(
                px.abs().min(i64::from(i32::MAX)) as i32,
                dpi,
            ))
    };
    let width = max_dip_within_px(window.bounds.width()?, dpi);
    let height = max_dip_within_px(window.bounds.height()?, dpi);
    let (horizontal, vertical) = edge.axes();
    match band {
        BandId::Header => {
            (cfg.header_left_dip, cfg.header_width_dip) = drag_axis(
                (cfg.header_left_dip, cfg.header_width_dip),
                horizontal,
                to_dip(dx),
                MIN_HEADER_WIDTH_DIP,
                width,
                width,
            );
            let limit = MAX_HEADER_DIP.min(
                height
                    - cfg.input_bottom_inset_dip
                    - cfg.input_height_dip
                    - MIN_HEADER_INPUT_GAP_DIP,
            );
            (cfg.header_top_dip, cfg.header_height_dip) = drag_axis(
                (cfg.header_top_dip, cfg.header_height_dip),
                vertical,
                to_dip(dy),
                MIN_MANUAL_HEADER_HEIGHT_DIP,
                MAX_HEADER_DIP,
                limit,
            );
        }
        BandId::Input => {
            (cfg.input_left_dip, cfg.input_width_dip) = drag_axis(
                (cfg.input_left_dip, cfg.input_width_dip),
                horizontal,
                to_dip(dx),
                MIN_INPUT_WIDTH_DIP,
                width,
                width,
            );
            let limit = MAX_INPUT_TOP_INSET_FROM_BOTTOM_DIP.min(
                height - cfg.header_top_dip - cfg.header_height_dip - MIN_HEADER_INPUT_GAP_DIP,
            );
            // The input is measured from the bottom, so its vertical axis points up.
            let vertical = match vertical {
                AxisDrag::Start => AxisDrag::End,
                AxisDrag::End => AxisDrag::Start,
                other => other,
            };
            (cfg.input_bottom_inset_dip, cfg.input_height_dip) = drag_axis(
                (cfg.input_bottom_inset_dip, cfg.input_height_dip),
                vertical,
                -to_dip(dy),
                MIN_MANUAL_INPUT_HEIGHT_DIP,
                MAX_INPUT_HEIGHT_DIP,
                limit,
            );
        }
    }
    Some(cfg.clamp_for_window(window, dpi))
}

#[derive(Clone, Copy)]
struct View {
    visible: bool,
    target_id: usize,
    window: Rect,
    dpi: u32,
    header: Rect,
    input: Rect,
    adjust: bool,
    manual: bool,
}

impl View {
    fn window_rect(self) -> WindowRect {
        WindowRect {
            bounds: self.window,
            minimized: false,
        }
    }

    fn hit(self, point: POINT) -> Option<(BandId, Edge)> {
        if !self.visible || !self.adjust {
            return None;
        }
        hit_test_boxes(self.header, self.input, self.dpi, point)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct OverlayView {
    header: Rect,
    input: Rect,
    dpi: u32,
    adjust: bool,
}

impl OverlayView {
    fn canvas(self) -> Rect {
        let pad = if self.adjust {
            dip_to_px_i32(4, self.dpi).max(1)
        } else {
            0
        };
        Rect {
            left: self.header.left.min(self.input.left).saturating_sub(pad),
            top: self.header.top.min(self.input.top).saturating_sub(pad),
            right: self.header.right.max(self.input.right).saturating_add(pad),
            bottom: self
                .header
                .bottom
                .max(self.input.bottom)
                .saturating_add(pad),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct BarView {
    rect: Rect,
    window: Rect,
    dpi: u32,
    adjust: bool,
    manual: bool,
}

impl BarView {
    fn new(view: View) -> Self {
        let width = dip_to_px_i32(320, view.dpi);
        let height = dip_to_px_i32(30, view.dpi);
        let win = win_rect(view.window);
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if unsafe {
            GetMonitorInfoW(
                MonitorFromRect(&win, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
        } {
            monitor.rcWork
        } else {
            win
        };
        let left =
            (view.window.right - width).clamp(work.left, (work.right - width).max(work.left));
        let outer_top = view.window.top - height;
        let top = if outer_top >= work.top {
            outer_top
        } else {
            view.window.top + dip_to_px_i32(4, view.dpi)
        }
        .clamp(work.top, (work.bottom - height).max(work.top));
        Self {
            rect: Rect {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
            window: view.window,
            dpi: view.dpi,
            adjust: view.adjust,
            manual: view.manual,
        }
    }

    fn cells(self) -> [Rect; 3] {
        let rect = self.rect;
        let width = rect.right - rect.left;
        let splits = [
            rect.left,
            rect.left + width * 38 / 100,
            rect.left + width * 76 / 100,
            rect.right,
        ];
        std::array::from_fn(|i| Rect {
            left: splits[i],
            right: splits[i + 1],
            ..rect
        })
    }

    fn button_at(self, cursor: POINT) -> Option<usize> {
        self.cells()[..2]
            .iter()
            .position(|&rect| contains(rect, cursor))
    }
}

fn win_rect(rect: Rect) -> RECT {
    RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

fn paint_bar(dib: &mut BandDib, bar: BarView) -> Result<()> {
    let local = |rect: Rect| Rect {
        left: rect.left - bar.rect.left,
        top: rect.top - bar.rect.top,
        right: rect.right - bar.rect.left,
        bottom: rect.bottom - bar.rect.top,
    };
    let canvas = local(bar.rect);
    let [toggle, reset, status] = bar.cells().map(local);
    let pixels = dib.pixels_mut();
    paint_rect(pixels, canvas, canvas, [37, 35, 34, 255]);
    let gap = dip_to_px_i32(2, bar.dpi).max(1);
    for cell in [toggle, reset] {
        let button = Rect {
            left: cell.left + gap,
            top: gap,
            right: cell.right - gap,
            bottom: canvas.bottom - gap,
        };
        paint_rect(pixels, canvas, button, [61, 56, 52, 255]);
    }
    let font = unsafe {
        CreateFontW(
            -dip_to_px_i32(14, bar.dpi),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            u32::from(DEFAULT_PITCH.0),
            w!("Microsoft YaHei UI"),
        )
    };
    if font.is_invalid() {
        return Err(Error::from_win32().into());
    }
    let selected = unsafe { SelectObject(dib.dc, font.into()) };
    let result = (|| -> Result<()> {
        if selected.is_invalid() {
            return Err(Error::from_win32().into());
        }
        unsafe { SetBkMode(dib.dc, TRANSPARENT) };
        let toggle_text = if bar.adjust {
            "[锁定穿透]"
        } else {
            "[调整区域]"
        };
        let status_text = if bar.adjust || bar.manual {
            "微调"
        } else {
            "自动"
        };
        for (rect, text, color) in [
            (toggle, toggle_text, 0x00f8_f8f8),
            (reset, "[恢复自动]", 0x00f8_f8f8),
            (status, status_text, 0x0098_cdff),
        ] {
            let mut text: Vec<_> = text.encode_utf16().collect();
            let mut rect = win_rect(rect);
            let height = unsafe {
                SetTextColor(dib.dc, COLORREF(color));
                DrawTextW(
                    dib.dc,
                    &mut text,
                    &mut rect,
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                )
            };
            if height == 0 {
                return Err("Could not draw WeChat HUD control text".into());
            }
        }
        unsafe { GdiFlush().ok()? };
        Ok(())
    })();
    unsafe {
        if !selected.is_invalid() {
            SelectObject(dib.dc, selected);
        }
        let _ = DeleteObject(font.into());
    }
    result?;
    // GDI DrawText does not preserve the DIB's alpha channel. The bar is opaque.
    for alpha in dib.pixels_mut().iter_mut().skip(3).step_by(4) {
        *alpha = 255;
    }
    Ok(())
}

const TIMER_ID: usize = 1;
const HUD_STYLE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_LAYERED.0 | WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0);

struct WindowClass {
    name: PCWSTR,
    instance: HINSTANCE,
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(self.name, Some(self.instance)) };
    }
}

struct NativeWindow {
    hwnd: HWND,
    _class: WindowClass,
}

impl NativeWindow {
    fn new(name: PCWSTR, style: WINDOW_EX_STYLE, instance: HINSTANCE) -> Result<Self> {
        let registration = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: name,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&registration) } == 0 {
            return Err(Error::from_win32().into());
        }
        let class = WindowClass { name, instance };
        let hwnd = unsafe {
            CreateWindowExW(
                style,
                name,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )?
        };
        let window = Self {
            hwnd,
            _class: class,
        };
        unsafe {
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
                .map_err(|error| format!("WeChat HUD capture exclusion failed: {error}"))?;
            let mut affinity = 0;
            GetWindowDisplayAffinity(hwnd, &mut affinity)?;
            if affinity != WDA_EXCLUDEFROMCAPTURE.0 {
                return Err("WeChat HUD capture exclusion is unavailable".into());
            }
        }
        Ok(window)
    }

    fn update(&self, rect: Rect, draw: impl FnOnce(&mut BandDib) -> Result<()>) -> Result<()> {
        let (width, height) = (
            rect.width().ok_or("Invalid HUD width")?,
            rect.height().ok_or("Invalid HUD height")?,
        );
        let mut dib = BandDib::new(None, width, height)?;
        draw(&mut dib)?;
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&POINT {
                    x: rect.left,
                    y: rect.top,
                }),
                Some(&SIZE {
                    cx: width,
                    cy: height,
                }),
                Some(dib.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                }),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    }

    fn set_passthrough(&self, passthrough: bool) -> Result<()> {
        let style = if passthrough {
            HUD_STYLE | WS_EX_TRANSPARENT
        } else {
            HUD_STYLE
        };
        unsafe {
            SetLastError(ERROR_SUCCESS);
            if SetWindowLongW(self.hwnd, GWL_EXSTYLE, style.0 as i32) == 0
                && GetLastError() != ERROR_SUCCESS
            {
                return Err(Error::from_win32().into());
            }
        }
        Ok(())
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

struct Drag {
    target_id: usize,
    window: WindowRect,
    dpi: u32,
    hit: (BandId, Edge),
    origin: POINT,
    base: ManualCropOverride,
    changed: bool,
}

struct HudUi {
    shared: HudShared,
    overlay: NativeWindow,
    bar: NativeWindow,
    previous_overlay: Option<OverlayView>,
    previous_bar: Option<BarView>,
    drag: Option<Drag>,
    stop: mpsc::Receiver<()>,
    failure: Option<String>,
}

impl HudUi {
    fn new(shared: HudShared, stop: mpsc::Receiver<()>) -> Result<Self> {
        if unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
            .0
            .is_null()
        {
            return Err(Error::from_win32().into());
        }
        let instance = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
        let overlay = NativeWindow::new(
            w!("TyperiaryWeChatHudOverlay"),
            HUD_STYLE | WS_EX_TRANSPARENT,
            instance,
        )?;
        let bar = NativeWindow::new(w!("TyperiaryWeChatHudBar"), HUD_STYLE, instance)?;
        if unsafe { SetTimer(Some(bar.hwnd), TIMER_ID, 40, None) } == 0 {
            return Err(Error::from_win32().into());
        }
        Ok(Self {
            shared,
            overlay,
            bar,
            previous_overlay: None,
            previous_bar: None,
            drag: None,
            stop,
            failure: None,
        })
    }

    fn view(&self) -> View {
        self.shared.lock().unwrap().snapshot()
    }

    fn refresh(&mut self) -> Result<()> {
        let mut view = self.view();
        if !view.visible {
            if self.previous_overlay.take().is_some() {
                unsafe {
                    let _ = ShowWindow(self.overlay.hwnd, SW_HIDE);
                }
            }
            if self.previous_bar.take().is_some() {
                unsafe {
                    let _ = ShowWindow(self.bar.hwnd, SW_HIDE);
                }
            }
            self.finish_drag();
            return Ok(());
        }
        if self.drag.is_some() {
            // A no-activate window can lose mouse messages when the pointer leaves its painted area.
            let button = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } == 0 {
                VK_LBUTTON
            } else {
                VK_RBUTTON
            };
            self.move_drag(view, cursor_position()?);
            if unsafe { GetAsyncKeyState(i32::from(button.0)) } >= 0 {
                self.finish_drag();
            }
            view = self.view();
        }

        let overlay = OverlayView {
            header: view.header,
            input: view.input,
            dpi: view.dpi,
            adjust: view.adjust,
        };
        if self.previous_overlay != Some(overlay) {
            if self.previous_overlay.map(|previous| previous.adjust) != Some(view.adjust) {
                self.overlay.set_passthrough(!view.adjust)?;
            }
            let canvas = overlay.canvas();
            self.overlay.update(canvas, |dib| {
                render_overlay_bgra(
                    dib.pixels_mut(),
                    canvas,
                    view.header,
                    view.input,
                    view.dpi,
                    view.adjust,
                )
                .ok_or_else(|| "Could not render WeChat HUD overlay".into())
            })?;
            if self.previous_overlay.is_none() {
                unsafe {
                    let _ = ShowWindow(self.overlay.hwnd, SW_SHOWNOACTIVATE);
                }
            }
            self.previous_overlay = Some(overlay);
        }
        // Monitor placement changes only with the window bounds or DPI. Mouse drags leave the bar in place.
        let mut bar = self
            .previous_bar
            .filter(|bar| bar.window == view.window && bar.dpi == view.dpi)
            .unwrap_or_else(|| BarView::new(view));
        bar.adjust = view.adjust;
        bar.manual = view.manual;
        if self.previous_bar != Some(bar) {
            self.bar.update(bar.rect, |dib| paint_bar(dib, bar))?;
            if self.previous_bar.is_none() {
                unsafe {
                    SetWindowPos(
                        self.bar.hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    )?;
                }
            }
            self.previous_bar = Some(bar);
        }
        Ok(())
    }

    fn start_drag(&mut self, point: POINT) {
        let state = self.shared.lock().unwrap();
        let view = state.snapshot();
        let Some(hit) = view.hit(point) else { return };
        let window = view.window_rect();
        let Some(base) = state
            .manual_override
            .or_else(|| ManualCropOverride::from_rects(window, view.dpi, view.header, view.input))
        else {
            return;
        };
        drop(state);
        self.drag = Some(Drag {
            target_id: view.target_id,
            window,
            dpi: view.dpi,
            hit,
            origin: point,
            base,
            changed: false,
        });
        unsafe { SetCapture(self.overlay.hwnd) };
    }

    fn move_drag(&mut self, view: View, cursor: POINT) {
        let Some(drag) = self.drag.as_ref() else {
            return;
        };
        if !view.visible
            || !view.adjust
            || drag.target_id != view.target_id
            || drag.window != view.window_rect()
            || drag.dpi != view.dpi
        {
            self.finish_drag();
            return;
        }
        if !drag.changed && near(cursor, drag.origin, dip_to_px_i32(1, view.dpi).max(1)) {
            return;
        }
        let Some(cfg) = apply_drag(
            drag.base,
            drag.window,
            drag.dpi,
            drag.hit,
            drag.origin,
            cursor,
        ) else {
            return;
        };
        let desktop = virtual_screen_rect();
        let Some((header, input)) =
            cfg.compute_rects(drag.window, drag.dpi)
                .and_then(|(header, input)| {
                    Some((header.intersect(desktop)?, input.intersect(desktop)?))
                })
        else {
            return;
        };
        let mut state = self.shared.lock().unwrap();
        if state.target_id != drag.target_id
            || state.window_rect != drag.window.bounds
            || state.dpi != drag.dpi
            || !state.visible
            || !state.adjust_mode
        {
            return;
        }
        if (header, input) != (state.header_rect, state.input_rect) {
            state.manual_override = Some(cfg);
            state.header_rect = header;
            state.input_rect = input;
            self.drag.as_mut().unwrap().changed = true;
        }
    }

    fn finish_drag(&mut self) {
        let Some(drag) = self.drag.take() else { return };
        if unsafe { GetCapture() } == self.overlay.hwnd {
            let _ = unsafe { ReleaseCapture() };
        }
        if drag.changed {
            let state = self.shared.lock().unwrap();
            let path = state.crop_config_path.clone();
            let cfg = state.manual_override;
            drop(state);
            if let Some(path) = path {
                if let Err(error) = save_crop_override(&path, cfg) {
                    eprintln!("WeChat HUD could not save {}: {error}", path.display());
                }
            }
        }
    }

    fn click_bar(&mut self, cursor: POINT) -> Result<()> {
        if !self.view().visible {
            return Ok(());
        }
        match self.previous_bar.and_then(|bar| bar.button_at(cursor)) {
            Some(0) => {
                self.finish_drag();
                let mut state = self.shared.lock().unwrap();
                state.adjust_mode = !state.adjust_mode;
            }
            Some(1) => {
                self.finish_drag();
                let path = self.shared.lock().unwrap().crop_config_path.clone();
                if let Some(path) = path {
                    if let Err(error) = save_crop_override(&path, None) {
                        eprintln!("WeChat HUD could not reset {}: {error}", path.display());
                        return Ok(());
                    }
                }
                let mut state = self.shared.lock().unwrap();
                state.manual_override = None;
                state.adjust_mode = false;
            }
            _ => return Ok(()),
        }
        self.refresh()
    }

    fn handle(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM) -> Result<Option<LRESULT>> {
        let is_overlay = hwnd == self.overlay.hwnd;
        match msg {
            WM_TIMER if hwnd == self.bar.hwnd && wparam.0 == TIMER_ID => {
                if self.stop.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    self.refresh()?;
                } else {
                    unsafe { PostQuitMessage(0) };
                }
            }
            WM_NCHITTEST if is_overlay => {
                let hit = self.view().hit(cursor_position()?);
                return Ok(Some(LRESULT(if hit.is_some() {
                    HTCLIENT as isize
                } else {
                    HTTRANSPARENT as isize
                })));
            }
            WM_SETCURSOR => {
                let point = cursor_position()?;
                let cursor = if is_overlay {
                    use Edge::*;
                    match self
                        .drag
                        .as_ref()
                        .map(|drag| drag.hit)
                        .or_else(|| self.view().hit(point))
                    {
                        Some((_, TopLeft | BottomRight)) => IDC_SIZENWSE,
                        Some((_, TopRight | BottomLeft)) => IDC_SIZENESW,
                        Some((_, Top | Bottom)) => IDC_SIZENS,
                        Some((_, Left | Right)) => IDC_SIZEWE,
                        Some((_, Move)) => IDC_SIZEALL,
                        None => IDC_ARROW,
                    }
                } else if self
                    .previous_bar
                    .and_then(|bar| bar.button_at(point))
                    .is_some()
                {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                unsafe { SetCursor(Some(LoadCursorW(None, cursor)?)) };
                return Ok(Some(LRESULT(1)));
            }
            WM_LBUTTONDOWN if is_overlay => self.start_drag(cursor_position()?),
            WM_LBUTTONDOWN => self.click_bar(cursor_position()?)?,
            WM_MOUSEMOVE if is_overlay && self.drag.is_some() => self.refresh()?,
            WM_LBUTTONUP if is_overlay && self.drag.is_some() => {
                self.move_drag(self.view(), cursor_position()?);
                self.finish_drag();
                self.refresh()?;
            }
            WM_CANCELMODE | WM_CAPTURECHANGED if is_overlay => self.finish_drag(),
            _ => return Ok(None),
        }
        Ok(Some(LRESULT(0)))
    }
}

fn cursor_position() -> Result<POINT> {
    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor)? };
    Ok(cursor)
}

thread_local! {
    static UI: RefCell<Option<HudUi>> = const { RefCell::new(None) };
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    let handled = UI.with(|cell| {
        // Layered window updates can send synchronous messages back to this procedure.
        let mut borrow = cell.try_borrow_mut().ok()?;
        let ui = borrow.as_mut()?;
        match ui.handle(hwnd, msg, wparam) {
            Ok(result) => result,
            Err(error) => {
                ui.failure = Some(error.to_string());
                unsafe { PostQuitMessage(1) };
                Some(LRESULT(0))
            }
        }
    });
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

pub struct Hud {
    pub shared: HudShared,
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<std::result::Result<(), String>>>,
}

impl Hud {
    pub fn check(&mut self) -> Result<()> {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            let worker = self.worker.take().unwrap();
            worker.join().map_err(|_| "WeChat HUD thread panicked")??;
            return Err("WeChat HUD closed unexpectedly".into());
        }
        Ok(())
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn spawn_hud(shared: HudShared) -> Result<Hud> {
    let (stop, stopping) = mpsc::channel();
    let (ready, startup) = mpsc::sync_channel(0);
    let thread_state = Arc::clone(&shared);
    let worker = thread::Builder::new()
        .name("wechat-hud".into())
        .spawn(move || {
            let ui = HudUi::new(thread_state, stopping).map_err(|error| error.to_string())?;
            UI.with(|cell| cell.replace(Some(ui)));
            let result = if ready.send(()).is_ok() {
                message_loop()
            } else {
                Ok(())
            };
            let mut ui = UI.with(|cell| cell.take()).unwrap();
            ui.finish_drag();
            let _ = unsafe { KillTimer(Some(ui.bar.hwnd), TIMER_ID) };
            result.and(ui.failure.take().map_or(Ok(()), Err))
        })?;
    if startup.recv().is_err() {
        worker.join().map_err(|_| "WeChat HUD thread panicked")??;
        return Err("WeChat HUD failed to start".into());
    }
    Ok(Hud {
        shared,
        stop,
        worker: Some(worker),
    })
}

fn message_loop() -> std::result::Result<(), String> {
    let mut msg = MSG::default();
    loop {
        match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
            -1 => return Err(Error::from_win32().to_string()),
            0 => return Ok(()),
            _ => unsafe { DispatchMessageW(&msg) },
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(height: i32) -> WindowRect {
        WindowRect {
            bounds: Rect {
                left: -200,
                top: 100,
                right: 800,
                bottom: 100 + height,
            },
            minimized: false,
        }
    }

    fn manual() -> ManualCropOverride {
        ManualCropOverride {
            header_left_dip: 320,
            header_top_dip: 8,
            header_width_dip: 280,
            header_height_dip: 52,
            input_left_dip: 320,
            input_bottom_inset_dip: 30,
            input_width_dip: 420,
            input_height_dip: 70,
        }
    }

    #[test]
    fn overlay_draws_premultiplied_orange_fill_transparent_dashes_and_handles() {
        let canvas = Rect {
            left: -10,
            top: -10,
            right: 80,
            bottom: 160,
        };
        let header = Rect {
            left: 0,
            top: 0,
            right: 60,
            bottom: 20,
        };
        let input = Rect {
            left: 4,
            top: 120,
            right: 56,
            bottom: 150,
        };
        let width = canvas.width().unwrap();
        let mut pixels = vec![255; bgra_len(width, canvas.height().unwrap()).unwrap()];
        let pixel = |p: &[u8], x, y| {
            let i = (((y - canvas.top) * width + (x - canvas.left)) * 4) as usize;
            <[u8; 4]>::try_from(&p[i..i + 4]).unwrap()
        };
        for dpi in [96, 144] {
            render_overlay_bgra(&mut pixels, canvas, header, input, dpi, false).unwrap();
            assert_eq!(pixel(&pixels, 25, 10), [0, 25, 46, 46]);
            assert_eq!(pixel(&pixels, 30, 130), [0, 25, 46, 46]);
            assert_eq!(pixel(&pixels, 5, 0), [0, 134, 245, 245]);
            assert_eq!(pixel(&pixels, dip_to_px_i32(8, dpi), 0), [0; 4]);
            assert_eq!(pixel(&pixels, dip_to_px_i32(8, dpi), 19), [0; 4]);
            assert_eq!(pixel(&pixels, 0, dip_to_px_i32(8, dpi)), [0; 4]);
            assert_eq!(
                pixel(&pixels, dip_to_px_i32(13, dpi), 0),
                [0, 134, 245, 245]
            );
            assert_eq!(pixel(&pixels, -1, 0), [0; 4]);
            assert_eq!(pixel(&pixels, 25, 50), [0; 4]);
        }
        render_overlay_bgra(&mut pixels, canvas, header, input, 96, true).unwrap();
        assert_eq!(pixel(&pixels, 25, 10), [0, 35, 64, 64]);
        assert_eq!(pixel(&pixels, -1, -1), [255; 4]);
        assert_eq!(pixel(&pixels, 29, 0), [255; 4]);
        assert_eq!(pixel(&pixels, 25, 50), [0; 4]);
    }

    #[test]
    fn hit_test_covers_all_handles_edges_interiors_and_the_transparent_gap() {
        let (header, input) = manual().compute_rects(window(600), 144).unwrap();
        for (band, rect) in [(BandId::Header, header), (BandId::Input, input)] {
            for (edge, point) in handles(rect) {
                assert_eq!(
                    hit_test_boxes(header, input, 144, point),
                    Some((band, edge))
                );
            }
            assert_eq!(
                hit_test_boxes(
                    header,
                    input,
                    144,
                    POINT {
                        x: rect.left + 20,
                        y: rect.top + 1
                    }
                ),
                Some((band, Edge::Top))
            );
            assert_eq!(
                hit_test_boxes(
                    header,
                    input,
                    144,
                    POINT {
                        x: rect.left + 20,
                        y: rect.top + 12
                    }
                ),
                Some((band, Edge::Move))
            );
        }
        assert_eq!(
            hit_test_boxes(
                header,
                input,
                144,
                POINT {
                    x: header.left + 20,
                    y: header.bottom + 10
                }
            ),
            None
        );
    }

    #[test]
    fn drag_moves_or_resizes_without_leaving_the_privacy_bands() {
        let base = manual();
        let origin = POINT::default();
        let dpi = 96;
        let position = window(500);
        let resize = |band, edge, x, y| {
            apply_drag(base, position, dpi, (band, edge), origin, POINT { x, y }).unwrap()
        };

        let header = resize(BandId::Header, Edge::BottomRight, -1000, 1000);
        assert_eq!(header.header_left_dip, base.header_left_dip);
        assert_eq!(header.header_width_dip, 48);
        assert_eq!(header.header_top_dip + header.header_height_dip, 96);
        let short_header = resize(BandId::Header, Edge::Top, 0, 1000);
        assert_eq!(short_header.header_height_dip, 16);
        assert_eq!(
            short_header.header_top_dip + short_header.header_height_dip,
            60
        );

        let input = resize(BandId::Input, Edge::TopLeft, -1000, -1000);
        assert_eq!(
            input.input_left_dip + input.input_width_dip,
            base.input_left_dip + base.input_width_dip
        );
        assert_eq!(input.input_height_dip, 180);
        assert_eq!(input.input_bottom_inset_dip, base.input_bottom_inset_dip);
        let tiny_input = resize(BandId::Input, Edge::Bottom, 0, -1000);
        assert_eq!(tiny_input.input_height_dip, 20);
        let moved_input = resize(BandId::Input, Edge::Move, 12, -1000);
        assert_eq!(moved_input.input_left_dip, base.input_left_dip + 12);
        assert_eq!(
            moved_input.input_bottom_inset_dip + moved_input.input_height_dip,
            226
        );

        for dpi in [96, 144, 157] {
            let small = window(dip_to_px_i32(240, dpi));
            let moved = apply_drag(
                base,
                small,
                dpi,
                (BandId::Input, Edge::Move),
                origin,
                POINT { x: -500, y: -500 },
            )
            .unwrap();
            let (header, input) = moved.compute_rects(small, dpi).unwrap();
            assert!(input.top - header.bottom >= dip_to_px_i32(80, dpi));
            assert_eq!(input.left, small.bounds.left);
            assert_eq!(moved.header_height_dip, base.header_height_dip);
        }
    }

    #[test]
    fn crop_config_json_round_trips_replaces_and_resets() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let path = folder.join(format!("hud-crop-test-{}.json", std::process::id()));
        fs::create_dir_all(folder).unwrap();
        struct Cleanup<'a>(&'a Path);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0);
            }
        }
        let _cleanup = Cleanup(&path);
        save_crop_override(&path, None).unwrap();
        assert_eq!(load_crop_override(&path), None);
        let first = manual();
        save_crop_override(&path, Some(first)).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["input_height_dip"], 70);
        assert_eq!(load_crop_override(&path), Some(first));
        let second = ManualCropOverride {
            header_width_dip: 311,
            ..first
        };
        save_crop_override(&path, Some(second)).unwrap();
        assert_eq!(load_crop_override(&path), Some(second));
        fs::write(&path, "{ malformed").unwrap();
        assert_eq!(load_crop_override(&path), None);
        save_crop_override(&path, None).unwrap();
        assert!(!path.exists());
        save_crop_override(&path, None).unwrap();
    }
}
