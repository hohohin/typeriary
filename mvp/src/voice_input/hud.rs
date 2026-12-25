use std::{
    sync::{Arc, Mutex, OnceLock, mpsc::SyncSender},
    time::Instant,
};

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            DT_LEFT, DT_SINGLELINE, DT_VCENTER, GdiFlush, GetDC, HDC, MONITOR_DEFAULTTONEAREST,
            MonitorFromPoint, MonitorFromRect, MonitorFromWindow, ReleaseDC, SetBkMode,
            SetTextColor, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
                MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::{
                CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                FindWindowW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowRect,
                HTCLIENT, IDC_ARROW, IsWindow, IsWindowVisible, KillTimer, LoadCursorW,
                MA_NOACTIVATE, MSG, PostQuitMessage, RegisterClassW, SPI_GETCLIENTAREAANIMATION,
                SW_HIDE, SetTimer, SetWindowLongPtrW, ShowWindow, SystemParametersInfoW,
                TranslateMessage, UnregisterClassW, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND,
                WM_MOUSEACTIVATE, WM_NCHITTEST, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE,
                WM_THEMECHANGED, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

use super::{
    VoiceHudPhase, VoiceWidthAnim, WAVEFORM_BARS, WaveformHistory,
    worker::{
        HudSnapshot, Shared, TICK_MS, WM_VOICE_ARM_HOLD, WM_VOICE_CANCEL_HOLD, WM_VOICE_HOLD_FIRED,
        WM_VOICE_HUD_STATE, WM_VOICE_SESSION_ENDED, WM_VOICE_THEME_REFRESH,
    },
};
use crate::{
    rime_pipe::gui_thread_info,
    translate_hud::{
        CLASS as TRANSLATE_BAR_CLASS, DibSurface, FADE_IN_START_ALPHA, FadeAnim, FontCache,
        SurfaceCache, ThemePalette, avoid_obstacles, caret_rect, clamp_position, default_placement,
        draw_text, position_window, rect, scaled, select_font, text_width,
        weasel_candidate_windows, work_area,
    },
};

const VOICE_HUD_CLASS: PCWSTR = w!("TyperiaryVoiceHud");

const TIMER_HOLD: usize = 1;
const TIMER_TICK: usize = 2;
const TIMER_TOAST: usize = 3;

const HUD_HEIGHT_DIP: i32 = 38;
const HUD_MIN_WIDTH_DIP: i32 = 184;
const HUD_MAX_WIDTH_DIP: i32 = 300;
const POD_MARGIN_DIP: i32 = 4;
const POD_PAD_DIP: i32 = 3;
const BADGE_SIZE_DIP: i32 = 24;
const BAR_WIDTH_DIP: f32 = 2.5;
const BAR_GAP_DIP: f32 = 3.0;
const BAR_MIN_H_DIP: f32 = 4.0;
const BAR_MAX_H_DIP: f32 = 18.0;
const POD_TEXT_GAP_DIP: i32 = 10;
const RIGHT_PAD_DIP: i32 = 14;

static ACTIVE_VOICE_HUD_RECT: OnceLock<Mutex<Option<RECT>>> = OnceLock::new();

pub(crate) fn active_voice_hud_rect() -> Option<RECT> {
    *ACTIVE_VOICE_HUD_RECT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
}

pub(super) fn set_active_voice_hud_rect(bounds: Option<RECT>) {
    *ACTIVE_VOICE_HUD_RECT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap() = bounds;
}

struct HudUiState {
    shared: Arc<Shared>,
    palette: ThemePalette,
    surface_cache: SurfaceCache,
    font_cache: FontCache,
    waveform: WaveformHistory,
    width_anim: VoiceWidthAnim,
    fade_anim: Option<FadeAnim>,
    alpha: u8,
    fading_out: bool,
    last_rendered_snapshot: Option<HudSnapshot>,
    last_rect: Option<RECT>,
    last_dpi: u32,
    last_seq: u64,
    last_phase: VoiceHudPhase,
    tick_timer_on: bool,
    toast_timer_on: bool,
    reduced_motion: bool,
    pending_hold_seq: u64,
}

fn system_reduced_motion() -> bool {
    let mut animation = BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut animation).cast()),
            Default::default(),
        )
    }
    .is_ok();
    ok && !animation.as_bool()
}

