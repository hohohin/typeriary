use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    sync::{Arc, atomic::Ordering, mpsc::SyncSender},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
                DwmSetWindowAttribute,
            },
            Gdi::{
                BeginPaint, ClientToScreen, DT_CALCRECT, DT_END_ELLIPSIS, DT_SINGLELINE,
                DT_VCENTER, DT_WORDBREAK, EndPaint, GdiFlush, GetDC, InvalidateRect,
                MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromWindow, PAINTSTRUCT,
                PtInRect, ReleaseDC, ScreenToClient, SetBkMode, SetTextColor, TRANSPARENT,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, TME_LEAVE,
                TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
            },
            WindowsAndMessaging::{
                CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
                HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IsWindow, IsWindowVisible,
                KillTimer, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage, RegisterClassW,
                SW_HIDE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SWP_SHOWWINDOW, SetTimer,
                SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, UnregisterClassW,
                WINDOW_EX_STYLE, WM_CAPTURECHANGED, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_DPICHANGED,
                WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
                WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_NCHITTEST, WM_PAINT, WM_RBUTTONDOWN,
                WM_SETTINGCHANGE, WM_SHOWWINDOW, WM_SYSCOLORCHANGE, WM_THEMECHANGED, WM_TIMER,
                WNDCLASSW, WNDPROC, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{PCWSTR, w},
};

use super::{
    CLASS, FADE_IN_START_ALPHA, FadeAnim, MENU_CLASS, TICK_ACTIVE_MS, TICK_IDLE_MS, TIMER_ID,
    TOOLTIP_CLASS, TOOLTIP_DELAY, WM_DRAFT_CHANGED, WM_MOUSELEAVE, WM_THEME_REFRESH,
    client_area_animations_enabled,
    placement::{
        WeaselFallback, clamp_position, drag_position, monitor_dpi, place_window, work_area,
    },
    rect, scaled,
    state::{Button, Drag, HoverTarget, PauseOption, Shared, StatusKind, View, tooltip_for},
    surface::{
        DibSurface, FontCache, Panel, RenderCache, ThemePalette, bgra, draw_text, fill,
        select_font, text_width,
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TimerMode {
    #[default]
    Stopped,
    Idle,
    Active,
}

pub(super) struct Hud {
    pub shared: Arc<Shared>,
    pub panel: RefCell<Panel>,
    pub window_weasel_fallback: RefCell<Option<WeaselFallback>>,
    pub palette: Cell<ThemePalette>,
    pub native_border: Cell<bool>,
    pub tooltip_native_border: Cell<bool>,
    pub tooltip: Cell<HWND>,
    pub menu_window: Cell<HWND>,
    pub tip: RefCell<Option<Tip>>,
    pub render_cache: RefCell<RenderCache>,
    pub timer_mode: Cell<TimerMode>,
    pub animations_enabled: Cell<bool>,
    pub last_pulse_paint: Cell<Option<Instant>>,
    pub fade_anim: Cell<Option<FadeAnim>>,
    pub alpha: Cell<u8>,
    pub fading_out: Cell<bool>,
}

pub(super) fn hud_loop(shared: Arc<Shared>, ready: SyncSender<Result<usize>>) {
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let hud = Hud::new(shared);
    let run = || -> Result<()> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        let bar_class = WindowClass::register(instance, CLASS, Some(window_proc))?;
        let tip_class = WindowClass::register(instance, TOOLTIP_CLASS, Some(tooltip_proc))?;
        let menu_class = WindowClass::register(instance, MENU_CLASS, Some(menu_proc))?;
        let window = bar_class.create(&hud, WS_EX_LAYERED)?;
        let menu = menu_class.create(&hud, WS_EX_LAYERED)?;
        hud.menu_window.set(menu.0);
        let tooltip = tip_class.create(&hud, WS_EX_TRANSPARENT)?;
        hud.tooltip.set(tooltip.0);
        // Timer starts only when the HUD becomes visible (on WM_DRAFT_CHANGED).
        if ready.send(Ok(window.0.0 as usize)).is_ok() {
            let mut message = MSG::default();
            unsafe {
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        Ok(())
    };
    if let Err(error) = run() {
        let _ = ready.send(Err(error));
    }
}

// Drop windows before their classes, including on partial initialization.
pub(super) struct WindowClass {
    name: PCWSTR,
    instance: HINSTANCE,
}

impl WindowClass {
    pub(super) fn register(instance: HINSTANCE, name: PCWSTR, proc: WNDPROC) -> Result<Self> {
        let class = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: instance,
            lpszClassName: name,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(windows::core::Error::from_thread()).context("无法注册翻译条窗口类");
        }
        Ok(Self { name, instance })
    }

    pub(super) fn create(&self, hud: &Hud, extra: WINDOW_EX_STYLE) -> Result<OwnedWindow> {
        unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | extra,
                self.name,
                w!("实时翻译"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(self.instance),
                Some((hud as *const Hud).cast()),
            )
        }
        .map(OwnedWindow)
        .context("无法创建实时翻译窗口")
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(self.name, Some(self.instance)) };
    }
}

pub(super) struct OwnedWindow(pub HWND);

impl Drop for OwnedWindow {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

unsafe fn window_hud(window: HWND, msg: u32, lp: LPARAM) -> *const Hud {
    if msg == WM_NCCREATE {
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize) };
    }
    unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *const Hud }
}

