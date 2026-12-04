use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PWSTR};

use crate::crop::{Rect, WindowRect};

const WECHAT_CLASS: &str = "Qt51514QWindowIcon";
pub const DEFAULT_PROCESS: &str = "weixin.exe";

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

fn process_name(pid: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    let result = unsafe {
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        result
    };
    result.ok()?;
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
    if class_name != WECHAT_CLASS || !eligible(hwnd) {
        return None;
    }
    let pid = window_pid(hwnd);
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
