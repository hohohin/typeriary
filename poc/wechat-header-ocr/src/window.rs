use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, GetThreadDpiAwarenessContext,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindow,
    GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Error, PWSTR};

use crate::crop::{Rect, WindowRect};

const WECHAT_CLASS: &str = "Qt51514QWindowIcon";
pub const DEFAULT_PROCESS: &str = "weixin.exe";

/// Uses physical desktop coordinates on the current thread until dropped.
#[must_use]
pub struct PerMonitorDpi(Option<DPI_AWARENESS_CONTEXT>);

impl PerMonitorDpi {
    pub fn enter() -> windows::core::Result<Self> {
        let target = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        if unsafe { AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), target) }.as_bool()
        {
            return Ok(Self(None));
        }
        let previous = unsafe { SetThreadDpiAwarenessContext(target) };
        if previous.0.is_null() {
            return Err(Error::from_win32());
        }
        Ok(Self(Some(previous)))
    }
}

impl Drop for PerMonitorDpi {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            unsafe { SetThreadDpiAwarenessContext(previous) };
        }
    }
}

pub struct Window {
    pub hwnd: HWND,
    pub pid: u32,
    pub process_name: String,
    pub class_name: String,
}

impl Window {
    pub fn geometry(&self) -> Option<(WindowRect, u32)> {
        if window_pid(self.hwnd) != self.pid || !eligible(self.hwnd) {
            return None;
        }
        let bounds = bounds(self.hwnd)?;
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let minimized = unsafe { IsIconic(self.hwnd).as_bool() };
        (dpi != 0).then_some((WindowRect { bounds, minimized }, dpi))
    }

    pub fn is_foreground(&self) -> bool {
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    pub fn foreground_geometry(&self) -> Option<(WindowRect, u32)> {
        if !self.is_foreground() {
            return None;
        }
        let geometry = self.geometry()?;
        (!geometry.0.minimized && self.is_foreground()).then_some(geometry)
    }
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

pub fn eligible(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
            || GetWindow(hwnd, GW_OWNER).is_ok()
        {
            return false;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        );
        cloaked == 0
    }
}

fn bounds(hwnd: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some(Rect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    })
}

fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

pub fn is_main_wechat_title(title: &str) -> bool {
    matches!(title, "微信" | "WeChat")
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn integrity_level(process: HANDLE) -> windows::core::Result<u32> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = OwnedHandle(token);
        let mut bytes = 0;
        let _ = GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut bytes);
        if (bytes as usize) < size_of::<TOKEN_MANDATORY_LABEL>() || bytes > 4096 {
            return Err(Error::from(E_FAIL));
        }
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(buffer.as_slice()) as u32,
            &mut bytes,
        )?;
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        if !IsValidSid(label.Label.Sid).as_bool() {
            return Err(Error::from(E_FAIL));
        }
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        if count == 0 {
            return Err(Error::from(E_FAIL));
        }
        Ok(*GetSidSubAuthority(label.Label.Sid, u32::from(count - 1)))
    }
}

fn is_accessible_integrity(pid: u32) -> bool {
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    let process = OwnedHandle(process);
    let Ok(target) = integrity_level(process.0) else {
        return false;
    };
    let Ok(current) = integrity_level(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    target <= current
}

fn process_name(pid: u32) -> Option<String> {
    let process =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    let path = String::from_utf16_lossy(&path[..len as usize]);
    Path::new(&path)
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_owned)
}

pub fn foreground_wechat(process: &str) -> Option<Window> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let class_name = class_name(hwnd);
    if class_name != WECHAT_CLASS || !eligible(hwnd) || !is_main_wechat_title(&window_title(hwnd)) {
        return None;
    }
    let pid = window_pid(hwnd);
    if !is_accessible_integrity(pid) {
        return None;
    }
    let process_name = process_name(pid)?;
    if !process_name.eq_ignore_ascii_case(process) {
        return None;
    }
    Some(Window {
        hwnd,
        pid,
        process_name,
        class_name,
    })
}

pub fn find_window(
    process: &str,
    require_wechat_class: bool,
) -> windows::core::Result<Option<Window>> {
    let mut windows = Vec::<HWND>::new();
    unsafe extern "system" fn collect(hwnd: HWND, context: LPARAM) -> BOOL {
        // EnumWindows calls back synchronously with the vector supplied below.
        unsafe { (&mut *(context.0 as *mut Vec<HWND>)).push(hwnd) };
        BOOL(1)
    }
    unsafe {
        EnumWindows(
            Some(collect),
            LPARAM((&mut windows as *mut Vec<HWND>) as isize),
        )?
    };

    let foreground = unsafe { GetForegroundWindow() };
    let mut names = HashMap::new();
    let best = windows
        .into_iter()
        .filter_map(|hwnd| {
            if !eligible(hwnd) {
                return None;
            }
            let class_name = class_name(hwnd);
            let is_wechat = class_name == WECHAT_CLASS;
            if require_wechat_class && !is_wechat {
                return None;
            }
            if is_wechat && !is_main_wechat_title(&window_title(hwnd)) {
                return None;
            }
            let pid = window_pid(hwnd);
            let process_name = names
                .entry(pid)
                .or_insert_with(|| process_name(pid))
                .as_ref()?;
            if !process_name.eq_ignore_ascii_case(process) {
                return None;
            }
            let rect = bounds(hwnd)?;
            let area = i64::from(rect.width()?) * i64::from(rect.height()?);
            let rank = (is_wechat, area, hwnd == foreground);
            Some((
                rank,
                Window {
                    hwnd,
                    pid,
                    process_name: process_name.clone(),
                    class_name,
                },
            ))
        })
        .max_by_key(|(rank, _)| *rank);
    Ok(best.map(|(_, window)| window))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_wechat_title_matches_only_exact_localized_titles() {
        for title in ["微信", "WeChat"] {
            assert!(is_main_wechat_title(title));
        }
        for title in [
            "图片和视频",
            "微信发送给",
            "Weixin",
            "",
            "微信 ",
            "wechat",
            "WeChat Preview",
        ] {
            assert!(!is_main_wechat_title(title), "accepted {title:?}");
        }
    }

    #[test]
    fn per_monitor_dpi_accepts_an_existing_context_and_restores_it() {
        let original = unsafe { GetThreadDpiAwarenessContext() };
        {
            let _outer = PerMonitorDpi::enter().unwrap();
            let _inner = PerMonitorDpi::enter().unwrap();
            let active = unsafe { GetThreadDpiAwarenessContext() };
            let target = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
            assert!(unsafe { AreDpiAwarenessContextsEqual(active, target) }.as_bool());
        }
        let restored = unsafe { GetThreadDpiAwarenessContext() };
        assert!(unsafe { AreDpiAwarenessContextsEqual(original, restored) }.as_bool());
    }

    #[test]
    fn integrity_check_allows_current_process_and_fails_closed_for_invalid_pid() {
        let current = integrity_level(unsafe { GetCurrentProcess() }).unwrap();
        assert!(current > 0);
        assert!(is_accessible_integrity(std::process::id()));
        assert!(!is_accessible_integrity(0));
    }
}