pub(super) unsafe extern "system" fn window_proc(
    window: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    let hud = unsafe { window_hud(window, msg, lp) };
    let Some(hud) = (unsafe { hud.as_ref() }) else {
        return unsafe { DefWindowProcW(window, msg, wp, lp) };
    };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(if hud.fading_out.get() {
            HTTRANSPARENT as isize
        } else {
            HTCLIENT as isize
        }),
        WM_ERASEBKGND => LRESULT(1),
        WM_SHOWWINDOW if wp.0 == 0 => {
            hud.reset_panel(window);
            unsafe { DefWindowProcW(window, msg, wp, lp) }
        }
        WM_CREATE | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED | WM_THEME_REFRESH => {
            let palette = ThemePalette::for_shared(&hud.shared);
            hud.palette.set(palette);
            hud.native_border.set(false);
            hud.animations_enabled.set(client_area_animations_enabled());
            hud.repaint_bar(window);
            let menu = hud.menu_window.get();
            if !menu.is_invalid() && hud.panel.borrow().menu.is_some() {
                hud.repaint_menu(menu);
            }
            let tooltip = hud.tooltip.get();
            if !tooltip.is_invalid() {
                hud.tooltip_native_border
                    .set(prefer_rounded_corners(tooltip, palette.border));
                let _ = unsafe { InvalidateRect(Some(tooltip), None, false) };
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wp.0 & 0xffff) as u32;
            hud.on_dpi_changed(window, new_dpi.max(96));
            LRESULT(0)
        }
        WM_TIMER => {
            hud.check_menu_dismiss(window);
            hud.update(window);
            LRESULT(0)
        }
        WM_DRAFT_CHANGED => {
            hud.shared.hud_dirty.store(false, Ordering::Release);
            hud.update(window);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = unsafe { BeginPaint(window, &mut ps) };
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            hud.clear_hover(window);
            let point = message_point(lp);
            if hud.panel.borrow().hover_at(point) != Some(HoverTarget::Button(Button::Pause)) {
                hud.hide_menu();
            }
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = panel.press_at(point);
            if !panel.start_scroll_drag(point)
                && !matches!(panel.hover_at(point), Some(HoverTarget::Button(_)))
                && let (Some((session, pinned_position)), Some(origin)) = (
                    panel.view.as_ref().map(|v| (v.session, v.pinned_position)),
                    panel.rect,
                )
            {
                let mut cursor = point;
                if unsafe { ClientToScreen(window, &mut cursor) }.as_bool() {
                    let w = (origin.right - origin.left).max(1) as f32;
                    let h = (origin.bottom - origin.top).max(1) as f32;
                    panel.size_anim = None;
                    panel.drag = Some(Drag {
                        session,
                        pinned_position,
                        origin,
                        grab_rx: ((cursor.x - origin.left) as f32 / w).clamp(0.0, 1.0),
                        grab_ry: ((cursor.y - origin.top) as f32 / h).clamp(0.0, 1.0),
                    });
                }
            }
            let capture = panel.interacting();
            drop(panel);
            if capture {
                unsafe { SetCapture(window) };
            }
            hud.repaint_bar(window);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            hud.hide_menu();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let point = message_point(lp);
            track_mouse_leave(window);
            hud.drag_to(window, point);
            if hud.panel.borrow_mut().drag_scroll_to(point.y) {
                hud.repaint_bar(window);
            }
            if wp.0 & 1 == 0 && !hud.panel.borrow().interacting() {
                hud.hover_at(window, point);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            hud.clear_hover(window);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            hud.hide_menu();
            hud.clear_hover(window);
            if hud.panel.borrow_mut().wheel(((wp.0 >> 16) as i16) as i32) {
                hud.repaint_bar(window);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            hud.end_drag();
            let mut panel = hud.panel.borrow_mut();
            panel.pressed = None;
            panel.scroll_drag = None;
            drop(panel);
            hud.repaint_bar(window);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            hud.drag_to(window, message_point(lp));
            hud.end_drag();
            let mut panel = hud.panel.borrow_mut();
            panel.drag_scroll_to(message_point(lp).y);
            panel.scroll_drag = None;
            let pressed = panel.pressed.take();
            let current = panel.press_at(message_point(lp));
            let position = panel.rect.map(|r| (r.left, r.top));
            drop(panel);
            release_capture(window);
            if let Some((generation, button, mode)) =
                pressed.filter(|pressed| Some(*pressed) == current)
            {
                match button {
                    Button::Think => hud.shared.toggle_think(generation),
                    Button::Mode => hud.shared.toggle_mode(generation),
                    Button::Pin => {
                        if let Some(position) = position {
                            hud.shared.toggle_pin(generation, position);
                        }
                    }
                    Button::Pause => hud.toggle_menu(window),
                    Button::Close => hud.shared.dismiss(generation),
                    Button::Send | Button::SendSelection | Button::SendAll | Button::Copy => {
                        hud.shared.press_send(generation, button, mode);
                    }
                }
            }
            hud.update(window);
            hud.hover_at(window, message_point(lp));
            LRESULT(0)
        }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => {
            hud.hide_menu();
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(window) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(window), TIMER_ID) };
            hud.timer_mode.set(TimerMode::Stopped);
            hud.render_cache.borrow_mut().bar_surface.clear();
            hud.render_cache.borrow_mut().menu_surface.clear();
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wp, lp) },
    }
}

