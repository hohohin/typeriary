use std::{mem::size_of, time::Instant};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT},
        Graphics::Gdi::{
            ClientToScreen, GetDC, GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST,
            MONITORINFO, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, PtInRect, ReleaseDC,
        },
        UI::{
            HiDpi::{
                GetDpiForMonitor, GetDpiForWindow, GetWindowDpiAwarenessContext,
                LogicalToPhysicalPointForPerMonitorDPI, MDT_EFFECTIVE_DPI,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::{
                EnumWindows, GA_ROOT, GUITHREADINFO, GetAncestor, GetClassNameW, GetSystemMetrics,
                GetWindowRect, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
            },
        },
    },
    core::{BOOL, w},
};

use crate::rime_pipe::{AnchorRect, WindowKey, gui_thread_info};

use super::{
    MIN_CARD_WIDTH, WEASEL_CARET_CLEARANCE_DIP, hwnd, rect, scaled,
    state::View,
    surface::{FontCache, Panel},
};

pub(super) fn window_anchor_rect(window: WindowKey) -> Option<AnchorRect> {
    let _dpi = typeriary_poc_wechat_ocr::window::PerMonitorDpi::enter().ok();
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(hwnd(window.0 as usize), &mut bounds) }
        .ok()
        .map(|()| AnchorRect {
            left: bounds.left,
            top: bounds.top,
            right: bounds.right,
            bottom: bounds.bottom,
        })
}

pub(crate) fn work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

pub(super) fn monitor_dpi(window: HWND, monitor: HMONITOR) -> u32 {
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        if !window.is_invalid() && MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) == monitor {
            dpi = GetDpiForWindow(window).max(96);
        } else if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() {
            dpi = 96;
        }
    }
    dpi.max(96)
}

pub(crate) fn clamp_position((x, y): (i32, i32), (width, height): (i32, i32), work: RECT) -> RECT {
    let width = width.min(work.right - work.left);
    let height = height.min(work.bottom - work.top);
    let x = x.clamp(work.left, work.right - width);
    let y = y.clamp(work.top, work.bottom - height);
    rect(x, y, x + width, y + height)
}

pub(super) fn drag_position(
    cursor: POINT,
    grab_rx: f32,
    grab_ry: f32,
    size: (i32, i32),
    work: RECT,
) -> RECT {
    let x = cursor.x - (size.0 as f32 * grab_rx).round() as i32;
    let y = cursor.y - (size.1 as f32 * grab_ry).round() as i32;
    clamp_position((x, y), size, work)
}

pub(crate) fn default_placement(
    target: RECT,
    input: Option<RECT>,
    work: RECT,
    size: (i32, i32),
    gap: i32,
    bottom_inset: i32,
) -> RECT {
    let (width, height) = size;
    let position = if let Some(input) = input {
        let above = input.top.saturating_sub(height).saturating_sub(gap);
        (
            input.left,
            if above >= work.top {
                above
            } else {
                input.bottom.saturating_add(gap)
            },
        )
    } else {
        (
            target.left + (target.right - target.left - width) / 2,
            target.bottom - height - bottom_inset,
        )
    };
    clamp_position(position, size, work)
}

pub(super) fn fallback_max_width(zone: RECT, work: RECT, dpi: u32) -> i32 {
    let work_w = work.right - work.left;
    let left_space = zone
        .left
        .saturating_sub(scaled(8, dpi))
        .saturating_sub(work.left);
    if left_space >= scaled(MIN_CARD_WIDTH, dpi) {
        left_space.min(work_w)
    } else {
        work_w
    }
}

pub(super) fn fallback_left_placement(
    zone: RECT,
    work: RECT,
    size: (i32, i32),
    gap: i32,
) -> RECT {
    let left_x = zone.left.saturating_sub(gap).saturating_sub(size.0);
    if left_x >= work.left {
        return clamp_position((left_x, zone.top), size, work);
    }
    let above = zone.top.saturating_sub(size.1).saturating_sub(gap);
    let y = if above >= work.top {
        above
    } else {
        zone.bottom.saturating_add(gap)
    };
    clamp_position((zone.left, y), size, work)
}

pub(super) fn overlap_area(a: RECT, b: RECT) -> i64 {
    let width = i64::from(a.right.min(b.right)) - i64::from(a.left.max(b.left));
    let height = i64::from(a.bottom.min(b.bottom)) - i64::from(a.top.max(b.top));
    width.max(0) * height.max(0)
}