struct UnregisterOnDrop {
    name: PCWSTR,
    instance: HINSTANCE,
}
impl Drop for UnregisterOnDrop {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterClassW(self.name, Some(self.instance)) };
    }
}
struct DestroyOnDrop(HWND);
impl Drop for DestroyOnDrop {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

pub(super) fn ui_hud_loop(shared: Arc<Shared>, ready: SyncSender<Result<usize>>) {
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let run = || -> Result<()> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(voice_hud_proc),
            hInstance: instance,
            lpszClassName: VOICE_HUD_CLASS,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(windows::core::Error::from_thread()).context("无法注册语音输入浮窗类");
        }
        let _unregister = UnregisterOnDrop {
            name: VOICE_HUD_CLASS,
            instance,
        };

        let palette = shared.current_palette();
        let mut ui = Box::new(HudUiState {
            shared: Arc::clone(&shared),
            palette,
            surface_cache: SurfaceCache::default(),
            font_cache: FontCache::default(),
            waveform: WaveformHistory::new(),
            width_anim: VoiceWidthAnim::new(),
            fade_anim: None,
            alpha: 0,
            fading_out: false,
            last_rendered_snapshot: None,
            last_rect: None,
            last_dpi: 96,
            last_seq: 0,
            last_phase: VoiceHudPhase::Hidden,
            tick_timer_on: false,
            toast_timer_on: false,
            reduced_motion: system_reduced_motion(),
            pending_hold_seq: 0,
        });

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                VOICE_HUD_CLASS,
                w!("语音输入"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                Some((&mut *ui as *mut HudUiState).cast()),
            )
        }
        .context("无法创建语音输入浮窗")?;
        let _destroy = DestroyOnDrop(hwnd);

        if ready.send(Ok(hwnd.0 as usize)).is_ok() {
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

fn sync_hud_timers(hwnd: HWND, ui: &mut HudUiState, snapshot: &HudSnapshot) {
    let continuous_phase = matches!(
        snapshot.phase,
        VoiceHudPhase::Listening | VoiceHudPhase::Transcribing
    );
    let want_tick =
        continuous_phase || ui.fade_anim.is_some() || ui.fading_out || ui.width_anim.is_animating();
    if want_tick && !ui.tick_timer_on {
        if unsafe { SetTimer(Some(hwnd), TIMER_TICK, TICK_MS, None) } != 0 {
            ui.tick_timer_on = true;
        }
    } else if !want_tick && ui.tick_timer_on {
        let _ = unsafe { KillTimer(Some(hwnd), TIMER_TICK) };
        ui.tick_timer_on = false;
    }
    if !continuous_phase
        && snapshot.phase != VoiceHudPhase::Hidden
        && let Some(hide_at) = snapshot.hide_at
    {
        let ms = hide_at
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(16, u32::MAX as u128) as u32;
        if unsafe { SetTimer(Some(hwnd), TIMER_TOAST, ms, None) } != 0 {
            ui.toast_timer_on = true;
        }
    } else if ui.toast_timer_on {
        let _ = unsafe { KillTimer(Some(hwnd), TIMER_TOAST) };
        ui.toast_timer_on = false;
    }
}

unsafe extern "system" fn voice_hud_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CREATE {
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
        return LRESULT(0);
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HudUiState };
    let Some(ui) = (unsafe { ptr.as_mut() }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_VOICE_THEME_REFRESH | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
            // Uses in-memory ThemeRegistry; never hits disk on system broadcasts.
            ui.palette = ui.shared.current_palette();
            ui.reduced_motion = system_reduced_motion();
            if ui.last_phase != VoiceHudPhase::Hidden && !ui.fading_out {
                let snapshot = ui.shared.hud_state.lock().unwrap().clone();
                update_voice_hud(hwnd, ui, &snapshot, true);
                sync_hud_timers(hwnd, ui, &snapshot);
            }
            LRESULT(0)
        }
        WM_VOICE_ARM_HOLD => {
            ui.pending_hold_seq = wp.0 as u64;
            let delay_ms = (lp.0 as u64).max(1) as u32;
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
            let _ = unsafe { SetTimer(Some(hwnd), TIMER_HOLD, delay_ms, None) };
            LRESULT(0)
        }
        WM_VOICE_CANCEL_HOLD => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
            LRESULT(0)
        }
        WM_VOICE_HUD_STATE => {
            let snapshot = ui.shared.hud_state.lock().unwrap().clone();
            if !matches!(
                snapshot.phase,
                VoiceHudPhase::Listening | VoiceHudPhase::Transcribing
            ) && snapshot.seq != 0
            {
                ui.shared
                    .post_hook(WM_VOICE_SESSION_ENDED, snapshot.seq as usize, 0);
            }
            update_voice_hud(hwnd, ui, &snapshot, true);
            sync_hud_timers(hwnd, ui, &snapshot);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_HOLD => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
            ui.shared
                .post_hook(WM_VOICE_HOLD_FIRED, ui.pending_hold_seq as usize, 0);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_TOAST => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TOAST) };
            ui.toast_timer_on = false;
            let mut guard = ui.shared.hud_state.lock().unwrap();
            if guard.hide_at.is_some_and(|at| Instant::now() >= at) {
                guard.phase = VoiceHudPhase::Hidden;
                guard.hide_at = None;
            }
            let snapshot = guard.clone();
            drop(guard);
            update_voice_hud(hwnd, ui, &snapshot, false);
            sync_hud_timers(hwnd, ui, &snapshot);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_TICK => {
            let snapshot = {
                let mut guard = ui.shared.hud_state.lock().unwrap();
                if guard.hide_at.is_some_and(|at| Instant::now() >= at) {
                    guard.phase = VoiceHudPhase::Hidden;
                    guard.hide_at = None;
                }
                guard.clone()
            };
            update_voice_hud(hwnd, ui, &snapshot, false);
            sync_hud_timers(hwnd, ui, &snapshot);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_HOLD) };
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TICK) };
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TOAST) };
            ui.tick_timer_on = false;
            ui.toast_timer_on = false;
            ui.fade_anim = None;
            ui.fading_out = false;
            ui.alpha = 0;
            ui.surface_cache.clear();
            set_active_voice_hud_rect(None);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn finish_hide(hwnd: HWND, ui: &mut HudUiState) {
    ui.fade_anim = None;
    ui.fading_out = false;
    ui.alpha = 0;
    ui.width_anim.snap(0);
    ui.last_rendered_snapshot = None;
    if ui.last_rect.take().is_some() {
        set_active_voice_hud_rect(None);
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    ui.surface_cache.clear();
    ui.last_phase = VoiceHudPhase::Hidden;
}

fn update_voice_hud(hwnd: HWND, ui: &mut HudUiState, snapshot: &HudSnapshot, force_repaint: bool) {
    let now = Instant::now();
    if snapshot.phase == VoiceHudPhase::Hidden {
        if !ui.reduced_motion
            && ui.last_rect.is_some()
            && ui.alpha > 0
            && ui.surface_cache.current().is_some()
        {
            if !ui.fading_out {
                ui.fading_out = true;
                ui.fade_anim = FadeAnim::fade_out(ui.alpha, now, true);
                return;
            }
            if let Some(anim) = ui.fade_anim {
                let (next_alpha, finished) = anim.sample(now);
                ui.alpha = next_alpha;
                if finished || next_alpha == 0 {
                    finish_hide(hwnd, ui);
                    return;
                }
                if let (Some(surface), Some(bounds)) = (ui.surface_cache.current(), ui.last_rect) {
                    surface.commit_layered_alpha(
                        hwnd,
                        POINT {
                            x: bounds.left,
                            y: bounds.top,
                        },
                        ui.alpha,
                    );
                }
                return;
            }
        }
        finish_hide(hwnd, ui);
        return;
    }

    let was_hidden = ui.last_rect.is_none();
    let was_fading_out = ui.fading_out;
    ui.fading_out = false;
    if was_hidden || was_fading_out {
        let start_alpha = if was_fading_out {
            ui.alpha
        } else {
            ui.alpha.max(FADE_IN_START_ALPHA)
        };
        if let Some(anim) = FadeAnim::fade_in(start_alpha, now, !ui.reduced_motion) {
            ui.fade_anim = Some(anim);
            ui.alpha = anim.start_alpha();
        } else {
            ui.fade_anim = None;
            ui.alpha = 255;
        }
    } else if let Some(anim) = ui.fade_anim {
        let (next_alpha, finished) = anim.sample(now);
        ui.alpha = next_alpha;
        if finished {
            ui.fade_anim = None;
            ui.alpha = 255;
        }
    }

    let continuous_phase = matches!(
        snapshot.phase,
        VoiceHudPhase::Listening | VoiceHudPhase::Transcribing
    );
    let listening = snapshot.phase == VoiceHudPhase::Listening;
    if snapshot.seq != ui.last_seq {
        ui.waveform = WaveformHistory::new();
        ui.last_seq = snapshot.seq;
    }
    if continuous_phase || force_repaint || was_hidden || was_fading_out {
        ui.waveform
            .update(ui.shared.peak(), listening, ui.reduced_motion);
    }

    let elapsed = now.saturating_duration_since(snapshot.started_at);
    let label = snapshot.phase.label(elapsed);
    let warning = snapshot.phase.is_countdown_warning(elapsed);
    let width_template = snapshot.phase.width_template();

    let (target_bounds, dpi) = place_voice_hud(
        hwnd,
        snapshot,
        &label,
        width_template,
        None,
        Some(&mut ui.font_cache),
    );
    let target_w = (target_bounds.right - target_bounds.left).max(1);
    let dpi_changed = !was_hidden && ui.last_dpi != dpi;
    if was_hidden || dpi_changed || ui.reduced_motion {
        ui.width_anim.snap(target_w);
    } else {
        ui.width_anim.set_target(target_w, now, true);
    }
    let (anim_w, width_moving) = ui.width_anim.sample(now);
    let (bounds, dpi) = if anim_w != target_w {
        place_voice_hud(
            hwnd,
            snapshot,
            &label,
            width_template,
            Some(anim_w),
            Some(&mut ui.font_cache),
        )
    } else {
        (target_bounds, dpi)
    };

    let needs_paint = force_repaint
        || was_hidden
        || was_fading_out
        || continuous_phase
        || width_moving
        || dpi_changed;
    if needs_paint {
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return;
        }
        let w = (bounds.right - bounds.left).max(1);
        let h = (bounds.bottom - bounds.top).max(1);
        if let Some(surface) = ui.surface_cache.acquire(screen, w, h, dpi) {
            paint_voice_hud_cached(
                surface,
                snapshot.phase,
                &label,
                ui.waveform.bars(),
                dpi,
                ui.palette,
                warning,
                Some(&mut ui.font_cache),
            );
            let _ = unsafe { GdiFlush() };
            surface.commit_layered_alpha(
                hwnd,
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
                ui.alpha,
            );
        }
        unsafe { ReleaseDC(None, screen) };
    } else if let Some(surface) = ui.surface_cache.current() {
        surface.commit_layered_alpha(
            hwnd,
            POINT {
                x: bounds.left,
                y: bounds.top,
            },
            ui.alpha,
        );
    }

    let moved = ui.last_rect != Some(bounds);
    if was_hidden || moved || ui.last_dpi != dpi {
        if position_window(hwnd, bounds, None, was_hidden).is_ok() {
            ui.last_rect = Some(bounds);
            ui.last_dpi = dpi;
            set_active_voice_hud_rect(Some(bounds));
        }
    } else {
        set_active_voice_hud_rect(Some(bounds));
    }
    ui.last_phase = snapshot.phase;
    ui.last_rendered_snapshot = Some(snapshot.clone());
}