fn track_mouse_leave(window: HWND) {
    let _ = unsafe {
        TrackMouseEvent(&mut TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: window,
            ..Default::default()
        })
    };
}

fn message_point(lp: LPARAM) -> POINT {
    POINT {
        x: i32::from(lp.0 as i16),
        y: i32::from((lp.0 >> 16) as i16),
    }
}

impl Hud {
    pub(super) fn new(shared: Arc<Shared>) -> Self {
        let initial_palette = ThemePalette::for_shared(&shared);
        Self {
            shared,
            panel: Default::default(),
            window_weasel_fallback: Default::default(),
            palette: Cell::new(initial_palette),
            native_border: Default::default(),
            tooltip_native_border: Default::default(),
            tooltip: Default::default(),
            menu_window: Default::default(),
            tip: Default::default(),
            render_cache: Default::default(),
            timer_mode: Cell::new(TimerMode::Stopped),
            animations_enabled: Cell::new(client_area_animations_enabled()),
            last_pulse_paint: Cell::new(None),
            fade_anim: Cell::new(None),
            alpha: Cell::new(0),
            fading_out: Cell::new(false),
        }
    }

    pub(super) fn desired_timer_mode(&self) -> TimerMode {
        if self.fading_out.get() || self.fade_anim.get().is_some() {
            return TimerMode::Active;
        }
        let panel = self.panel.borrow();
        if panel.rect.is_none() {
            return TimerMode::Stopped;
        }
        let streaming_or_busy = panel.view.as_ref().is_some_and(|v| {
            matches!(
                v.status_kind,
                StatusKind::Loading
                    | StatusKind::Thinking
                    | StatusKind::Waking
                    | StatusKind::Busy
                    | StatusKind::Streaming
                    | StatusKind::Sending
                    | StatusKind::Paused
            )
        });
        let tooltip_pending = panel.hover_since.is_some() && self.tip.borrow().is_none();
        if panel.is_animating() || streaming_or_busy || panel.menu.is_some() || tooltip_pending {
            TimerMode::Active
        } else {
            TimerMode::Idle
        }
    }

    fn sync_timer(&self, window: HWND) {
        if window.is_invalid() {
            return;
        }
        let desired = self.desired_timer_mode();
        if desired == self.timer_mode.get() {
            return;
        }
        match desired {
            TimerMode::Stopped => {
                let _ = unsafe { KillTimer(Some(window), TIMER_ID) };
            }
            TimerMode::Idle => {
                let _ = unsafe { SetTimer(Some(window), TIMER_ID, TICK_IDLE_MS, None) };
            }
            TimerMode::Active => {
                let _ = unsafe { SetTimer(Some(window), TIMER_ID, TICK_ACTIVE_MS, None) };
            }
        }
        self.timer_mode.set(desired);
    }