pub(super) fn union_rect(a: RECT, b: RECT) -> RECT {
    rect(
        a.left.min(b.left),
        a.top.min(b.top),
        a.right.max(b.right),
        a.bottom.max(b.bottom),
    )
}

pub(crate) fn avoid_obstacles(
    bar: RECT,
    obstacles: &[RECT],
    input: Option<RECT>,
    work: RECT,
    gap: i32,
) -> RECT {
    let size = (bar.right - bar.left, bar.bottom - bar.top);
    let bar = clamp_position((bar.left, bar.top), size, work);
    let Some(blocked) = obstacles
        .iter()
        .copied()
        .filter(|r| overlap_area(bar, *r) > 0)
        .reduce(union_rect)
    else {
        return bar;
    };
    let score = |r: RECT| {
        let dx = i64::from(r.left) - i64::from(bar.left);
        let dy = i64::from(r.top) - i64::from(bar.top);
        let input_overlap = input.map_or(0, |i| overlap_area(r, i));
        (
            // Never trade a clear typing area for less overlap with a popup.
            input_overlap > 0,
            obstacles.iter().map(|o| overlap_area(r, *o)).sum::<i64>(),
            input_overlap,
            dx * dx + dy * dy,
        )
    };
    let mut best = bar;
    let mut best_score = score(bar);
    let mut consider = |x, y| {
        let candidate = clamp_position((x, y), size, work);
        let rank = score(candidate);
        if rank < best_score {
            best = candidate;
            best_score = rank;
        }
    };
    for r in std::iter::once(&blocked).chain(obstacles) {
        for x in [bar.left, r.left, r.right - size.0] {
            consider(x, r.top - gap - size.1);
            consider(x, r.bottom + gap);
            if let Some(input) = input {
                consider(x, input.top - gap - size.1);
                consider(x, input.bottom + gap);
            }
        }
        for y in [bar.top, r.top, r.bottom - size.1] {
            consider(r.left - gap - size.0, y);
            consider(r.right + gap, y);
        }
    }
    if let Some(zone) = input
        && bar.right <= zone.left
    {
        // A popup may block the whole left dock on a short work area.
        consider(zone.right.saturating_add(gap), bar.top);
    }
    best
}

#[derive(Clone, Copy)]
pub(crate) struct WeaselWindow {
    pub hwnd: HWND,
    pub rect: RECT,
}

pub(crate) fn weasel_candidate_windows(work: RECT) -> Vec<WeaselWindow> {
    struct Search {
        work: RECT,
        windows: Vec<WeaselWindow>,
    }
    unsafe extern "system" fn visit(window: HWND, param: LPARAM) -> BOOL {
        let search = unsafe { &mut *(param.0 as *mut Search) };
        let mut name = [0; 32];
        let mut bounds = RECT::default();
        unsafe {
            if IsWindowVisible(window).as_bool() {
                let length = GetClassNameW(window, &mut name);
                if &name[..length as usize] == w!("Weasel").as_wide()
                    && GetWindowRect(window, &mut bounds).is_ok()
                    && bounds.right - bounds.left >= 20
                    && bounds.bottom - bounds.top >= 16
                    && overlap_area(bounds, search.work) > 0
                {
                    search.windows.push(WeaselWindow {
                        hwnd: window,
                        rect: bounds,
                    });
                }
            }
        }
        BOOL(1)
    }
    let mut search = Search {
        work,
        windows: Vec::new(),
    };
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&raw mut search) as isize)) };
    search.windows
}

fn virtual_screen_rect() -> RECT {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width > 0 && height > 0 {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    } else {
        RECT {
            left: -32_768,
            top: -32_768,
            right: 32_768,
            bottom: 32_768,
        }
    }
}

pub(crate) fn weasel_candidate_visible() -> bool {
    weasel_candidate_windows(virtual_screen_rect())
        .into_iter()
        .any(|w| w.rect.right - w.rect.left >= 80 && w.rect.bottom - w.rect.top >= 28)
}