fn measure_voice_hud(
    dc: HDC,
    label: &str,
    width_template: Option<&str>,
    dpi: u32,
    font_cache: Option<&mut FontCache>,
) -> (i32, i32) {
    let px = |v: i32| scaled(v, dpi);
    let _font = select_font(dc, 13, dpi, font_cache);
    let bars_w = ((WAVEFORM_BARS as f32) * BAR_WIDTH_DIP
        + (WAVEFORM_BARS.saturating_sub(1) as f32) * BAR_GAP_DIP)
        * (dpi as f32 / 96.0);
    let pod_w = px(POD_PAD_DIP) * 2 + px(BADGE_SIZE_DIP) + px(6) + bars_w.ceil() as i32 + px(4);
    let mut text_w = text_width(dc, label);
    if let Some(template) = width_template {
        text_w = text_w.max(text_width(dc, template));
    }
    let width = px(POD_MARGIN_DIP) + pod_w + px(POD_TEXT_GAP_DIP) + text_w + px(RIGHT_PAD_DIP);
    (
        width.clamp(px(HUD_MIN_WIDTH_DIP), px(HUD_MAX_WIDTH_DIP)),
        px(HUD_HEIGHT_DIP),
    )
}

fn place_voice_hud(
    hwnd: HWND,
    snapshot: &HudSnapshot,
    label: &str,
    width_template: Option<&str>,
    override_width: Option<i32>,
    font_cache: Option<&mut FontCache>,
) -> (RECT, u32) {
    let target_hwnd = HWND(snapshot.target.0 as usize as _);
    let mut target_rect = RECT::default();
    let has_target = unsafe { GetWindowRect(target_hwnd, &mut target_rect) }.is_ok();
    let caret = if has_target {
        gui_thread_info(snapshot.target).and_then(|info| caret_rect(info, target_rect, target_hwnd))
    } else {
        None
    };
    let input = caret.or(snapshot.anchor);
    let monitor = unsafe {
        if let Some(r) = input {
            MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST)
        } else if has_target {
            MonitorFromRect(&target_rect, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTONEAREST)
        }
    };
    let work = work_area(monitor).unwrap_or(rect(0, 0, 1920, 1080));
    let (mut dpi, mut dpi_y) = (96u32, 96u32);
    unsafe {
        if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) == monitor {
            dpi = GetDpiForWindow(hwnd).max(96);
        } else {
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        }
    }
    let size = if let Some(w) = override_width {
        (
            w.clamp(
                scaled(HUD_MIN_WIDTH_DIP, dpi),
                scaled(HUD_MAX_WIDTH_DIP, dpi),
            ),
            scaled(HUD_HEIGHT_DIP, dpi),
        )
    } else {
        let dc = unsafe { GetDC(Some(hwnd)) };
        if !dc.is_invalid() {
            let measured = measure_voice_hud(dc, label, width_template, dpi, font_cache);
            unsafe { ReleaseDC(Some(hwnd), dc) };
            measured
        } else {
            (scaled(HUD_MIN_WIDTH_DIP, dpi), scaled(HUD_HEIGHT_DIP, dpi))
        }
    };
    let base_target = if has_target { target_rect } else { work };
    let gap = scaled(8, dpi);
    let bar = default_placement(base_target, input, work, size, gap, scaled(110, dpi));
    let mut obstacles: Vec<RECT> = weasel_candidate_windows(work)
        .into_iter()
        .map(|w| w.rect)
        .collect();
    if let Some(translate_rect) = visible_translate_bar_rect(work) {
        obstacles.push(translate_rect);
    }
    let placed = if obstacles.is_empty() {
        clamp_position((bar.left, bar.top), size, work)
    } else {
        avoid_obstacles(bar, &obstacles, input, work, gap)
    };
    (placed, dpi)
}