    fn on_dpi_changed(&self, window: HWND, new_dpi: u32) {
        let mut panel = self.panel.borrow_mut();
        if panel.rect.is_none() || panel.dpi == new_dpi {
            return;
        }
        let Some(view) = panel.view.clone() else {
            return;
        };
        let drag = panel.drag;
        let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
        let Some(work) = work_area(monitor) else {
            return;
        };
        let dc = unsafe { GetDC(Some(window)) };
        if dc.is_invalid() {
            return;
        }
        let mut cache = self.render_cache.borrow_mut();
        panel.measure_for_view(
            dc,
            &view,
            work.right - work.left,
            work.bottom - work.top,
            new_dpi,
            Some(&mut cache.fonts),
        );
        unsafe { ReleaseDC(Some(window), dc) };
        drop(cache);
        panel.dpi = new_dpi;
        panel.work = work;
        panel.max_width_px = work.right - work.left;
        panel.size_anim = None;
        let size = (panel.metrics.width, panel.metrics.height);
        if let Some(drag) = drag {
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
                let moved = drag_position(cursor, drag.grab_rx, drag.grab_ry, size, work);
                let weasel = panel.weasel_hwnd;
                panel.rect = Some(moved);
                drop(panel);
                let _ = position_window(window, moved, weasel, false);
                self.repaint_bar(window);
                return;
            }
        }
        drop(panel);
        self.update(window);
    }

    fn drag_to(&self, window: HWND, mut cursor: POINT) {
        let Some(drag) = self.panel.borrow().drag else {
            return;
        };
        if !unsafe { ClientToScreen(window, &mut cursor) }.as_bool() {
            return;
        }
        let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
        let Some(work) = work_area(monitor) else {
            return;
        };
        let new_dpi = monitor_dpi(window, monitor);
        let mut panel = self.panel.borrow_mut();
        let Some(current) = panel.rect else {
            return;
        };
        let dpi_changed = panel.dpi != new_dpi;
        if dpi_changed && let Some(view) = panel.view.clone() {
            let dc = unsafe { GetDC(Some(window)) };
            if !dc.is_invalid() {
                let mut cache = self.render_cache.borrow_mut();
                panel.measure_for_view(
                    dc,
                    &view,
                    work.right - work.left,
                    work.bottom - work.top,
                    new_dpi,
                    Some(&mut cache.fonts),
                );
                unsafe { ReleaseDC(Some(window), dc) };
                panel.dpi = new_dpi;
                panel.work = work;
                panel.max_width_px = work.right - work.left;
                panel.size_anim = None;
            }
        }
        let size = if dpi_changed {
            (panel.metrics.width, panel.metrics.height)
        } else {
            (current.right - current.left, current.bottom - current.top)
        };
        let weasel = panel.weasel_hwnd;
        let moved = drag_position(cursor, drag.grab_rx, drag.grab_ry, size, work);
        drop(panel);
        if (current != moved || dpi_changed)
            && position_window(window, moved, weasel, false).is_ok()
        {
            self.panel.borrow_mut().rect = Some(moved);
            if dpi_changed {
                self.repaint_bar(window);
            }
        }
    }

    fn end_drag(&self) {
        let mut panel = self.panel.borrow_mut();
        if let Some(drag) = panel.drag.take()
            && let Some(rect) = panel.rect
            && (rect.left, rect.top) != (drag.origin.left, drag.origin.top)
        {
            self.shared.finish_drag(drag, (rect.left, rect.top));
        }
    }

    pub(super) fn update(&self, window: HWND) {
        self.update_view(window, self.shared.view());
    }

    pub(super) fn update_view(&self, window: HWND, view: Option<View>) {
        let Some(view) = view else {
            self.hide(window);
            return;
        };
        let mut panel = self.panel.borrow_mut();
        if let Some(drag) = panel.drag
            && (view.session != drag.session || view.pinned_position != drag.pinned_position)
        {
            panel.drag = None;
        }
        let old_work = panel.work;
        let old_primary_width = panel.primary_extra_dip;
        let animations_enabled = self.animations_enabled.get();
        let mut weasel_fallback = self.window_weasel_fallback.borrow_mut();
        let mut cache = self.render_cache.borrow_mut();
        let Some((bounds, dpi, weasel)) = place_window(
            window,
            &view,
            &mut panel,
            &mut weasel_fallback,
            &mut cache.fonts,
            animations_enabled,
        ) else {
            drop(cache);
            drop(weasel_fallback);
            drop(panel);
            self.hide(window);
            return;
        };
        drop(cache);
        drop(weasel_fallback);
        let was_fading_out = self.fading_out.replace(false);
        let was_hidden = panel.rect.is_none();
        let prev_alpha = self.alpha.get();
        if was_hidden || was_fading_out {
            let start_alpha = if was_fading_out {
                prev_alpha
            } else {
                prev_alpha.max(FADE_IN_START_ALPHA)
            };
            if let Some(anim) = FadeAnim::fade_in(start_alpha, Instant::now(), animations_enabled) {
                self.fade_anim.set(Some(anim));
                self.alpha.set(anim.start_alpha());
            } else {
                self.fade_anim.set(None);
                self.alpha.set(255);
            }
        } else if let Some(anim) = self.fade_anim.get() {
            let (next_alpha, finished) = anim.sample(Instant::now());
            self.alpha.set(next_alpha);
            if finished {
                self.fade_anim.set(None);
                self.alpha.set(255);
            }
        }
        let alpha_changed = self.alpha.get() != prev_alpha;
        let moved = panel.rect != Some(bounds);
        let show = was_hidden;
        let reorder = weasel.is_some() && panel.weasel_hwnd != weasel;
        let primary_changed = old_primary_width != panel.primary_extra_dip
            || panel
                .view
                .as_ref()
                .is_some_and(|old| old.main_button != view.main_button);
        let pulsing = matches!(view.status_kind, StatusKind::Thinking | StatusKind::Waking)
            && animations_enabled;
        let other_dirty =
            panel.view.as_ref() != Some(&view) || primary_changed || moved || panel.dpi != dpi;
        let pulse_due = pulsing
            && self
                .last_pulse_paint
                .get()
                .is_none_or(|at| at.elapsed() >= Duration::from_millis(90));
        let repaint = other_dirty || pulse_due;
        if pulsing && repaint {
            self.last_pulse_paint.set(Some(Instant::now()));
        } else if !pulsing {
            self.last_pulse_paint.set(None);
        }
        let close_menu = panel
            .menu
            .is_some_and(|menu| menu.generation != view.generation);
        let reposition_menu = panel.menu.is_some()
            && (moved || panel.dpi != dpi || old_work != panel.work || panel.weasel_hwnd != weasel);
        panel.sync_scroll(view.generation);
        panel.sync_thinking_pulse(&view, Instant::now());
        panel.view = Some(view);
        panel.rect = Some(bounds);
        panel.weasel_hwnd = weasel;
        panel.dpi = dpi;
        let capture = panel.interacting();
        drop(panel);
        if close_menu {
            self.hide_menu();
        }
        if !capture {
            release_capture(window);
        }
        if repaint {
            self.repaint_bar(window);
        } else if alpha_changed {
            self.commit_cached_bar_alpha(window, bounds);
        }
        // commit_layered already moved/resized via UpdateLayeredWindow when repaint && moved.
        if (show || reorder || (!repaint && moved))
            && position_window(window, bounds, weasel, show).is_err()
        {
            self.finish_hide(window);
            return;
        }
        if reposition_menu && !close_menu {
            self.show_menu(window);
        }
        if (moved || primary_changed) && self.panel.borrow().hovered.is_some() {
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&mut cursor) }.is_ok()
                && unsafe { ScreenToClient(window, &mut cursor) }.as_bool()
            {
                self.hover_at(window, cursor);
            }
        }
        self.update_tooltip();
        self.sync_timer(window);
    }

    fn repaint_bar(&self, window: HWND) {
        let panel = self.panel.borrow();
        let (Some(bounds), Some(layout)) = (panel.rect, panel.layout()) else {
            return;
        };
        let (w, h) = (layout.bounds.right, layout.bounds.bottom);
        let dpi = panel.dpi.max(96);
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return;
        }
        let mut cache = self.render_cache.borrow_mut();
        let RenderCache {
            bar_surface, fonts, ..
        } = &mut *cache;
        if let Some(surface) = bar_surface.acquire(screen, w, h, dpi) {
            panel.paint_with_cache(
                surface,
                &layout,
                self.palette.get(),
                Some(fonts),
                Instant::now(),
                self.animations_enabled.get(),
            );
            let _ = unsafe { GdiFlush() };
            surface.commit_layered_alpha(
                window,
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
                self.alpha.get(),
            );
        }
        unsafe { ReleaseDC(None, screen) };
    }

    fn commit_cached_bar_alpha(&self, window: HWND, bounds: RECT) {
        let cache = self.render_cache.borrow();
        if let Some(surface) = cache.bar_surface.current() {
            surface.commit_layered_alpha(
                window,
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
                self.alpha.get(),
            );
        }
    }

    fn hide(&self, window: HWND) {
        if self.fading_out.get() {
            self.advance_fade_out(window);
            return;
        }
        let has_surface = self.render_cache.borrow().bar_surface.current().is_some();
        let can_fade = self.animations_enabled.get()
            && has_surface
            && self.panel.borrow().rect.is_some()
            && self.alpha.get() > 0
            && unsafe { IsWindowVisible(window) }.as_bool();
        if can_fade {
            self.hide_menu();
            self.hide_tooltip();
            release_capture(window);
            {
                let mut panel = self.panel.borrow_mut();
                panel.view = None;
                panel.pressed = None;
                panel.drag = None;
                panel.scroll_drag = None;
                panel.hovered = None;
                panel.hover_since = None;
            }
            if let Some(anim) = FadeAnim::fade_out(self.alpha.get(), Instant::now(), true) {
                self.fading_out.set(true);
                self.fade_anim.set(Some(anim));
                self.sync_timer(window);
                return;
            }
        }
        self.finish_hide(window);
    }

    fn advance_fade_out(&self, window: HWND) {
        let Some(anim) = self.fade_anim.get() else {
            self.finish_hide(window);
            return;
        };
        let bounds = self.panel.borrow().rect;
        let Some(bounds) = bounds else {
            self.finish_hide(window);
            return;
        };
        let (next_alpha, finished) = anim.sample(Instant::now());
        self.alpha.set(next_alpha);
        let has_surface = self.render_cache.borrow().bar_surface.current().is_some();
        if !has_surface || finished || next_alpha == 0 {
            self.finish_hide(window);
            return;
        }
        self.commit_cached_bar_alpha(window, bounds);
        self.sync_timer(window);
    }

    fn finish_hide(&self, window: HWND) {
        if self.reset_panel(window) || unsafe { IsWindowVisible(window) }.as_bool() {
            let _ = unsafe { ShowWindow(window, SW_HIDE) };
        }
        self.sync_timer(window);
    }

    fn reset_panel(&self, window: HWND) -> bool {
        self.hide_menu();
        self.fade_anim.set(None);
        self.fading_out.set(false);
        self.alpha.set(0);
        let visible = self.panel.take().rect.is_some();
        self.hide_tooltip();
        self.render_cache.borrow_mut().bar_surface.clear();
        if visible {
            release_capture(window);
        }
        self.sync_timer(window);
        visible
    }

    fn hover_at(&self, window: HWND, point: POINT) {
        let mut panel = self.panel.borrow_mut();
        let target = panel.hover_at(point);
        if panel.hovered != target {
            panel.hovered = target;
            panel.hover_since = target
                .filter(|t| *t != HoverTarget::Scrollbar)
                .map(|_| Instant::now());
            drop(panel);
            self.repaint_bar(window);
            self.hide_tooltip();
            self.sync_timer(window);
        }
    }

    fn clear_hover(&self, window: HWND) {
        let mut panel = self.panel.borrow_mut();
        panel.hover_since = None;
        if panel.hovered.take().is_some() {
            drop(panel);
            self.repaint_bar(window);
        } else {
            drop(panel);
        }
        self.hide_tooltip();
        self.sync_timer(window);
    }

    pub(super) fn toggle_menu(&self, bar: HWND) {
        if self.panel.borrow().menu.is_some() {
            self.hide_menu();
        } else {
            self.show_menu(bar);
        }
    }

    fn show_menu(&self, bar: HWND) {
        let window = self.menu_window.get();
        let mut panel = self.panel.borrow_mut();
        let mut cache = self.render_cache.borrow_mut();
        let Some(menu) = PauseMenu::at_button(bar, &panel, &mut cache.fonts) else {
            return;
        };
        drop(cache);
        let bounds = menu.bounds;
        let weasel = panel.weasel_hwnd;
        panel.menu = Some(menu);
        drop(panel);
        self.hide_tooltip();
        self.repaint_menu(window);
        if position_window(window, bounds, weasel, true).is_err() {
            self.hide_menu();
        } else {
            self.repaint_bar(bar);
            self.sync_timer(bar);
        }
    }

    pub(super) fn hide_menu(&self) {
        let menu = self.panel.borrow_mut().menu.take();
        if let Some(menu) = menu {
            let popup = self.menu_window.get();
            release_capture(popup);
            let _ = unsafe { ShowWindow(popup, SW_HIDE) };
            self.render_cache.borrow_mut().menu_surface.clear();
            self.repaint_bar(menu.bar);
            self.sync_timer(menu.bar);
        }
    }

    fn repaint_menu(&self, window: HWND) {
        let Some(menu) = self.panel.borrow().menu else {
            return;
        };
        let w = menu.bounds.right - menu.bounds.left;
        let h = menu.bounds.bottom - menu.bounds.top;
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return;
        }
        let mut cache = self.render_cache.borrow_mut();
        let RenderCache {
            menu_surface,
            fonts,
            ..
        } = &mut *cache;
        if let Some(surface) = menu_surface.acquire(screen, w, h, menu.dpi.max(96)) {
            menu.paint_with_fonts(surface, self.palette.get(), Some(fonts));
            let _ = unsafe { GdiFlush() };
            surface.commit_layered(
                window,
                POINT {
                    x: menu.bounds.left,
                    y: menu.bounds.top,
                },
            );
        }
        unsafe { ReleaseDC(None, screen) };
    }

    fn check_menu_dismiss(&self, _bar: HWND) {
        if self.panel.borrow().menu.is_none() {
            return;
        }
        let esc_down = unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) } < 0;
        let l_down = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0;
        let r_down = unsafe { GetAsyncKeyState(i32::from(VK_RBUTTON.0)) } < 0;
        let dismiss = {
            let mut panel = self.panel.borrow_mut();
            let bar_rect = panel.rect;
            let Some(menu) = &mut panel.menu else {
                return;
            };
            let esc_pressed = esc_down && !menu.esc_was_down;
            let click_pressed =
                (l_down && !menu.lbutton_was_down) || (r_down && !menu.rbutton_was_down);
            menu.esc_was_down = esc_down;
            menu.lbutton_was_down = l_down;
            menu.rbutton_was_down = r_down;
            if esc_pressed {
                true
            } else if click_pressed {
                let mut cursor = POINT::default();
                unsafe { GetCursorPos(&mut cursor) }.is_ok()
                    && !unsafe { PtInRect(&menu.bounds, cursor) }.as_bool()
                    && !bar_rect.is_some_and(|r| unsafe { PtInRect(&r, cursor) }.as_bool())
            } else {
                false
            }
        };
        if dismiss {
            self.hide_menu();
        }
    }

    fn hover_menu(&self, window: HWND, point: Option<POINT>) {
        let changed = if let Some(menu) = &mut self.panel.borrow_mut().menu {
            let hovered = point.and_then(|p| menu.hit(p));
            if menu.hovered != hovered {
                menu.hovered = hovered;
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.repaint_menu(window);
        }
    }

    fn hide_tooltip(&self) {
        if self.tip.borrow_mut().take().is_some() {
            let _ = unsafe { ShowWindow(self.tooltip.get(), SW_HIDE) };
        }
    }

    pub(super) fn update_tooltip(&self) {
        let panel = self.panel.borrow();
        let (Some(target), Some(since), Some(view), Some(bar), Some(layout)) = (
            panel.hovered,
            panel.hover_since,
            &panel.view,
            panel.rect,
            panel.layout(),
        ) else {
            self.hide_tooltip();
            return;
        };
        if panel.interacting() || panel.menu.is_some() {
            self.hide_tooltip();
            return;
        }
        let previous = self.tip.borrow();
        if previous.is_none() && since.elapsed() < TOOLTIP_DELAY {
            return;
        }
        let text = tooltip_for(view, target);
        let area = layout.target_rect(target);
        let dpi = panel.dpi;
        let work = panel.work;
        let weasel = panel.weasel_hwnd;
        let window = self.tooltip.get();
        let pad_x = scaled(8, dpi);
        let pad_y = scaled(5, dpi);
        let size = if let Some(tip) = previous
            .as_ref()
            .filter(|tip| tip.text == text && tip.dpi == dpi && tip.work == work)
        {
            (
                tip.bounds.right - tip.bounds.left,
                tip.bounds.bottom - tip.bounds.top,
            )
        } else {
            let dc = unsafe { GetDC(Some(window)) };
            if dc.is_invalid() {
                return;
            }
            let mut cache = self.render_cache.borrow_mut();
            let font = cache.fonts.select(dc, 12, dpi);
            let mut extent = rect(0, 0, (work.right - work.left - 2 * pad_x).max(1), 0);
            draw_text(dc, &text, &mut extent, DT_WORDBREAK | DT_CALCRECT);
            drop(font);
            drop(cache);
            unsafe { ReleaseDC(Some(window), dc) };
            (extent.right + 2 * pad_x, extent.bottom + 2 * pad_y)
        };
        let gap = scaled(4, dpi);
        let above = bar.top - gap - size.1;
        let bounds = clamp_position(
            (
                bar.left + (area.left + area.right - size.0) / 2,
                if above >= work.top {
                    above
                } else {
                    bar.bottom + gap
                },
            ),
            size,
            work,
        );
        let tip = Tip {
            text,
            bounds,
            dpi,
            work,
            weasel,
        };
        if previous.as_ref() == Some(&tip) {
            return;
        }
        drop(previous);
        drop(panel);
        *self.tip.borrow_mut() = Some(tip);
        if position_window(window, bounds, weasel, true).is_err() {
            self.hide_tooltip();
        } else {
            let _ = unsafe { InvalidateRect(Some(window), None, false) };
        }
    }
}