fn is_candidate_popup(rect: RECT, dpi: u32) -> bool {
    rect.right - rect.left >= scaled(80, dpi) && rect.bottom - rect.top >= scaled(28, dpi)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WeaselFallback {
    pub target_window: WindowKey,
    // Stored relative to target window top-left so moving the window stays aligned.
    pub offset_left: i32,
    pub offset_top: i32,
    pub width: i32,
    pub height: i32,
}

impl WeaselFallback {
    pub(super) fn rect_in(self, target: RECT) -> RECT {
        let left = target.left.saturating_add(self.offset_left);
        let top = target.top.saturating_add(self.offset_top);
        rect(
            left,
            top,
            left.saturating_add(self.width),
            top.saturating_add(self.height),
        )
    }

    pub(super) fn protected_zone_in(self, target: RECT, dpi: u32) -> RECT {
        let mut r = self.rect_in(target);
        r.top = r
            .top
            .saturating_sub(scaled(WEASEL_CARET_CLEARANCE_DIP, dpi));
        r
    }

    pub(super) fn observe(
        slot: &mut Option<Self>,
        windows: &[WeaselWindow],
        target_window: WindowKey,
        target: RECT,
        dpi: u32,
    ) -> Option<HWND> {
        if slot.is_some_and(|existing| existing.target_window != target_window) {
            *slot = None;
        }
        let primary = windows
            .iter()
            .max_by_key(|w| overlap_area(w.rect, w.rect))
            .map(|w| w.hwnd);
        if let Some(cand) = windows
            .iter()
            .filter(|w| is_candidate_popup(w.rect, dpi) && overlap_area(w.rect, target) > 0)
            .max_by_key(|w| overlap_area(w.rect, w.rect))
        {
            let offset_left = cand.rect.left - target.left;
            let offset_top = cand.rect.top - target.top;
            let width = cand.rect.right - cand.rect.left;
            let height = cand.rect.bottom - cand.rect.top;
            if let Some(existing) = slot.as_mut()
                && (offset_top - existing.offset_top).abs() <= scaled(64, dpi)
            {
                // Follow earlier line starts, but stay put as typing advances or wraps.
                existing.offset_left = existing.offset_left.min(offset_left);
                existing.offset_top = existing.offset_top.min(offset_top);
                existing.width = existing.width.max(width);
                existing.height = existing.height.max(height);
            } else {
                *slot = Some(Self {
                    target_window,
                    offset_left,
                    offset_top,
                    width,
                    height,
                });
            }
        }
        primary
    }
}

// A line (including a collapsed TextPattern selection) identifies the input monitor.
// A large control may straddle monitors, so its top-left corner is not a caret.
pub(super) fn precise_input(caret: Option<RECT>, uia: Option<RECT>, dpi: u32) -> Option<RECT> {
    caret.or_else(|| uia.filter(|r| (1..=scaled(64, dpi)).contains(&(r.bottom - r.top))))
}

// Prefer the caret or UIA input control; Weasel is avoided as an obstacle and used only as a fallback.
pub(super) fn placement_anchor(
    caret: Option<RECT>,
    uia: Option<RECT>,
    weasel_fallback: Option<RECT>,
) -> Option<RECT> {
    caret.or(uia).or(weasel_fallback)
}

pub(super) fn place_window(
    bar: HWND,
    view: &View,
    panel: &mut Panel,
    weasel_fallback: &mut Option<WeaselFallback>,
    fonts: &mut FontCache,
    animations_enabled: bool,
) -> Option<(RECT, u32, Option<HWND>)> {
    let window = hwnd(view.target.window.0 as usize);
    let mut target = RECT::default();
    unsafe { GetWindowRect(window, &mut target) }.ok()?;
    let target_dpi = unsafe { GetDpiForWindow(window) }.max(96);
    let fixed = panel
        .drag
        .and(panel.rect)
        .map(|r| (r.left, r.top))
        .or(view.pinned_position)
        .or(view.temporary_position);
    let anchor = view.target.resolved_anchor(target);
    let caret =
        gui_thread_info(view.target.window).and_then(|info| caret_rect(info, target, window));
    let is_selection = view.selection || view.scope_label == "划词";
    let precise = if is_selection {
        anchor.or(caret)
    } else {
        precise_input(caret, anchor, target_dpi)
    };
    let input_monitor = unsafe {
        if let Some(line) = precise {
            MonitorFromPoint(
                POINT {
                    x: line.left,
                    y: line.top,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        } else {
            MonitorFromRect(&anchor.unwrap_or(target), MONITOR_DEFAULTTONEAREST)
        }
    };
    let input_work = work_area(input_monitor)?;
    let windows = weasel_candidate_windows(input_work);
    let primary = WeaselFallback::observe(
        weasel_fallback,
        &windows,
        view.target.window,
        target,
        target_dpi,
    );
    let now = Instant::now();
    let resized = panel.resize_primary_with_motion(view, now, animations_enabled);
    let fallback_zone = (!is_selection)
        .then(|| weasel_fallback.map(|w| w.protected_zone_in(target, target_dpi)))
        .flatten();
    let using_weasel_fallback = precise.is_none() && anchor.is_none() && fallback_zone.is_some();
    let input = placement_anchor(precise, anchor, fallback_zone);
    let monitor = unsafe {
        if let Some((x, y)) = fixed {
            MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST)
        } else if let Some(rect) = input {
            MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST)
        } else {
            input_monitor
        }
    };
    let work = if monitor == input_monitor {
        input_work
    } else {
        work_area(monitor)?
    };
    let dpi = monitor_dpi(bar, monitor);
    let max_width_px = if using_weasel_fallback
        && let Some(zone) = fallback_zone
    {
        fallback_max_width(zone, work, dpi)
    } else {
        work.right - work.left
    };
    let text = view.layout_text();
    let needs_measure = resized
        || panel.max_width_px != max_width_px
        || panel.work != work
        || panel.dpi != dpi
        || panel.view.as_ref().is_none_or(|old| {
            old.generation != view.generation
                || old.layout_text() != text
                || old.footer_label() != view.footer_label()
                || old.main_button != view.main_button
                || old.status_kind != view.status_kind
        });
    if needs_measure {
        let dc = unsafe { GetDC(Some(bar)) };
        if dc.is_invalid() {
            return None;
        }
        panel.measure_for_view(
            dc,
            view,
            max_width_px,
            work.bottom - work.top,
            dpi,
            Some(fonts),
        );
        unsafe { ReleaseDC(Some(bar), dc) };
        panel.max_width_px = max_width_px;
    }
    panel.work = work;
    let size = panel.step_size_animation(now, dpi, animations_enabled);
    let mut obstacles: Vec<_> = windows.iter().map(|w| w.rect).collect();
    if let Some(voice_rect) = crate::voice_input::active_voice_hud_rect() {
        obstacles.push(voice_rect);
    }
    let gap = scaled(8, dpi);
    let bounds = if let Some(position) = fixed {
        clamp_position(position, size, work)
    } else if using_weasel_fallback {
        let zone = fallback_zone.unwrap();
        let bar = fallback_left_placement(zone, work, size, gap);
        avoid_obstacles(bar, &obstacles, Some(zone), work, gap)
    } else {
        let bottom_inset =
            scaled(185, dpi).min(((target.bottom - target.top) / 2).max(scaled(110, dpi)));
        let bar = default_placement(target, input, work, size, gap, bottom_inset);
        avoid_obstacles(bar, &obstacles, input, work, gap)
    };
    Some((bounds, dpi, primary))
}

pub(crate) fn caret_rect(info: GUITHREADINFO, bounds: RECT, window: HWND) -> Option<RECT> {
    let caret = info.hwndCaret;
    if caret.is_invalid()
        || unsafe { GetAncestor(caret, GA_ROOT) } != window
        || info.rcCaret.bottom <= info.rcCaret.top
    {
        return None;
    }
    let mut start = POINT {
        x: info.rcCaret.left,
        y: info.rcCaret.top,
    };
    let mut end = POINT {
        x: info.rcCaret.right,
        y: info.rcCaret.bottom,
    };
    unsafe {
        let prior = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(caret));
        if prior.0.is_null() {
            return None;
        }
        let mapped = ClientToScreen(caret, &mut start).as_bool()
            && ClientToScreen(caret, &mut end).as_bool();
        SetThreadDpiAwarenessContext(prior);
        if !mapped
            || !LogicalToPhysicalPointForPerMonitorDPI(Some(caret), &mut start).as_bool()
            || !LogicalToPhysicalPointForPerMonitorDPI(Some(caret), &mut end).as_bool()
            || !PtInRect(&bounds, start).as_bool()
            || !PtInRect(
                &bounds,
                POINT {
                    x: end.x.max(start.x),
                    y: end.y - 1,
                },
            )
            .as_bool()
        {
            return None;
        }
    }
    Some(rect(start.x, start.y, end.x, end.y))
}
