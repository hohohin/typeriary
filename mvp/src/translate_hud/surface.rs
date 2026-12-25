use std::{collections::HashMap, f32::consts::TAU, mem::size_of, time::Instant};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, POINT, RECT, SIZE},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_GRAYTEXT, COLOR_HIGHLIGHT,
            COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateCompatibleDC,
            CreateDIBSection, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
            DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_END_ELLIPSIS, DT_NOPREFIX,
            DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_NORMAL, FillRect,
            FrameRect, GdiFlush, GetSysColor, GetTextMetricsW, HBITMAP, HBRUSH, HDC, HFONT,
            HGDIOBJ, IntersectClipRect, OUT_DEFAULT_PRECIS, PtInRect, RestoreDC, SaveDC,
            SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
        },
        UI::WindowsAndMessaging::{
            SPI_GETHIGHCONTRAST, SystemParametersInfoW, ULW_ALPHA, UpdateLayeredWindow, WHEEL_DELTA,
        },
    },
    core::w,
};

use crate::config::TranslateEnterMode;

use super::{
    ACTION_ROW_HEIGHT, BODY_FLAGS, DIVIDER_GAP, FADE_H, ICON_GAP, ICON_SIZE, MAX_CARD_HEIGHT,
    MAX_CARD_WIDTH, MIN_CARD_HEIGHT, MIN_CARD_WIDTH, PAD_X, PAD_Y, POD_MARGIN, POD_PAD,
    PRIMARY_GAP, RESIZE_ANIM_MS, SCROLLBAR_W, STATUS_DOT, STATUS_GAP, STATUS_W,
    THINK_PULSE_PERIOD_MS, TOOL_COUNT, ease_out_cubic, mul_div,
    placement::union_rect,
    rect, scaled,
    state::{BUTTONS, Button, Drag, HoverTarget, Shared, StatusKind, View},
    unscaled,
    window::PauseMenu,
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct CardMetrics {
    pub width: i32,
    pub height: i32,
    pub content_height: i32,
    pub visible_body_height: i32,
    pub line_height: i32,
    pub scrollable: bool,
    pub stacked: bool,
    pub label_width: i32,
}

pub(super) struct Layout {
    pub bounds: RECT,
    pub status: RECT,
    pub divider: RECT,
    pub body: RECT,
    pub scrollbar: Option<RECT>,
    pub scrollbar_thumb: Option<RECT>,
    pub toolbar_pod: RECT,
    pub think: RECT,
    pub send: RECT,
    pub send_all: RECT,
    pub mode: RECT,
    pub pin: RECT,
    pub pause: RECT,
    pub close: RECT,
}

impl Layout {
    pub(super) fn target_rect(&self, target: HoverTarget) -> RECT {
        match target {
            HoverTarget::Status => self.status,
            HoverTarget::Scrollbar => self.scrollbar_thumb.unwrap_or_default(),
            HoverTarget::Button(Button::Think) => self.think,
            HoverTarget::Button(Button::Send | Button::SendSelection | Button::Copy) => self.send,
            HoverTarget::Button(Button::SendAll) => self.send_all,
            HoverTarget::Button(Button::Mode) => self.mode,
            HoverTarget::Button(Button::Pin) => self.pin,
            HoverTarget::Button(Button::Pause) => self.pause,
            HoverTarget::Button(Button::Close) => self.close,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScrollDrag {
    pub offset: i32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SizeAnim {
    pub start: Instant,
    pub from_w: i32,
    pub from_h: i32,
    pub to_w: i32,
    pub to_h: i32,
}

impl SizeAnim {
    pub(super) fn current(&self, now: Instant) -> ((i32, i32), bool) {
        let elapsed = now.saturating_duration_since(self.start).as_secs_f32() * 1000.0;
        if elapsed >= RESIZE_ANIM_MS {
            return ((self.to_w, self.to_h), true);
        }
        let eased = ease_out_cubic(elapsed / RESIZE_ANIM_MS);
        let w = self.from_w + ((self.to_w - self.from_w) as f32 * eased).round() as i32;
        let h = self.from_h + ((self.to_h - self.from_h) as f32 * eased).round() as i32;
        ((w.max(1), h.max(1)), false)
    }
}

#[derive(Default)]
pub(super) struct Panel {
    pub drag: Option<Drag>,
    pub metrics: CardMetrics,
    pub max_width_px: i32,
    pub work: RECT,
    pub scroll_y: i32,
    pub wheel_accum: i32,
    pub scroll_drag: Option<ScrollDrag>,
    pub hovered: Option<HoverTarget>,
    pub hover_since: Option<Instant>,
    pub weasel_hwnd: Option<HWND>,
    pub primary_extra_dip: Option<i32>,
    pub primary_resize: Option<(Instant, i32)>,
    pub size_anim: Option<SizeAnim>,
    pub stable_generation: u64,
    pub stable_min_width_dip: i32,
    pub stable_stacked: bool,
    pub thinking_since: Option<Instant>,
    pub view: Option<View>,
    pub rect: Option<RECT>,
    pub dpi: u32,
    pub pressed: Option<(u64, Button, TranslateEnterMode)>,
    pub menu: Option<PauseMenu>,
}

impl Panel {
    pub(super) fn is_animating(&self) -> bool {
        self.primary_resize.is_some() || self.size_anim.is_some()
    }

    pub(super) fn resize_primary_with_motion(
        &mut self,
        view: &View,
        now: Instant,
        animations_enabled: bool,
    ) -> bool {
        let target = if view.split_send() { ICON_SIZE } else { 0 };
        if self.view.is_none() {
            self.primary_extra_dip = Some(target);
            self.primary_resize = None;
            return true;
        }
        let previous = self.primary_extra_dip.unwrap_or(target);
        if self
            .view
            .as_ref()
            .is_some_and(|old| old.split_send() != view.split_send())
        {
            self.primary_resize = animations_enabled.then_some((now, previous));
        }
        let next = if let Some((start, from)) = self.primary_resize {
            let elapsed = now.saturating_duration_since(start).as_secs_f32() * 1000.0;
            if elapsed >= RESIZE_ANIM_MS {
                self.primary_resize = None;
                target
            } else {
                let eased = ease_out_cubic(elapsed / RESIZE_ANIM_MS);
                from + ((target - from) as f32 * eased).round() as i32
            }
        } else {
            target
        };
        self.primary_extra_dip = Some(next);
        next != previous
    }

    pub(super) fn step_size_animation(
        &mut self,
        now: Instant,
        dpi: u32,
        animations_enabled: bool,
    ) -> (i32, i32) {
        let target = (self.metrics.width, self.metrics.height);
        let Some(current_rect) = self.rect else {
            self.size_anim = None;
            return target;
        };
        if !animations_enabled || self.drag.is_some() || self.dpi != dpi {
            self.size_anim = None;
            return target;
        }
        let (cur_w, cur_h) = if let Some(anim) = self.size_anim {
            let (size, done) = anim.current(now);
            if done {
                self.size_anim = None;
            }
            size
        } else {
            (
                current_rect.right - current_rect.left,
                current_rect.bottom - current_rect.top,
            )
        };
        if let Some(anim) = self.size_anim {
            if (anim.to_w, anim.to_h) != target {
                self.size_anim = Some(SizeAnim {
                    start: now,
                    from_w: cur_w,
                    from_h: cur_h,
                    to_w: target.0,
                    to_h: target.1,
                });
            }
        } else if (cur_w, cur_h) != target {
            self.size_anim = Some(SizeAnim {
                start: now,
                from_w: cur_w,
                from_h: cur_h,
                to_w: target.0,
                to_h: target.1,
            });
        }
        if let Some(anim) = self.size_anim {
            let (size, done) = anim.current(now);
            if done {
                self.size_anim = None;
            }
            size
        } else {
            target
        }
    }

    pub(super) fn sync_thinking_pulse(&mut self, view: &View, now: Instant) {
        if view.status_kind == StatusKind::Thinking || view.status_kind == StatusKind::Waking {
            if self.thinking_since.is_none() {
                self.thinking_since = Some(now);
            }
        } else {
            self.thinking_since = None;
        }
    }

    pub(super) fn thinking_pulse_wave(&self, now: Instant, animations_enabled: bool) -> f32 {
        if !animations_enabled {
            return 0.4;
        }
        let Some(start) = self.thinking_since else {
            return 0.4;
        };
        let elapsed_ms = now.saturating_duration_since(start).as_secs_f32() * 1000.0;
        let phase = (elapsed_ms % THINK_PULSE_PERIOD_MS) / THINK_PULSE_PERIOD_MS;
        0.5 - 0.5 * (phase * TAU).cos()
    }

    pub(super) fn measure_for_view(
        &mut self,
        dc: HDC,
        view: &View,
        max_work_w: i32,
        max_work_h: i32,
        dpi: u32,
        fonts: Option<&mut FontCache>,
    ) {
        if self.view.is_none() || self.stable_generation != view.generation {
            self.stable_generation = view.generation;
            self.stable_min_width_dip = 0;
            self.stable_stacked = false;
        }
        let toolbar = self.toolbar_width(dpi, view.split_send());
        let (est_width_px, est_stacked) = estimate_initial_layout(view, max_work_w, dpi, toolbar);
        let floor_width_px = scaled(self.stable_min_width_dip, dpi).max(est_width_px);
        let force_stacked = self.stable_stacked || est_stacked;
        let metrics = measure_card_constrained(
            dc,
            view,
            &MeasureBounds {
                max_work_w,
                max_work_h,
                dpi,
                toolbar,
                min_width_px: floor_width_px,
                force_stacked,
            },
            fonts,
        );
        self.stable_min_width_dip = self.stable_min_width_dip.max(unscaled(metrics.width, dpi));
        self.stable_stacked |= metrics.stacked;
        self.metrics = metrics;
    }

    pub(super) fn toolbar_width(&self, dpi: u32, split_send: bool) -> i32 {
        let full = toolbar_width(dpi, split_send);
        self.primary_extra_dip
            .map_or(full, |extra| toolbar_width(dpi, false) + scaled(extra, dpi))
    }

    pub(super) fn press_at(&self, point: POINT) -> Option<(u64, Button, TranslateEnterMode)> {
        let view = self.view.as_ref()?;
        let HoverTarget::Button(button) = self.hover_at(point)? else {
            return None;
        };
        view.button_enabled(button)
            .then_some((view.generation, button, view.mode))
    }

    pub(super) fn interacting(&self) -> bool {
        self.drag.is_some() || self.pressed.is_some() || self.scroll_drag.is_some()
    }

    pub(super) fn sync_scroll(&mut self, generation: u64) {
        if self
            .view
            .as_ref()
            .is_none_or(|v| v.generation != generation)
        {
            self.scroll_y = 0;
            self.wheel_accum = 0;
            self.scroll_drag = None;
            self.pressed = None;
        } else {
            self.scroll_y = self.scroll_y.clamp(0, self.max_scroll());
            if !self.metrics.scrollable {
                self.scroll_drag = None;
            }
        }
    }

    pub(super) fn max_scroll(&self) -> i32 {
        if self.metrics.scrollable {
            (self.metrics.content_height - self.metrics.visible_body_height).max(0)
        } else {
            0
        }
    }

    pub(super) fn scroll_by(&mut self, dy: i32) -> bool {
        let next = self.scroll_y.saturating_add(dy).clamp(0, self.max_scroll());
        let changed = next != self.scroll_y;
        self.scroll_y = next;
        changed
    }

    pub(super) fn wheel(&mut self, delta: i32) -> bool {
        if self.max_scroll() == 0 || self.scroll_drag.is_some() {
            return false;
        }
        self.wheel_accum += delta * (2 * self.metrics.line_height).max(scaled(28, self.dpi));
        let pixels = self.wheel_accum / WHEEL_DELTA as i32;
        self.wheel_accum %= WHEEL_DELTA as i32;
        self.scroll_by(-pixels)
    }

    pub(super) fn start_scroll_drag(&mut self, point: POINT) -> bool {
        let Some(layout) = self.layout() else {
            return false;
        };
        let (Some(track), Some(thumb)) = (layout.scrollbar, layout.scrollbar_thumb) else {
            return false;
        };
        if point.x < track.left - scaled(3, self.dpi)
            || point.x > track.right + scaled(2, self.dpi)
            || point.y < track.top
            || point.y >= track.bottom
        {
            return false;
        }
        let on_thumb = (thumb.top..thumb.bottom).contains(&point.y);
        let offset = if on_thumb {
            point.y - thumb.top
        } else {
            (thumb.bottom - thumb.top) / 2
        };
        self.scroll_drag = Some(ScrollDrag { offset });
        if !on_thumb {
            self.drag_scroll_to(point.y);
        }
        true
    }

    pub(super) fn drag_scroll_to(&mut self, y: i32) -> bool {
        let Some(drag) = self.scroll_drag else {
            return false;
        };
        let Some(layout) = self.layout() else {
            return false;
        };
        let (Some(track), Some(thumb)) = (layout.scrollbar, layout.scrollbar_thumb) else {
            return false;
        };
        let travel = (track.bottom - track.top) - (thumb.bottom - thumb.top);
        if travel <= 0 || y == thumb.top + drag.offset {
            return false;
        }
        let top = (y - drag.offset - track.top).clamp(0, travel);
        let next = mul_div(top, self.max_scroll(), travel);
        self.scroll_by(next - self.scroll_y)
    }

    pub(super) fn layout(&self) -> Option<Layout> {
        let bounds = self.rect?;
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        let px = |x| scaled(x, self.dpi);
        let icon = px(ICON_SIZE);
        let split = self.view.as_ref().is_some_and(View::split_send);
        let toolbar_w = self.toolbar_width(self.dpi, split);
        let right_inset = px(POD_MARGIN) + px(POD_PAD);
        let toolbar_left = width - right_inset - toolbar_w;
        let stacked = self.metrics.stacked;
        let row_top = if stacked {
            height - px(ACTION_ROW_HEIGHT)
        } else {
            0
        };
        let pod_margin = px(POD_MARGIN);
        let pod_pad = px(POD_PAD);
        let y = (row_top + height - icon) / 2;
        let mut x = toolbar_left;
        let [think, mode, pin, send, pause, close] = BUTTONS.map(|button| {
            if button != Button::Think {
                x += px(if button == Button::Send {
                    PRIMARY_GAP
                } else {
                    ICON_GAP
                });
            }
            let left = x;
            x += icon;
            if button == Button::Send {
                x += toolbar_w - toolbar_width(self.dpi, false);
            }
            rect(left, y, x, y + icon)
        });
        let toolbar_pod = rect(
            think.left - pod_pad,
            row_top + pod_margin,
            close.right + pod_pad,
            height - pod_margin,
        );
        let (send, send_all) = if split {
            let middle = (send.left + send.right) / 2;
            (
                rect(send.left, send.top, middle, send.bottom),
                rect(middle, send.top, send.right, send.bottom),
            )
        } else {
            (send, RECT::default())
        };
        let status_left = px(PAD_X);
        let status_end = status_left + px(STATUS_W);
        let (status_right, divider, mut body) = if stacked {
            let divider = rect(status_left, row_top - 1, width - px(PAD_X), row_top);
            let end = (status_end + px(STATUS_GAP) + self.metrics.label_width)
                .min(toolbar_pod.left - px(8));
            (
                end,
                divider,
                rect(
                    status_left,
                    px(PAD_Y),
                    divider.right,
                    divider.top - px(PAD_Y),
                ),
            )
        } else {
            let x = toolbar_left - px(DIVIDER_GAP) - 1;
            let top = (height - px(16)) / 2;
            (
                status_end,
                rect(x, top, x + 1, top + px(16)),
                rect(status_end + px(STATUS_GAP), 0, x - px(DIVIDER_GAP), height),
            )
        };
        let status = rect(status_left, y, status_right, y + icon);
        let (scrollbar, scrollbar_thumb) = if self.metrics.scrollable && self.max_scroll() > 0 {
            let right = body.right;
            let track = rect(right - px(SCROLLBAR_W), body.top, right, body.bottom);
            body.right = track.left - px(4);
            let h = (track.bottom - track.top).max(0);
            let thumb_h = mul_div(
                h,
                self.metrics.visible_body_height,
                self.metrics.content_height,
            )
            .max(px(16))
            .min(h);
            let top = track.top + mul_div(h - thumb_h, self.scroll_y, self.max_scroll());
            (
                Some(track),
                Some(rect(track.left, top, right, top + thumb_h)),
            )
        } else {
            (None, None)
        };
        Some(Layout {
            bounds: rect(0, 0, width, height),
            status,
            divider,
            body,
            scrollbar,
            scrollbar_thumb,
            toolbar_pod,
            think,
            send,
            send_all,
            mode,
            pin,
            pause,
            close,
        })
    }

    pub(super) fn hover_at(&self, point: POINT) -> Option<HoverTarget> {
        let layout = self.layout()?;
        std::iter::once(HoverTarget::Status)
            .chain(self.view.as_ref()?.buttons().map(HoverTarget::Button))
            .chain(layout.scrollbar_thumb.map(|_| HoverTarget::Scrollbar))
            .find(|target| unsafe { PtInRect(&layout.target_rect(*target), point) }.as_bool())
    }

    fn capsule_radius(&self, height: i32) -> f32 {
        if self.metrics.stacked {
            (scaled(19, self.dpi) as f32).min(height as f32 / 2.0)
        } else {
            height as f32 / 2.0
        }
    }

    #[cfg(test)]
    pub(super) fn paint_buffered(&self, dc: HDC, palette: ThemePalette, native_border: bool) {
        let Some(layout) = self.layout() else { return };
        let (w, h) = (layout.bounds.right, layout.bounds.bottom);
        if let Some(mut surface) = DibSurface::compatible(dc, w, h) {
            self.paint(&mut surface, &layout, palette, native_border);
            let _ = unsafe {
                windows::Win32::Graphics::Gdi::BitBlt(
                    dc,
                    0,
                    0,
                    w,
                    h,
                    Some(surface.dc),
                    0,
                    0,
                    windows::Win32::Graphics::Gdi::SRCCOPY,
                )
            };
        }
    }

    #[cfg(test)]
    pub(super) fn paint(
        &self,
        surface: &mut DibSurface,
        layout: &Layout,
        palette: ThemePalette,
        _native_border: bool,
    ) {
        self.paint_with_cache(surface, layout, palette, None, Instant::now(), false);
    }

    pub(super) fn paint_with_cache(
        &self,
        surface: &mut DibSurface,
        layout: &Layout,
        palette: ThemePalette,
        fonts: Option<&mut FontCache>,
        now: Instant,
        animations_enabled: bool,
    ) {
        let Some(view) = &self.view else { return };
        let px = |v| scaled(v, self.dpi);
        surface.pixels_mut().fill(bgra(palette.surface));
        self.draw_labels(surface.dc, view, layout, palette, fonts);
        // GDI can batch text writes and treats the high byte of BI_RGB pixels as reserved.
        let _ = unsafe { GdiFlush() };
        for pixel in surface.pixels_mut() {
            *pixel |= 0xff00_0000;
        }
        if self.metrics.scrollable {
            surface.fade_edges(
                layout.body,
                px(FADE_H),
                self.scroll_y > 0,
                self.scroll_y < self.max_scroll(),
                palette.surface,
            );
        }
        if self.metrics.stacked || palette.high_contrast {
            surface.fill_rect(layout.divider, palette.divider);
        }
        let dot = match view.status_kind {
            StatusKind::Ready => palette.status_ready,
            StatusKind::Failed | StatusKind::Offline => palette.status_error,
            StatusKind::Thinking | StatusKind::Waking | StatusKind::Busy | StatusKind::Paused => {
                palette.status_thinking
            }
            _ => palette.status_loading,
        };
        let center = (
            layout.status.left as f32 + px(STATUS_W) as f32 / 2.0,
            (layout.status.top + layout.status.bottom) as f32 / 2.0,
        );
        let radius = px(STATUS_DOT) as f32 / 2.0;
        if layout.status.right >= layout.status.left + px(STATUS_W) {
            match view.status_kind {
                StatusKind::Thinking | StatusKind::Waking => {
                    let wave = self.thinking_pulse_wave(now, animations_enabled);
                    let halo_r = radius + px(2) as f32 + wave * (px(2) as f32 * 0.6);
                    let halo_alpha = 0.14 + 0.20 * wave;
                    surface.aa_circle(center, halo_r, dot, halo_alpha);
                }
                StatusKind::Loading | StatusKind::Busy => {
                    surface.aa_circle(center, radius + px(2) as f32, dot, 0.20);
                }
                _ => {}
            }
            surface.aa_circle(center, radius, dot, 1.0);
        }
        if let Some(thumb) = layout.scrollbar_thumb {
            let highlighted =
                self.hovered == Some(HoverTarget::Scrollbar) || self.scroll_drag.is_some();
            let color = if highlighted {
                palette.scroll_thumb_hover
            } else {
                palette.scroll_thumb
            };
            surface.aa_round_rect(
                thumb,
                (thumb.right - thumb.left) as f32 / 2.0,
                Some(color),
                None,
            );
        }
        surface.aa_round_rect(
            layout.toolbar_pod,
            (layout.toolbar_pod.bottom - layout.toolbar_pod.top) as f32 / 2.0,
            Some(palette.pod_bg),
            palette.high_contrast.then_some(palette.border),
        );
        let split_bounds = view
            .split_send()
            .then(|| union_rect(layout.send, layout.send_all));
        for button in view.buttons() {
            let target = HoverTarget::Button(button);
            paint_button(
                surface,
                &ButtonPaint {
                    area: layout.target_rect(target),
                    split_bounds,
                    button,
                    view,
                    palette,
                    hovered: self.hovered == Some(target),
                    pressed: self.pressed == Some((view.generation, button, view.mode)),
                    menu_open: self.menu.is_some(),
                },
            );
        }
        let border_px = if palette.high_contrast {
            1.0
        } else {
            (self.dpi as f32 / 96.0).round().max(1.0)
        };
        surface.apply_capsule_mask(
            layout.bounds,
            self.capsule_radius(layout.bounds.bottom),
            border_px,
            palette.border,
        );
    }

    pub(super) fn draw_labels(
        &self,
        dc: HDC,
        view: &View,
        layout: &Layout,
        palette: ThemePalette,
        mut fonts: Option<&mut FontCache>,
    ) {
        unsafe { SetBkMode(dc, TRANSPARENT) };
        if self.metrics.stacked {
            let _font = select_font(dc, 11, self.dpi, fonts.as_deref_mut());
            let mut label = layout.status;
            label.left += scaled(STATUS_W, self.dpi) + scaled(STATUS_GAP, self.dpi);
            unsafe { SetTextColor(dc, palette.text_muted) };
            if label.right > label.left {
                draw_text(
                    dc,
                    &view.footer_label(),
                    &mut label,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                );
            }
        }
        let body = layout.body;
        if body.right <= body.left || body.bottom <= body.top || unsafe { SaveDC(dc) } == 0 {
            return;
        }
        let color = match view.status_kind {
            StatusKind::Failed | StatusKind::Offline => palette.status_error,
            StatusKind::Loading
            | StatusKind::Thinking
            | StatusKind::Waking
            | StatusKind::Busy
            | StatusKind::Paused
                if view.body.is_empty() =>
            {
                palette.text_muted
            }
            StatusKind::Sending => palette.text_muted,
            _ => palette.text_primary,
        };
        unsafe {
            IntersectClipRect(dc, body.left, body.top, body.right, body.bottom);
            SetTextColor(dc, color);
        }
        {
            let _font = select_font(dc, 14, self.dpi, fonts);
            let mut area = body;
            let flags = if self.metrics.stacked {
                area.top -= self.scroll_y;
                area.bottom = area.top.saturating_add(self.metrics.content_height);
                BODY_FLAGS
            } else {
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS
            };
            draw_text(dc, view.display_text(), &mut area, flags);
        }
        let _ = unsafe { RestoreDC(dc, -1) };
    }
}

// Keep the original selection alive until the owned GDI object is deselected.
pub(crate) struct SelectedObject<T: Copy + Into<HGDIOBJ>> {
    dc: HDC,
    previous: HGDIOBJ,
    pub handle: T,
}

impl<T: Copy + Into<HGDIOBJ>> SelectedObject<T> {
    fn new(dc: HDC, handle: T) -> Self {
        let previous = unsafe { SelectObject(dc, handle.into()) };
        Self {
            dc,
            previous,
            handle,
        }
    }
}

impl<T: Copy + Into<HGDIOBJ>> Drop for SelectedObject<T> {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            let _ = DeleteObject(self.handle.into());
        }
    }
}

pub(crate) type Font = SelectedObject<HFONT>;
pub(super) type Brush = SelectedObject<HBRUSH>;

fn create_ui_font(height: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0.into(),
            w!("Microsoft YaHei UI"),
        )
    }
}

impl Font {
    pub(crate) fn select(dc: HDC, height: i32) -> Self {
        Self::new(dc, create_ui_font(height))
    }
}

impl Brush {
    pub(super) fn select(dc: HDC, color: COLORREF) -> Self {
        Self::new(dc, unsafe { CreateSolidBrush(color) })
    }
}

struct OwnedFont(HFONT);

impl Drop for OwnedFont {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}

pub(crate) struct BorrowedFont {
    dc: HDC,
    previous: HGDIOBJ,
}

impl Drop for BorrowedFont {
    fn drop(&mut self) {
        if !self.previous.is_invalid() {
            unsafe { SelectObject(self.dc, self.previous) };
        }
    }
}

pub(crate) enum FontSelection {
    Owned(#[allow(dead_code)] Font),
    Borrowed(#[allow(dead_code)] BorrowedFont),
}

#[derive(Default)]
pub(crate) struct FontCache {
    fonts: HashMap<(i32, u32), OwnedFont>,
}

impl FontCache {
    pub(super) fn get_handle(&mut self, dip: i32, dpi: u32) -> HFONT {
        let dpi = dpi.max(96);
        let entry = self
            .fonts
            .entry((dip, dpi))
            .or_insert_with(|| OwnedFont(create_ui_font(scaled(dip, dpi))));
        entry.0
    }

    pub(crate) fn select(&mut self, dc: HDC, dip: i32, dpi: u32) -> BorrowedFont {
        let handle = self.get_handle(dip, dpi);
        let previous = unsafe { SelectObject(dc, handle.into()) };
        BorrowedFont { dc, previous }
    }
}

pub(crate) fn select_font(
    dc: HDC,
    dip: i32,
    dpi: u32,
    cache: Option<&mut FontCache>,
) -> FontSelection {
    if let Some(cache) = cache {
        FontSelection::Borrowed(cache.select(dc, dip, dpi))
    } else {
        FontSelection::Owned(Font::select(dc, scaled(dip, dpi)))
    }
}

#[derive(Default)]
pub(crate) struct SurfaceCache {
    key: Option<(i32, i32, u32)>,
    surface: Option<DibSurface>,
}

impl SurfaceCache {
    pub(crate) fn acquire(
        &mut self,
        reference: HDC,
        width: i32,
        height: i32,
        dpi: u32,
    ) -> Option<&mut DibSurface> {
        let key = (width, height, dpi);
        if self.key == Some(key) && self.surface.is_some() {
            return self.surface.as_mut();
        }
        self.surface = None;
        self.key = None;
        let surface = DibSurface::compatible(reference, width, height)?;
        self.key = Some(key);
        self.surface = Some(surface);
        self.surface.as_mut()
    }

    pub(crate) fn current(&self) -> Option<&DibSurface> {
        self.surface.as_ref()
    }

    pub(crate) fn clear(&mut self) {
        self.surface = None;
        self.key = None;
    }
}

#[derive(Default)]
pub(super) struct RenderCache {
    pub bar_surface: SurfaceCache,
    pub menu_surface: SurfaceCache,
    pub fonts: FontCache,
}

// A selected top-down DIB. GDI and the software rasterizer share these pixels on the HUD thread.
#[derive(Default)]
pub(crate) struct DibSurface {
    pub dc: HDC,
    pub bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u32,
    pub width: i32,
    pub height: i32,
}

type PointF = (f32, f32);

impl DibSurface {
    pub(crate) fn compatible(reference: HDC, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 || i64::from(width) * i64::from(height) > isize::MAX as i64 / 4
        {
            return None;
        }
        let mut surface = Self {
            dc: unsafe { CreateCompatibleDC(Some(reference)) },
            width,
            height,
            ..Self::default()
        };
        if surface.dc.is_invalid() {
            return None;
        }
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
        let mut bits = std::ptr::null_mut();
        surface.bitmap =
            unsafe { CreateDIBSection(Some(reference), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .ok()?;
        surface.bits = bits.cast();
        surface.previous = unsafe { SelectObject(surface.dc, surface.bitmap.into()) };
        (!surface.bits.is_null() && !surface.previous.is_invalid()).then_some(surface)
    }

    pub(crate) fn pixels_mut(&mut self) -> &mut [u32] {
        // CreateDIBSection owns height tightly packed rows of width BGRA pixels until Drop.
        unsafe {
            std::slice::from_raw_parts_mut(self.bits, self.width as usize * self.height as usize)
        }
    }

    fn clip(&self, area: RECT) -> RECT {
        rect(
            area.left.clamp(0, self.width),
            area.top.clamp(0, self.height),
            area.right.clamp(0, self.width),
            area.bottom.clamp(0, self.height),
        )
    }

    pub(crate) fn fill_rect(&mut self, area: RECT, color: COLORREF) {
        let r = self.clip(area);
        if r.left >= r.right {
            return;
        }
        let stride = self.width as usize;
        let pixels = self.pixels_mut();
        for y in r.top..r.bottom {
            let row = y as usize * stride;
            pixels[row + r.left as usize..row + r.right as usize].fill(bgra(color));
        }
    }

    fn raster(&mut self, area: RECT, color: COLORREF, coverage: impl Fn(f32, f32) -> f32) {
        let r = self.clip(area);
        let stride = self.width as usize;
        let ink = bgra(color);
        let pixels = self.pixels_mut();
        for y in r.top..r.bottom {
            for x in r.left..r.right {
                let a = coverage(x as f32 + 0.5, y as f32 + 0.5).clamp(0.0, 1.0);
                if a > 0.0 {
                    let pixel = &mut pixels[y as usize * stride + x as usize];
                    *pixel = blend(*pixel, ink, a);
                }
            }
        }
    }

    pub(crate) fn aa_circle(&mut self, (cx, cy): PointF, r: f32, color: COLORREF, opacity: f32) {
        self.raster(
            pixel_bounds(cx - r, cy - r, cx + r, cy + r),
            color,
            |x, y| (r + 0.5 - (x - cx).hypot(y - cy)).clamp(0.0, 1.0) * opacity,
        );
    }

    pub(super) fn aa_circle_ring(
        &mut self,
        (cx, cy): PointF,
        radius: f32,
        stroke: f32,
        color: COLORREF,
    ) {
        let r = radius + stroke / 2.0;
        self.raster(
            pixel_bounds(cx - r, cy - r, cx + r, cy + r),
            color,
            |x, y| stroke / 2.0 + 0.5 - ((x - cx).hypot(y - cy) - radius).abs(),
        );
    }

    pub(crate) fn aa_round_rect(
        &mut self,
        area: RECT,
        radius: f32,
        fill: Option<COLORREF>,
        stroke: Option<COLORREF>,
    ) {
        self.aa_round_rect_piece(area, area, radius, fill, stroke);
    }

    pub(super) fn aa_round_rect_piece(
        &mut self,
        area: RECT,
        clip: RECT,
        radius: f32,
        fill: Option<COLORREF>,
        stroke: Option<COLORREF>,
    ) {
        let hw = (area.right - area.left) as f32 / 2.0;
        let hh = (area.bottom - area.top) as f32 / 2.0;
        if hw <= 0.0 || hh <= 0.0 {
            return;
        }
        let r = radius.min(hw).min(hh);
        let distance = |x: f32, y: f32| {
            let dx = (x - (area.left as f32 + hw)).abs() - hw + r;
            let dy = (y - (area.top as f32 + hh)).abs() - hh + r;
            dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
        };
        if let Some(fill) = fill {
            self.raster(clip, fill, |x, y| 0.5 - distance(x, y));
        }
        if let Some(stroke) = stroke {
            self.raster(clip, stroke, |x, y| 1.0 - (distance(x, y) + 0.5).abs());
        }
    }

    pub(crate) fn aa_segment(&mut self, a: PointF, b: PointF, stroke: f32, color: COLORREF) {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let radius = stroke / 2.0;
        let bounds = pixel_bounds(
            a.0.min(b.0) - radius,
            a.1.min(b.1) - radius,
            a.0.max(b.0) + radius,
            a.1.max(b.1) + radius,
        );
        let len_sq = (dx * dx + dy * dy).max(f32::EPSILON);
        self.raster(bounds, color, |x, y| {
            let t = (((x - a.0) * dx + (y - a.1) * dy) / len_sq).clamp(0.0, 1.0);
            radius + 0.5 - (x - a.0 - t * dx).hypot(y - a.1 - t * dy)
        });
    }

    pub(super) fn aa_filled_polygon(&mut self, vertices: &[PointF], color: COLORREF) {
        let Some(&first) = vertices.first() else {
            return;
        };
        let (mut left, mut top) = first;
        let (mut right, mut bottom) = first;
        for &(x, y) in vertices {
            left = left.min(x);
            right = right.max(x);
            top = top.min(y);
            bottom = bottom.max(y);
        }
        self.raster(pixel_bounds(left, top, right, bottom), color, |cx, cy| {
            let mut covered = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = cx + (sx as f32 - 1.5) * 0.25;
                    let y = cy + (sy as f32 - 1.5) * 0.25;
                    let mut inside = false;
                    let mut a = *vertices.last().unwrap();
                    for &b in vertices {
                        if (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) * (b.0 - a.0) / (b.1 - a.1)
                        {
                            inside = !inside;
                        }
                        a = b;
                    }
                    covered += u32::from(inside);
                }
            }
            covered as f32 / 16.0
        });
    }

    pub(super) fn fade_edges(
        &mut self,
        body: RECT,
        height: i32,
        top: bool,
        bottom: bool,
        color: COLORREF,
    ) {
        let h = height.min((body.bottom - body.top) / 2);
        let ink = bgra(color);
        let stride = self.width as usize;
        let r = self.clip(body);
        if r.right <= r.left {
            return;
        }
        let pixels = self.pixels_mut();
        for i in 0..h {
            let alpha = 1.0 - i as f32 / (h - 1).max(1) as f32;
            for (enabled, y) in [(top, body.top + i), (bottom, body.bottom - 1 - i)] {
                if enabled && (r.top..r.bottom).contains(&y) {
                    let row = y as usize * stride;
                    for pixel in &mut pixels[row + r.left as usize..row + r.right as usize] {
                        *pixel = blend(*pixel, ink, alpha);
                    }
                }
            }
        }
    }

    pub(crate) fn apply_capsule_mask(
        &mut self,
        area: RECT,
        radius: f32,
        border_width: f32,
        border: COLORREF,
    ) {
        let hw = (area.right - area.left) as f32 / 2.0;
        let hh = (area.bottom - area.top) as f32 / 2.0;
        if hw <= 0.0 || hh <= 0.0 {
            return;
        }
        let r = radius.min(hw).min(hh);
        let border_ink = bgra(border);
        let stride = self.width as usize;
        let clip = self.clip(area);
        let pixels = self.pixels_mut();
        let cx0 = area.left as f32 + hw;
        let cy0 = area.top as f32 + hh;
        for y in clip.top..clip.bottom {
            let dy = (y as f32 + 0.5 - cy0).abs() - hh + r;
            let row = y as usize * stride;
            for x in clip.left..clip.right {
                let dx = (x as f32 + 0.5 - cx0).abs() - hw + r;
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
                let outer = (0.5 - dist).clamp(0.0, 1.0);
                let pixel = &mut pixels[row + x as usize];
                if outer <= 0.0 {
                    *pixel = 0;
                } else {
                    let inner = (0.5 - (dist + border_width)).clamp(0.0, 1.0);
                    let rgb = blend(border_ink, *pixel, inner);
                    *pixel = premultiply(rgb, outer);
                }
            }
        }
    }

    pub(crate) fn commit_layered(&self, window: HWND, origin: POINT) {
        self.commit_layered_alpha(window, origin, 255);
    }

    pub(crate) fn commit_layered_alpha(&self, window: HWND, origin: POINT, alpha: u8) {
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = unsafe {
            UpdateLayeredWindow(
                window,
                None,
                Some(&origin),
                Some(&size),
                Some(self.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
    }
}

fn premultiply(pixel: u32, alpha: f32) -> u32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    if a == 0 {
        return 0;
    }
    if a == 255 {
        return 0xff00_0000 | (pixel & 0x00ff_ffff);
    }
    let channel = |shift: u32| (((pixel >> shift) & 255) * a + 127) / 255;
    (a << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn pixel_bounds(left: f32, top: f32, right: f32, bottom: f32) -> RECT {
    rect(
        left.floor() as i32,
        top.floor() as i32,
        right.ceil() as i32,
        bottom.ceil() as i32,
    )
}

pub(super) fn bgra(color: COLORREF) -> u32 {
    0xff00_0000 | color.0.swap_bytes() >> 8
}

pub(super) fn blend(pixel: u32, ink: u32, coverage: f32) -> u32 {
    let a = (coverage * 255.0).round() as u32;
    let channel = |shift: u32| {
        let src = (ink >> shift) & 255;
        let dst = (pixel >> shift) & 255;
        ((src * a + dst * (255 - a) + 127) / 255) << shift
    };
    0xff00_0000 | channel(16) | channel(8) | channel(0)
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

pub(crate) const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

#[derive(Clone, Copy)]
pub(crate) struct ThemePalette {
    pub high_contrast: bool,
    pub surface: COLORREF,
    pub border: COLORREF,
    pub divider: COLORREF,
    pub text_primary: COLORREF,
    pub text_muted: COLORREF,
    pub accent: COLORREF,
    pub accent_hover: COLORREF,
    pub accent_pressed: COLORREF,
    pub on_accent: COLORREF,
    pub pod_bg: COLORREF,
    pub pod_btn_hover: COLORREF,
    pub pod_btn_pressed: COLORREF,
    pub pod_btn_fg: COLORREF,
    pub pod_btn_hover_fg: COLORREF,
    pub pod_btn_disabled_text: COLORREF,
    pub active_tint_bg: COLORREF,
    pub active_tint_hover: COLORREF,
    pub active_tint_fg: COLORREF,
    pub think_on_bg: COLORREF,
    pub think_on_hover: COLORREF,
    pub think_on_fg: COLORREF,
    pub close_hover_bg: COLORREF,
    pub close_hover_fg: COLORREF,
    pub scroll_thumb: COLORREF,
    pub scroll_thumb_hover: COLORREF,
    pub status_ready: COLORREF,
    pub status_loading: COLORREF,
    pub status_thinking: COLORREF,
    pub status_error: COLORREF,
}

impl ThemePalette {
    #[cfg(test)]
    pub(super) const LIGHT: Self = Self {
        high_contrast: false,
        surface: rgb(245, 242, 255),
        border: rgb(203, 193, 245),
        divider: rgb(218, 210, 244),
        text_primary: rgb(27, 28, 36),
        text_muted: rgb(88, 79, 126),
        accent: rgb(212, 245, 66),
        accent_hover: rgb(224, 250, 96),
        accent_pressed: rgb(188, 224, 44),
        on_accent: rgb(21, 22, 29),
        pod_bg: rgb(27, 28, 36),
        pod_btn_hover: rgb(45, 47, 64),
        pod_btn_pressed: rgb(62, 64, 88),
        pod_btn_fg: rgb(216, 210, 242),
        pod_btn_hover_fg: rgb(255, 255, 255),
        pod_btn_disabled_text: rgb(144, 140, 168),
        active_tint_bg: rgb(102, 84, 224),
        active_tint_hover: rgb(114, 96, 234),
        active_tint_fg: rgb(255, 255, 255),
        think_on_bg: rgb(212, 245, 66),
        think_on_hover: rgb(224, 250, 96),
        think_on_fg: rgb(21, 22, 29),
        close_hover_bg: rgb(120, 32, 48),
        close_hover_fg: rgb(255, 216, 220),
        scroll_thumb: rgb(176, 166, 216),
        scroll_thumb_hover: rgb(102, 84, 224),
        status_ready: rgb(16, 128, 68),
        status_loading: rgb(96, 76, 220),
        status_thinking: rgb(164, 78, 8),
        status_error: rgb(188, 24, 52),
    };

    #[cfg(test)]
    pub(super) const DARK: Self = Self {
        high_contrast: false,
        surface: rgb(23, 24, 32),
        border: rgb(70, 63, 112),
        divider: rgb(54, 50, 82),
        text_primary: rgb(245, 243, 255),
        text_muted: rgb(168, 162, 198),
        accent: rgb(212, 245, 66),
        accent_hover: rgb(224, 250, 96),
        accent_pressed: rgb(188, 224, 44),
        on_accent: rgb(21, 22, 29),
        pod_bg: rgb(42, 38, 68),
        pod_btn_hover: rgb(58, 52, 94),
        pod_btn_pressed: rgb(72, 65, 114),
        pod_btn_fg: rgb(220, 214, 248),
        pod_btn_hover_fg: rgb(255, 255, 255),
        pod_btn_disabled_text: rgb(156, 150, 190),
        active_tint_bg: rgb(102, 84, 224),
        active_tint_hover: rgb(114, 96, 234),
        active_tint_fg: rgb(255, 255, 255),
        think_on_bg: rgb(212, 245, 66),
        think_on_hover: rgb(224, 250, 96),
        think_on_fg: rgb(21, 22, 29),
        close_hover_bg: rgb(120, 32, 48),
        close_hover_fg: rgb(255, 216, 220),
        scroll_thumb: rgb(88, 82, 126),
        scroll_thumb_hover: rgb(140, 125, 245),
        status_ready: rgb(212, 245, 66),
        status_loading: rgb(164, 150, 255),
        status_thinking: rgb(252, 218, 86),
        status_error: rgb(255, 118, 134),
    };

    pub(crate) fn high_contrast(
        surface: COLORREF,
        text: COLORREF,
        accent: COLORREF,
        on_accent: COLORREF,
        muted: COLORREF,
    ) -> Self {
        let text = readable_text(text, surface);
        let on_accent = readable_text(on_accent, accent);
        let muted = if contrast(muted, surface) >= 4.5 {
            muted
        } else {
            text
        };
        Self {
            high_contrast: true,
            surface,
            border: text,
            divider: muted,
            text_primary: text,
            text_muted: text,
            accent,
            on_accent,
            accent_hover: accent,
            accent_pressed: accent,
            status_ready: text,
            status_loading: readable_text(accent, surface),
            status_thinking: muted,
            status_error: text,
            pod_bg: surface,
            pod_btn_hover: surface,
            pod_btn_pressed: surface,
            pod_btn_fg: text,
            pod_btn_hover_fg: text,
            pod_btn_disabled_text: muted,
            active_tint_bg: accent,
            active_tint_hover: accent,
            active_tint_fg: on_accent,
            think_on_bg: accent,
            think_on_hover: accent,
            think_on_fg: on_accent,
            close_hover_bg: text,
            close_hover_fg: surface,
            scroll_thumb: muted,
            scroll_thumb_hover: text,
        }
    }

    fn high_contrast_system() -> Option<Self> {
        use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
        let mut hc = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        if unsafe {
            SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                hc.cbSize,
                Some((&raw mut hc).cast()),
                Default::default(),
            )
        }
        .is_ok()
            && hc.dwFlags.contains(HCF_HIGHCONTRASTON)
        {
            let color = |index| COLORREF(unsafe { GetSysColor(index) });
            return Some(Self::high_contrast(
                color(COLOR_WINDOW),
                color(COLOR_WINDOWTEXT),
                color(COLOR_HIGHLIGHT),
                color(COLOR_HIGHLIGHTTEXT),
                color(COLOR_GRAYTEXT),
            ));
        }
        None
    }

    pub(crate) fn from_hud_rgb(p: &crate::theme::HudRgbPalette) -> Self {
        let c = |[r, g, b]: [u8; 3]| rgb(r.into(), g.into(), b.into());
        Self {
            high_contrast: false,
            surface: c(p.surface),
            border: c(p.border),
            divider: c(p.divider),
            text_primary: c(p.text_primary),
            text_muted: c(p.text_muted),
            accent: c(p.accent),
            accent_hover: c(p.accent_hover),
            accent_pressed: c(p.accent_pressed),
            on_accent: c(p.on_accent),
            pod_bg: c(p.pod_bg),
            pod_btn_hover: c(p.pod_btn_hover),
            pod_btn_pressed: c(p.pod_btn_pressed),
            pod_btn_fg: c(p.pod_btn_fg),
            pod_btn_hover_fg: c(p.pod_btn_hover_fg),
            pod_btn_disabled_text: c(p.pod_btn_disabled_text),
            active_tint_bg: c(p.active_tint_bg),
            active_tint_hover: c(p.active_tint_hover),
            active_tint_fg: c(p.active_tint_fg),
            think_on_bg: c(p.think_on_bg),
            think_on_hover: c(p.think_on_hover),
            think_on_fg: c(p.think_on_fg),
            close_hover_bg: c(p.close_hover_bg),
            close_hover_fg: c(p.close_hover_fg),
            scroll_thumb: c(p.scroll_thumb),
            scroll_thumb_hover: c(p.scroll_thumb_hover),
            status_ready: c(p.status_ready),
            status_loading: c(p.status_loading),
            status_thinking: c(p.status_thinking),
            status_error: c(p.status_error),
        }
    }

    pub(super) fn for_shared(shared: &Shared) -> Self {
        if let Some(hc) = Self::high_contrast_system() {
            return hc;
        }
        let (theme_id, color_mode) = {
            let cfg = shared.config.lock().unwrap();
            (cfg.ui_theme.clone(), cfg.ui_color_mode)
        };
        if let Some(registry_arc) = shared.theme_registry.lock().unwrap().clone() {
            let registry = registry_arc.lock().unwrap();
            return Self::from_hud_rgb(registry.hud_rgb_for(&theme_id, color_mode));
        }
        let data_dir = shared.theme_data_dir.lock().unwrap().clone();
        let registry = match data_dir.as_deref() {
            Some(dir) => crate::theme::ThemeRegistry::load(dir),
            None => crate::theme::ThemeRegistry::builtins_only(),
        };
        Self::from_hud_rgb(registry.hud_rgb_for(&theme_id, color_mode))
    }

    pub(crate) fn for_registry(
        registry: &crate::theme::ThemeRegistry,
        theme_id: &str,
        color_mode: crate::theme::UiColorMode,
    ) -> Self {
        if let Some(hc) = Self::high_contrast_system() {
            return hc;
        }
        Self::from_hud_rgb(registry.hud_rgb_for(theme_id, color_mode))
    }
}

pub(crate) fn contrast(a: COLORREF, b: COLORREF) -> f64 {
    let luminance = |color: COLORREF| {
        let channel = |shift: u32| {
            let x = f64::from((color.0 >> shift) & 255) / 255.0;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub(crate) fn readable_text(preferred: COLORREF, background: COLORREF) -> COLORREF {
    let black = rgb(0, 0, 0);
    if contrast(preferred, background) >= 4.5 {
        preferred
    } else if contrast(black, background) >= 4.5 {
        black
    } else {
        rgb(255, 255, 255)
    }
}

pub(super) fn fill(dc: HDC, rect: RECT, color: COLORREF, frame: bool) {
    let brush = Brush::select(dc, color);
    unsafe {
        if frame {
            FrameRect(dc, &rect, brush.handle);
        } else {
            FillRect(dc, &rect, brush.handle);
        }
    }
}

struct ButtonPaint<'a> {
    area: RECT,
    split_bounds: Option<RECT>,
    button: Button,
    view: &'a View,
    palette: ThemePalette,
    hovered: bool,
    pressed: bool,
    menu_open: bool,
}

fn paint_button(surface: &mut DibSurface, ctx: &ButtonPaint<'_>) {
    let area = ctx.area;
    let button = ctx.button;
    let view = ctx.view;
    let p = ctx.palette;
    let enabled = view.button_enabled(button);
    let hot = ctx.hovered || ctx.pressed;
    let active = match button {
        Button::Mode => view.mode == TranslateEnterMode::Translation,
        Button::Pin => view.pinned_position.is_some(),
        Button::Pause => ctx.menu_open,
        _ => false,
    };
    let (mut bg, mut fg) = if !enabled {
        (p.pod_bg, p.pod_btn_disabled_text)
    } else if button.is_primary() {
        let bg = if ctx.pressed {
            p.accent_pressed
        } else if ctx.hovered {
            p.accent_hover
        } else {
            p.accent
        };
        (bg, p.on_accent)
    } else if button == Button::Think && view.think_enabled {
        (
            if hot { p.think_on_hover } else { p.think_on_bg },
            p.think_on_fg,
        )
    } else if active {
        (
            if hot && button != Button::Pause {
                p.active_tint_hover
            } else {
                p.active_tint_bg
            },
            p.active_tint_fg,
        )
    } else if button == Button::Close && hot {
        (p.close_hover_bg, p.close_hover_fg)
    } else {
        let bg = if ctx.pressed {
            p.pod_btn_pressed
        } else if ctx.hovered {
            p.pod_btn_hover
        } else {
            p.pod_bg
        };
        (
            bg,
            if hot {
                p.pod_btn_hover_fg
            } else {
                p.pod_btn_fg
            },
        )
    };
    if p.high_contrast && enabled && hot && button != Button::Close {
        std::mem::swap(&mut fg, &mut bg);
    }
    let scale = ((area.right - area.left).min(area.bottom - area.top)) as f32 / ICON_SIZE as f32;
    let shape = ctx
        .split_bounds
        .filter(|_| button.is_primary())
        .unwrap_or(area);
    let radius = (area.bottom - area.top) as f32 / 2.0;
    if bg != p.pod_bg || p.high_contrast || shape != area {
        surface.aa_round_rect_piece(
            shape,
            area,
            radius,
            Some(bg),
            p.high_contrast.then_some(p.text_primary),
        );
    }
    if button == Button::SendAll {
        surface.fill_rect(
            rect(
                area.left,
                area.top + (4.0 * scale) as i32,
                area.left + 1,
                area.bottom - (4.0 * scale) as i32,
            ),
            if enabled {
                p.on_accent
            } else {
                p.pod_btn_disabled_text
            },
        );
    }
    // Displace only the pressed glyph. The hit target and toolbar stay stationary.
    let dy = if ctx.pressed && enabled { scale } else { 0.0 };
    let cx = (area.left + area.right) as f32 / 2.0;
    let cy = (area.top + area.bottom) as f32 / 2.0;
    let pt = |x: f32, y: f32| (cx + (x - 12.0) * scale, cy + (y - 12.0) * scale + dy);
    let stroke = 1.5 * scale;
    let line =
        |s: &mut DibSurface, x1, y1, x2, y2| s.aa_segment(pt(x1, y1), pt(x2, y2), stroke, fg);
    let glyph = if button == Button::Send && view.selection {
        Button::SendSelection
    } else {
        button
    };
    match glyph {
        Button::Think => {
            surface.aa_circle_ring(pt(12.0, 10.5), 3.8 * scale, stroke, fg);
            line(surface, 10.0, 14.0, 10.5, 16.0);
            line(surface, 14.0, 14.0, 13.5, 16.0);
            line(surface, 10.5, 16.0, 13.5, 16.0);
            line(surface, 11.0, 18.5, 13.0, 18.5);
            if !enabled {
                line(surface, 5.5, 18.5, 18.5, 5.5);
            } else if view.think_enabled {
                line(surface, 12.0, 3.0, 12.0, 4.5);
                line(surface, 4.5, 7.0, 6.0, 8.0);
                line(surface, 18.0, 8.0, 19.5, 7.0);
            }
        }
        Button::Mode => {
            line(surface, 18.0, 7.0, 18.0, 13.0);
            line(surface, 18.0, 13.0, 6.0, 13.0);
            line(surface, 6.0, 13.0, 10.0, 9.0);
            line(surface, 6.0, 13.0, 10.0, 17.0);
        }
        Button::Pin => {
            let head = [
                pt(8.5, 5.5),
                pt(15.5, 5.5),
                pt(15.0, 10.0),
                pt(17.0, 13.5),
                pt(7.0, 13.5),
                pt(9.0, 10.0),
            ];
            if active {
                surface.aa_filled_polygon(&head, fg);
            } else {
                for (a, b) in head.iter().zip(head.iter().cycle().skip(1)) {
                    surface.aa_segment(*a, *b, stroke, fg);
                }
            }
            line(surface, 12.0, 13.5, 12.0, 19.0);
        }
        Button::Copy => {
            line(surface, 9.0, 5.0, 18.0, 5.0);
            line(surface, 18.0, 5.0, 18.0, 15.0);
            let edges = [(6.0, 9.0), (14.0, 9.0), (14.0, 19.0), (6.0, 19.0)];
            for (&(x1, y1), &(x2, y2)) in edges.iter().zip(edges.iter().cycle().skip(1)) {
                line(surface, x1, y1, x2, y2);
            }
        }
        Button::SendSelection => {
            line(surface, 8.0, 5.0, 5.0, 5.0);
            line(surface, 5.0, 5.0, 5.0, 19.0);
            line(surface, 5.0, 19.0, 8.0, 19.0);
            line(surface, 18.0, 5.0, 19.0, 5.0);
            line(surface, 19.0, 5.0, 19.0, 19.0);
            line(surface, 19.0, 19.0, 18.0, 19.0);
            line(surface, 8.0, 12.0, 16.0, 12.0);
            line(surface, 13.0, 9.0, 16.0, 12.0);
            line(surface, 13.0, 15.0, 16.0, 12.0);
        }
        Button::Send | Button::SendAll => {
            let plane = [
                pt(4.5, 10.5),
                pt(19.5, 5.0),
                pt(15.0, 19.0),
                pt(11.0, 14.5),
                pt(9.0, 17.0),
                pt(9.0, 13.0),
                pt(15.5, 8.5),
                pt(8.5, 12.0),
            ];
            surface.aa_filled_polygon(&plane, fg);
        }
        Button::Pause => {
            line(surface, 9.0, 6.5, 9.0, 17.5);
            line(surface, 15.0, 6.5, 15.0, 17.5);
        }
        Button::Close => {
            line(surface, 7.5, 7.5, 16.5, 16.5);
            line(surface, 7.5, 16.5, 16.5, 7.5);
        }
    }
}

// DrawTextW may dereference the slice pointer even for zero characters.
pub(crate) fn draw_text(dc: HDC, text: &str, area: &mut RECT, flags: DRAW_TEXT_FORMAT) -> i32 {
    let mut wide: Vec<_> = text.encode_utf16().collect();
    if wide.is_empty() {
        return 0;
    }
    unsafe { DrawTextW(dc, &mut wide, area, flags | DT_NOPREFIX) }
}

pub(super) fn toolbar_width(dpi: u32, split_send: bool) -> i32 {
    (TOOL_COUNT as i32 + i32::from(split_send)) * scaled(ICON_SIZE, dpi)
        + 4 * scaled(ICON_GAP, dpi)
        + scaled(PRIMARY_GAP, dpi)
}

pub(crate) fn text_width(dc: HDC, text: &str) -> i32 {
    let mut area = RECT::default();
    draw_text(dc, text, &mut area, DT_SINGLELINE | DT_CALCRECT);
    area.right
}

fn card_chrome_width(dpi: u32, toolbar: i32) -> i32 {
    let px = |x| scaled(x, dpi);
    px(PAD_X)
        + px(STATUS_W)
        + px(STATUS_GAP)
        + 2 * px(DIVIDER_GAP)
        + 1
        + toolbar
        + px(POD_MARGIN)
        + px(POD_PAD)
}

/// Pre-estimates the card width and whether it will wrap into stacked mode based on the
/// source draft length so the toolbar/Send button stays stationary while tokens stream in.
pub(super) fn estimate_initial_layout(
    view: &View,
    max_work_w: i32,
    dpi: u32,
    toolbar: i32,
) -> (i32, bool) {
    if !matches!(
        view.status_kind,
        StatusKind::Loading | StatusKind::Thinking | StatusKind::Streaming
    ) {
        return (0, false);
    }
    if view.original_cjk_chars == 0 && view.original_other_chars == 0 && !view.original_has_newline
    {
        return (0, false);
    }
    let max_w = scaled(MAX_CARD_WIDTH, dpi).min(max_work_w).max(1);
    if view.original_has_newline {
        return (max_w, true);
    }
    let text_dip = view
        .original_cjk_chars
        .saturating_mul(22)
        .saturating_add(view.original_other_chars.saturating_mul(8))
        .min(i32::MAX as usize) as i32;
    let est_w = card_chrome_width(dpi, toolbar).saturating_add(scaled(text_dip, dpi));
    if est_w > max_w {
        (max_w, true)
    } else {
        (est_w.max(scaled(MIN_CARD_WIDTH, dpi).min(max_w)), false)
    }
}

struct MeasureBounds {
    max_work_w: i32,
    max_work_h: i32,
    dpi: u32,
    toolbar: i32,
    min_width_px: i32,
    force_stacked: bool,
}

#[cfg(test)]
pub(super) fn measure_card(
    dc: HDC,
    view: &View,
    max_work_w: i32,
    max_work_h: i32,
    dpi: u32,
) -> CardMetrics {
    measure_card_constrained(
        dc,
        view,
        &MeasureBounds {
            max_work_w,
            max_work_h,
            dpi,
            toolbar: toolbar_width(dpi, view.split_send()),
            min_width_px: 0,
            force_stacked: false,
        },
        None,
    )
}

fn measure_card_constrained(
    dc: HDC,
    view: &View,
    bounds: &MeasureBounds,
    mut fonts: Option<&mut FontCache>,
) -> CardMetrics {
    let dpi = bounds.dpi;
    let px = |x| scaled(x, dpi);
    let max_w = px(MAX_CARD_WIDTH).min(bounds.max_work_w).max(1);
    let max_h = px(MAX_CARD_HEIGHT).min(bounds.max_work_h).max(1);
    let chrome_w = card_chrome_width(dpi, bounds.toolbar);
    let text = view.layout_text();

    let (line_height, content_height, scrollable) = {
        let _font = select_font(dc, 14, dpi, fonts.as_deref_mut());
        let mut metrics = TEXTMETRICW::default();
        let _ = unsafe { GetTextMetricsW(dc, &mut metrics) };
        let line_height = metrics.tmHeight.max(1);
        if !bounds.force_stacked && !text.contains(['\r', '\n']) {
            let width = chrome_w.saturating_add(text_width(dc, text));
            if width <= max_w {
                let height = px(MIN_CARD_HEIGHT).min(max_h);
                let final_w = width
                    .max(px(MIN_CARD_WIDTH).min(max_w))
                    .max(bounds.min_width_px.min(max_w));
                return CardMetrics {
                    width: final_w,
                    height,
                    content_height: line_height,
                    visible_body_height: height,
                    line_height,
                    ..Default::default()
                };
            }
        }
        let measure = |width: i32| {
            let mut area = rect(0, 0, width.max(1), 0);
            draw_text(dc, text, &mut area, BODY_FLAGS | DT_CALCRECT).max(line_height)
        };
        let body_width = max_w - 2 * px(PAD_X);
        let chrome_h = 2 * px(PAD_Y) + 1 + px(ACTION_ROW_HEIGHT);
        let mut content_height = measure(body_width);
        let scrollable = content_height > (max_h - chrome_h).max(0);
        if scrollable {
            content_height = measure(body_width - px(SCROLLBAR_W) - px(4));
        }
        (line_height, content_height, scrollable)
    };
    let chrome_h = 2 * px(PAD_Y) + 1 + px(ACTION_ROW_HEIGHT);
    let height = content_height.saturating_add(chrome_h).min(max_h);
    let label_width = {
        let _label_font = select_font(dc, 11, dpi, fonts);
        text_width(dc, &view.footer_label())
    };
    CardMetrics {
        width: max_w,
        height,
        content_height,
        visible_body_height: (height - chrome_h).max(0),
        line_height,
        scrollable,
        stacked: true,
        label_width,
    }
}