// Optional Windows 11 decoration. Older DWM versions may reject the attribute.
fn prefer_rounded_corners(window: HWND, border: COLORREF) -> bool {
    let corner = DWMWCP_ROUND.0 as u32;
    unsafe {
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of::<u32>() as u32,
        );
        DwmSetWindowAttribute(
            window,
            DWMWA_BORDER_COLOR,
            (&raw const border.0).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
    }
}

pub(crate) fn position_window(
    window: HWND,
    bounds: RECT,
    weasel: Option<HWND>,
    show: bool,
) -> windows::core::Result<()> {
    let position = |after: Option<HWND>| {
        let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        if after.is_none() {
            flags |= SWP_NOZORDER;
        }
        if show {
            flags |= SWP_SHOWWINDOW;
        }
        unsafe {
            SetWindowPos(
                window,
                after,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                flags,
            )
        }
    };
    if let Some(candidate) = weasel
        && unsafe { IsWindowVisible(candidate) }.as_bool()
        && position(Some(candidate)).is_ok()
        && (!show || unsafe { IsWindowVisible(window) }.as_bool())
    {
        return Ok(());
    }
    position(show.then_some(HWND_TOPMOST))
}

pub(super) fn release_capture(window: HWND) {
    if unsafe { GetCapture() } == window {
        let _ = unsafe { ReleaseCapture() };
    }
}

