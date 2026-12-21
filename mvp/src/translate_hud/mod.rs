mod placement;
mod state;
mod surface;
mod window;

#[cfg(test)]
mod tests;

use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::Gdi::{DRAW_TEXT_FORMAT, DT_EDITCONTROL, DT_WORDBREAK},
        UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
            WM_APP,
        },
    },
    core::{BOOL, PCWSTR, w},
};

pub use crate::daemon::TranslatePauseSnapshot;
pub(crate) use placement::{
    avoid_obstacles, caret_rect, clamp_position, default_placement, weasel_candidate_visible,
    weasel_candidate_windows, work_area,
};
pub use state::{TranslateCoordinator, TranslatePauseScope, TranslatePauseState};
pub(crate) use surface::{
    DibSurface, FontCache, SurfaceCache, ThemePalette, draw_text, readable_text, select_font,
    text_width,
};
#[cfg(test)]
pub(crate) use surface::rgb;
pub(crate) use typeriary_poc_hud_win::win_clipboard::OpenClipboardGuard;
pub(crate) use window::position_window;

pub(super) const MIN_CARD_WIDTH: i32 = 280;
pub(super) const MAX_CARD_WIDTH: i32 = 520;
pub(super) const WEASEL_CARET_CLEARANCE_DIP: i32 = 48;
pub(super) const MIN_CARD_HEIGHT: i32 = 38;
pub(super) const MAX_CARD_HEIGHT: i32 = 148;
pub(super) const PAD_X: i32 = 12;
pub(super) const PAD_Y: i32 = 9;
pub(super) const STATUS_DOT: i32 = 7;
pub(super) const STATUS_W: i32 = 12;
pub(super) const STATUS_GAP: i32 = 8;
pub(super) const DIVIDER_GAP: i32 = 10;
pub(super) const ICON_SIZE: i32 = 24;
pub(super) const ICON_GAP: i32 = 4;
pub(super) const PRIMARY_GAP: i32 = 6;
pub(super) const TOOL_COUNT: usize = 6;
pub(super) const POD_MARGIN: i32 = 4;
pub(super) const POD_PAD: i32 = 3;
pub(super) const ACTION_ROW_HEIGHT: i32 = 38;
pub(super) const SCROLLBAR_W: i32 = 6;
pub(super) const FADE_H: i32 = 14;
pub(super) const BODY_FLAGS: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0);

pub(crate) const CLASS: PCWSTR = w!("TyperiaryTranslateBar");
pub(super) const TOOLTIP_CLASS: PCWSTR = w!("TyperiaryTranslateTooltip");
pub(super) const MENU_CLASS: PCWSTR = w!("TyperiaryTranslateMenu");
// winuser.h defines this message; windows-rs exports it under UI::Controls.
pub(super) const WM_MOUSELEAVE: u32 = 0x02a3;
pub(super) const TIMER_ID: usize = 1;
pub(super) const TICK_ACTIVE_MS: u32 = 33;
pub(super) const TICK_IDLE_MS: u32 = 100;
pub(super) const WM_DRAFT_CHANGED: u32 = WM_APP + 1;
pub(super) const WM_THEME_REFRESH: u32 = WM_APP + 2;
pub(super) const TOOLTIP_DELAY: Duration = Duration::from_millis(250);
pub(super) const RESIZE_ANIM_MS: f32 = 150.0;
pub(super) const THINK_PULSE_PERIOD_MS: f32 = 1400.0;

pub(super) fn hwnd(raw: usize) -> HWND {
    HWND(raw as _)
}

pub(crate) fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

pub(crate) fn scaled(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

pub(super) fn unscaled(value: i32, dpi: u32) -> i32 {
    let dpi = dpi.max(96) as i32;
    (value * 96 + dpi / 2) / dpi
}

pub(super) fn mul_div(a: i32, b: i32, divisor: i32) -> i32 {
    ((i64::from(a) * i64::from(b) + i64::from(divisor / 2)) / i64::from(divisor)) as i32
}

pub(super) fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

pub(super) fn client_area_animations_enabled() -> bool {
    let mut enabled = BOOL::default();
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
        && enabled.as_bool()
}