#[cfg(test)]
pub(crate) fn paint_voice_hud(
    surface: &mut DibSurface,
    phase: VoiceHudPhase,
    label: &str,
    bars: &[f32; WAVEFORM_BARS],
    dpi: u32,
    palette: ThemePalette,
    countdown_warning: bool,
) {
    paint_voice_hud_cached(
        surface,
        phase,
        label,
        bars,
        dpi,
        palette,
        countdown_warning,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_voice_hud_cached(
    surface: &mut DibSurface,
    phase: VoiceHudPhase,
    label: &str,
    bars: &[f32; WAVEFORM_BARS],
    dpi: u32,
    palette: ThemePalette,
    countdown_warning: bool,
    font_cache: Option<&mut FontCache>,
) {
    let w = surface.width;
    let h = surface.height;
    let full = rect(0, 0, w, h);
    let px = |v: i32| scaled(v, dpi);
    let scale_f = dpi as f32 / 96.0;

    surface.fill_rect(full, palette.surface);

    let pod_margin = px(POD_MARGIN_DIP);
    let pod_pad = px(POD_PAD_DIP);
    let badge_d = px(BADGE_SIZE_DIP);
    let bar_w = BAR_WIDTH_DIP * scale_f;
    let bar_gap = BAR_GAP_DIP * scale_f;
    let bars_total_w =
        WAVEFORM_BARS as f32 * bar_w + (WAVEFORM_BARS.saturating_sub(1) as f32) * bar_gap;
    let pod_left = pod_margin;
    let pod_top = pod_margin;
    let pod_bottom = (h - pod_margin).max(pod_top + badge_d);
    let pod_right = pod_left + pod_pad * 2 + badge_d + px(6) + bars_total_w.ceil() as i32 + px(4);
    let pod_rect = rect(pod_left, pod_top, pod_right.min(w - pod_margin), pod_bottom);
    let pod_r = (pod_rect.bottom - pod_rect.top) as f32 / 2.0;
    let pod_stroke = palette.high_contrast.then_some(palette.border);
    surface.aa_round_rect(pod_rect, pod_r, Some(palette.pod_bg), pod_stroke);

    let badge_cx = (pod_left + pod_pad) as f32 + badge_d as f32 / 2.0;
    let badge_cy = (pod_top + pod_bottom) as f32 / 2.0;
    let (badge_bg, badge_fg) = if phase == VoiceHudPhase::Listening && !countdown_warning {
        (palette.accent, palette.on_accent)
    } else if phase.is_error() {
        (
            palette.status_error,
            crate::translate_hud::readable_text(COLORREF(0x00FF_FFFF), palette.status_error),
        )
    } else {
        (
            palette.status_loading,
            crate::translate_hud::readable_text(COLORREF(0x00FF_FFFF), palette.status_loading),
        )
    };
    surface.aa_circle((badge_cx, badge_cy), badge_d as f32 / 2.0, badge_bg, 1.0);
    paint_mic_icon(surface, badge_cx, badge_cy, badge_d as f32, badge_fg);

    let bars_start_x = (pod_left + pod_pad + badge_d + px(6)) as f32;
    let bar_color = if countdown_warning && !palette.high_contrast {
        palette.status_loading
    } else if phase == VoiceHudPhase::Listening && !palette.high_contrast {
        palette.accent
    } else if phase.is_error() && !palette.high_contrast {
        palette.status_error
    } else {
        palette.pod_btn_fg
    };
    let min_h = BAR_MIN_H_DIP * scale_f;
    let max_h = (BAR_MAX_H_DIP * scale_f).min((pod_bottom - pod_top - px(4)).max(1) as f32);
    for (i, &level) in bars.iter().enumerate() {
        let level = if phase.is_error() || phase == VoiceHudPhase::NoSpeech {
            0.15
        } else {
            level.clamp(0.0, 1.0)
        };
        let bh = min_h + (max_h - min_h) * level;
        let bx = bars_start_x + i as f32 * (bar_w + bar_gap);
        let bar_rect = rect(
            bx.round() as i32,
            (badge_cy - bh / 2.0).round() as i32,
            (bx + bar_w).round() as i32,
            (badge_cy + bh / 2.0).round() as i32,
        );
        surface.aa_round_rect(bar_rect, bar_w / 2.0, Some(bar_color), None);
    }

    let text_left = pod_rect.right + px(POD_TEXT_GAP_DIP);
    let text_right = (w - px(RIGHT_PAD_DIP)).max(text_left);
    if text_right > text_left && !label.is_empty() {
        let _font = select_font(surface.dc, 13, dpi, font_cache);
        unsafe {
            let _ = SetBkMode(surface.dc, TRANSPARENT);
            let _ = SetTextColor(surface.dc, palette.text_primary);
        }
        let mut text_area = rect(text_left, 0, text_right, h);
        draw_text(
            surface.dc,
            label,
            &mut text_area,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER,
        );
    }

    let radius = h as f32 / 2.0;
    let border_w = 1.25 * scale_f.max(1.0);
    surface.apply_capsule_mask(full, radius, border_w, palette.border);
}

fn paint_mic_icon(surface: &mut DibSurface, cx: f32, cy: f32, size: f32, color: COLORREF) {
    let s = size / 24.0;
    let pt = |x: f32, y: f32| (cx + (x - 12.0) * s, cy + (y - 12.0) * s);
    let cap = rect(
        (cx - 2.6 * s).round() as i32,
        (cy - 6.8 * s).round() as i32,
        (cx + 2.6 * s).round() as i32,
        (cy + 1.2 * s).round() as i32,
    );
    surface.aa_round_rect(cap, 2.6 * s, Some(color), None);
    let stroke = (1.55 * s).max(1.1);
    let cradle_cy = cy - 0.8 * s;
    let r = 4.8 * s;
    let steps = 8usize;
    let mut prev = (cx + r, cradle_cy);
    for i in 1..=steps {
        let angle = std::f32::consts::PI * (i as f32 / steps as f32);
        let next = (cx + r * angle.cos(), cradle_cy + r * angle.sin());
        surface.aa_segment(prev, next, stroke, color);
        prev = next;
    }
    surface.aa_segment(pt(12.0, 16.0), pt(12.0, 18.8), stroke, color);
    surface.aa_segment(pt(9.0, 18.8), pt(15.0, 18.8), stroke, color);
}

fn visible_translate_bar_rect(work: RECT) -> Option<RECT> {
    let hwnd = unsafe { FindWindowW(TRANSLATE_BAR_CLASS, None) }.ok()?;
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return None;
    }
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    (r.right > r.left
        && r.bottom > r.top
        && r.left < work.right
        && r.right > work.left
        && r.top < work.bottom
        && r.bottom > work.top)
        .then_some(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate_hud::{ThemePalette, rect};
    use windows::Win32::Graphics::Gdi::GetDC;

    impl DibSurface {
        fn new_test(width: i32, height: i32) -> Self {
            let screen = unsafe { GetDC(None) };
            let surface = Self::compatible(screen, width, height);
            unsafe { ReleaseDC(None, screen) };
            surface.expect("create DIB surface")
        }
    }

    #[test]
    fn voice_hud_renders_capsule_across_dpis_states_and_palettes() {
        let palettes = [
            ThemePalette::from_hud_rgb(crate::theme::ThemeRegistry::builtins_only().hud_rgb_for(
                crate::theme::DEFAULT_UI_THEME,
                crate::theme::UiColorMode::Light,
            )),
            ThemePalette::from_hud_rgb(crate::theme::ThemeRegistry::builtins_only().hud_rgb_for(
                crate::theme::DEFAULT_UI_THEME,
                crate::theme::UiColorMode::Dark,
            )),
            ThemePalette::high_contrast(
                crate::translate_hud::rgb(0, 0, 0),
                crate::translate_hud::rgb(255, 255, 255),
                crate::translate_hud::rgb(255, 255, 0),
                crate::translate_hud::rgb(0, 0, 0),
                crate::translate_hud::rgb(192, 192, 192),
            ),
        ];
        let bars = [0.22, 0.48, 0.76, 0.94, 0.72, 0.46, 0.24];
        for dpi in [96u32, 144, 192] {
            for phase in [
                VoiceHudPhase::Listening,
                VoiceHudPhase::Transcribing,
                VoiceHudPhase::ModelMissing,
                VoiceHudPhase::MicError,
                VoiceHudPhase::NoSpeech,
                VoiceHudPhase::InjectError,
            ] {
                let elapsed = if phase == VoiceHudPhase::Listening {
                    std::time::Duration::from_secs(52)
                } else {
                    std::time::Duration::from_secs(12)
                };
                let label = phase.label(elapsed);
                let warning = phase.is_countdown_warning(elapsed);
                let w = scaled(HUD_MIN_WIDTH_DIP + 40, dpi);
                let h = scaled(HUD_HEIGHT_DIP, dpi);
                for palette in palettes {
                    let mut surface = DibSurface::new_test(w, h);
                    paint_voice_hud(&mut surface, phase, &label, &bars, dpi, palette, warning);
                    let pixels = surface.pixels_mut();
                    // Capsule corners must be completely transparent.
                    assert_eq!(pixels[0] >> 24, 0);
                    assert_eq!(pixels[(w - 1) as usize] >> 24, 0);
                    assert_eq!(pixels[((h - 1) * w) as usize] >> 24, 0);
                    assert_eq!(pixels[(h * w - 1) as usize] >> 24, 0);
                    // Interior must contain opaque ink pixels.
                    assert!(pixels[(h / 2 * w + w / 2) as usize] >> 24 == 255);
                }
            }
        }
    }

    #[test]
    fn voice_hud_avoids_weasel_and_translate_rects() {
        let work = rect(0, 0, 1920, 1080);
        let target = rect(100, 100, 1200, 900);
        let caret = rect(300, 500, 302, 520);
        let size = (200, 38);
        let bar = default_placement(target, Some(caret), work, size, 8, 110);
        let obstacles = [
            bar,
            rect(bar.left, bar.top + 46, bar.right, bar.bottom + 46),
        ];
        let placed = avoid_obstacles(bar, &obstacles, Some(caret), work, 8);
        assert!(placed.left >= work.left && placed.right <= work.right);
        assert!(placed.top >= work.top && placed.bottom <= work.bottom);
        for obs in obstacles {
            let overlap_w = (placed.right.min(obs.right) - placed.left.max(obs.left)).max(0);
            let overlap_h = (placed.bottom.min(obs.bottom) - placed.top.max(obs.top)).max(0);
            assert_eq!(overlap_w * overlap_h, 0);
        }
    }
}