#[derive(PartialEq)]
pub(super) struct Tip {
    pub text: String,
    pub bounds: RECT,
    pub dpi: u32,
    pub work: RECT,
    pub weasel: Option<HWND>,
}

pub(super) unsafe extern "system" fn tooltip_proc(
    window: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    let hud = unsafe { window_hud(window, msg, lp) };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_CREATE | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            if let Some(hud) = unsafe { hud.as_ref() } {
                let palette = ThemePalette::for_shared(&hud.shared);
                hud.palette.set(palette);
                hud.tooltip_native_border
                    .set(prefer_rounded_corners(window, palette.border));
                let _ = unsafe { InvalidateRect(Some(window), None, false) };
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut ps) };
            if let Some(hud) = unsafe { hud.as_ref() }
                && let Some(tip) = hud.tip.borrow().as_ref()
            {
                let mut area = RECT::default();
                let _ = unsafe { GetClientRect(window, &mut area) };
                let palette = hud.palette.get();
                fill(dc, area, palette.surface, false);
                if palette.high_contrast || !hud.tooltip_native_border.get() {
                    fill(dc, area, palette.border, true);
                }
                let pad_x = scaled(8, tip.dpi);
                let pad_y = scaled(5, tip.dpi);
                let mut cache = hud.render_cache.borrow_mut();
                let _font = cache.fonts.select(dc, 12, tip.dpi);
                unsafe {
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, palette.text_primary);
                }
                let mut body = rect(pad_x, pad_y, area.right - pad_x, area.bottom - pad_y);
                draw_text(dc, &tip.text, &mut body, DT_WORDBREAK);
            }
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wp, lp) },
    }
}

pub(super) const MENU_ITEMS: [(PauseOption, &str); 3] = [
    (PauseOption::ThisDialog, "当前对话框暂停翻译"),
    (PauseOption::UntilRestart, "暂停至下次重新打开"),
    (PauseOption::Permanent, "永久停用实时翻译"),
];
pub(super) const MENU_PAD: i32 = 10;
pub(super) const MENU_ROW: i32 = 30;

#[derive(Clone, Copy)]
pub(super) struct PauseMenu {
    pub bar: HWND,
    pub generation: u64,
    pub bounds: RECT,
    pub dpi: u32,
    pub hovered: Option<PauseOption>,
    pub pressed: Option<PauseOption>,
    esc_was_down: bool,
    lbutton_was_down: bool,
    rbutton_was_down: bool,
}

impl PauseMenu {
    pub(super) fn at_button(bar: HWND, panel: &Panel, fonts: &mut FontCache) -> Option<Self> {
        let generation = panel.view.as_ref()?.generation;
        let card = panel.rect?;
        let button = panel.layout()?.pause;
        let dpi = panel.dpi.max(96);
        let pad = scaled(MENU_PAD, dpi);
        let max_label_w = {
            let dc = unsafe { GetDC(Some(bar)) };
            if dc.is_invalid() {
                0
            } else {
                let _font = fonts.select(dc, 13, dpi);
                let max_w = MENU_ITEMS
                    .iter()
                    .map(|(_, label)| text_width(dc, label))
                    .max()
                    .unwrap_or(0);
                drop(_font);
                unsafe { ReleaseDC(Some(bar), dc) };
                max_w
            }
        };
        let work_w = (panel.work.right - panel.work.left).max(1);
        let width = (max_label_w + 4 * pad).max(scaled(166, dpi)).min(work_w);
        let height = 2 * pad + MENU_ITEMS.len() as i32 * scaled(MENU_ROW, dpi);
        let above = card.top - height;
        let y = if above >= panel.work.top {
            above
        } else {
            card.bottom
        };
        let bounds = clamp_position(
            (card.left + button.right - width, y),
            (width, height),
            panel.work,
        );
        Some(Self {
            bar,
            generation,
            bounds,
            dpi,
            hovered: None,
            pressed: None,
            esc_was_down: unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) } < 0,
            lbutton_was_down: unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0,
            rbutton_was_down: unsafe { GetAsyncKeyState(i32::from(VK_RBUTTON.0)) } < 0,
        })
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = (PauseOption, &'static str, RECT)> + '_ {
        let pad = scaled(MENU_PAD, self.dpi);
        let height = scaled(MENU_ROW, self.dpi);
        let right = self.bounds.right - self.bounds.left - pad;
        MENU_ITEMS
            .into_iter()
            .enumerate()
            .map(move |(i, (option, label))| {
                let top = pad + i as i32 * height;
                (option, label, rect(pad, top, right, top + height))
            })
    }

    pub(super) fn hit(&self, point: POINT) -> Option<PauseOption> {
        self.rows()
            .find(|(_, _, row)| unsafe { PtInRect(row, point) }.as_bool())
            .map(|(option, _, _)| option)
    }

    #[cfg(test)]
    pub(super) fn paint(&self, surface: &mut DibSurface, palette: ThemePalette) {
        self.paint_with_fonts(surface, palette, None);
    }

    pub(super) fn paint_with_fonts(
        &self,
        surface: &mut DibSurface,
        palette: ThemePalette,
        fonts: Option<&mut FontCache>,
    ) {
        let area = rect(0, 0, surface.width, surface.height);
        let pad = scaled(MENU_PAD, self.dpi);
        surface.pixels_mut().fill(bgra(palette.surface));
        for (option, _, row) in self.rows() {
            if self.hovered == Some(option) || self.pressed == Some(option) {
                let bg = if option == PauseOption::Permanent {
                    palette.close_hover_bg
                } else if self.pressed == Some(option) {
                    palette.active_tint_hover
                } else {
                    palette.active_tint_bg
                };
                surface.aa_round_rect(row, scaled(6, self.dpi) as f32, Some(bg), None);
            }
        }
        {
            let _font = select_font(surface.dc, 13, self.dpi, fonts);
            unsafe { SetBkMode(surface.dc, TRANSPARENT) };
            for (option, label, mut row) in self.rows() {
                let fg = if self.hovered == Some(option) || self.pressed == Some(option) {
                    if option == PauseOption::Permanent {
                        palette.close_hover_fg
                    } else {
                        palette.active_tint_fg
                    }
                } else {
                    palette.text_primary
                };
                unsafe { SetTextColor(surface.dc, fg) };
                row.left += pad;
                row.right = (row.right - pad).max(row.left);
                draw_text(
                    surface.dc,
                    label,
                    &mut row,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                );
            }
        }
        let _ = unsafe { GdiFlush() };
        for pixel in surface.pixels_mut() {
            *pixel |= 0xff00_0000;
        }
        let border_px = if palette.high_contrast {
            1.0
        } else {
            (self.dpi as f32 / 96.0).round().max(1.0)
        };
        surface.apply_capsule_mask(area, scaled(10, self.dpi) as f32, border_px, palette.border);
    }
}

pub(super) unsafe extern "system" fn menu_proc(
    window: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    let Some(hud) = (unsafe { window_hud(window, msg, lp).as_ref() }) else {
        return unsafe { DefWindowProcW(window, msg, wp, lp) };
    };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_CREATE | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            let palette = ThemePalette::for_shared(&hud.shared);
            hud.palette.set(palette);
            if hud.panel.borrow().menu.is_some() {
                hud.repaint_menu(window);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = unsafe { BeginPaint(window, &mut ps) };
            let _ = unsafe { EndPaint(window, &ps) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            track_mouse_leave(window);
            hud.hover_menu(window, Some(message_point(lp)));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            hud.hover_menu(window, None);
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_RBUTTONDOWN => {
            hud.hide_menu();
            LRESULT(0)
        }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => {
            hud.hide_menu();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let point = message_point(lp);
            let hit = {
                let mut panel = hud.panel.borrow_mut();
                if let Some(menu) = &mut panel.menu {
                    let hit = menu.hit(point);
                    menu.pressed = hit;
                    menu.hovered = hit;
                    hit
                } else {
                    None
                }
            };
            if hit.is_some() {
                unsafe { SetCapture(window) };
                hud.repaint_menu(window);
            } else {
                hud.hide_menu();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if let Some(menu) = &mut hud.panel.borrow_mut().menu {
                menu.pressed = None;
            }
            hud.repaint_menu(window);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let point = message_point(lp);
            let selected = {
                let mut panel = hud.panel.borrow_mut();
                if let Some(menu) = &mut panel.menu {
                    let pressed = menu.pressed.take();
                    let current = menu.hit(point);
                    pressed
                        .filter(|p| Some(*p) == current)
                        .map(|option| (menu.bar, menu.generation, option))
                } else {
                    None
                }
            };
            release_capture(window);
            if let Some((bar, generation, option)) = selected {
                hud.shared.pause_translation(generation, option);
                hud.hide_menu();
                hud.update(bar);
            } else {
                hud.repaint_menu(window);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wp, lp) },
    }
}
