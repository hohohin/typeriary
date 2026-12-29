use std::{
    mem::size_of,
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, POINT, RECT},
        Graphics::Gdi::{
            ClientToScreen, GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromPoint, MonitorFromRect,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize, SAFEARRAY,
            },
            Ole::*,
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
            Variant::VT_R8,
        },
        UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
    },
    core::{BOOL, PWSTR},
};

use crate::layout::{Anchors, Rect, WorkArea};

#[derive(Clone, Copy, Debug)]
pub(crate) struct FocusTarget {
    pub window: HWND,
    pub control: Option<HWND>,
    thread: u32,
    pub process: u32,
}

impl FocusTarget {
    pub fn capture() -> Option<Self> {
        let window = unsafe { GetForegroundWindow() };
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        if thread == 0 {
            return None;
        }
        let control = gui_info(thread)
            .map(|info| info.hwndFocus)
            .filter(|&control| {
                !control.is_invalid() && unsafe { GetAncestor(control, GA_ROOT) } == window
            });
        Some(Self {
            window,
            control,
            thread,
            process,
        })
    }

    fn is_current_window(self) -> bool {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(self.window, Some(&mut process)) };
        self.thread == thread && self.process == process
    }

    pub fn has_focus(self) -> bool {
        self.is_current_window()
            && unsafe { GetForegroundWindow() } == self.window
            && self.control.is_none_or(|control| {
                gui_info(self.thread).is_some_and(|info| info.hwndFocus == control)
            })
    }

    pub fn restore_from(self, panel: HWND) -> bool {
        if self.has_focus() {
            return true;
        }
        let foreground = unsafe { GetForegroundWindow() };
        if !self.is_current_window() || (foreground != panel && foreground != self.window) {
            return false;
        }
        if foreground == panel {
            let _ = unsafe { SetForegroundWindow(self.window) };
        }
        let deadline = Instant::now() + Duration::from_millis(160);
        loop {
            if self.has_focus() {
                return true;
            }
            let foreground = unsafe { GetForegroundWindow() };
            if (foreground != self.window && foreground != panel) || Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(8));
        }
    }
}

fn gui_info(thread: u32) -> Option<GUITHREADINFO> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some(info)
}

pub(crate) fn window_rect(window: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    control_rect(rect)
}

fn control_rect(rect: RECT) -> Option<Rect> {
    (rect.right > rect.left && rect.bottom > rect.top).then_some(Rect::new(
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
    ))
}

pub(crate) fn mouse_position() -> Option<Rect> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some(Rect::point(point.x, point.y))
}

fn native_caret(info: GUITHREADINFO) -> Option<Rect> {
    let hwnd = info.hwndCaret;
    if hwnd.is_invalid()
        || info.hwndFocus.is_invalid()
        || (hwnd != info.hwndFocus && !unsafe { IsChild(info.hwndFocus, hwnd) }.as_bool())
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
    // rcCaret uses the caret window's logical client coordinate space.
    let context = unsafe { GetWindowDpiAwarenessContext(hwnd) };
    let old_context = unsafe { SetThreadDpiAwarenessContext(context) };
    if old_context.0.is_null() {
        return None;
    }
    let mapped = unsafe {
        ClientToScreen(hwnd, &mut start).as_bool() && ClientToScreen(hwnd, &mut end).as_bool()
    };
    unsafe { SetThreadDpiAwarenessContext(old_context) };
    if !mapped
        || !unsafe {
            LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut start).as_bool()
                && LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut end).as_bool()
        }
    {
        return None;
    }
    Some(Rect::new(start.x, start.y, end.x.max(start.x), end.y))
}

#[derive(Default)]
struct AutomationRects {
    caret: Option<Rect>,
    selection: Option<Rect>,
    control: Option<Rect>,
}

struct AutomationRequest {
    foreground: usize,
    reply: mpsc::Sender<AutomationRects>,
}

pub(crate) struct AnchorProbe {
    worker: SyncSender<AutomationRequest>,
}

impl AnchorProbe {
    pub fn new() -> std::io::Result<Self> {
        // UIA may call into a slow provider. Keep those calls off the window thread and bound the queue.
        let (worker, requests) = mpsc::sync_channel::<AutomationRequest>(1);
        let (ready, started) = mpsc::channel();
        thread::Builder::new()
            .name("recall-uia".into())
            .spawn(move || {
                let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                    .ok()
                    .is_ok();
                let automation: Option<IUIAutomation> = if initialized {
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()
                } else {
                    None
                };
                let _ = ready.send(());
                while let Ok(request) = requests.recv() {
                    let rects = automation
                        .as_ref()
                        .and_then(|automation| automation_rects(automation, request.foreground))
                        .unwrap_or_default();
                    let _ = request.reply.send(rects);
                }
                drop(automation);
                if initialized {
                    unsafe { CoUninitialize() };
                }
            })?;
        // This wait is bounded even if the automation broker is slow to initialize.
        let _ = started.recv_timeout(Duration::from_millis(120));
        Ok(Self { worker })
    }

    pub fn read(&self, target: FocusTarget) -> Anchors {
        let native_caret = gui_info(target.thread).and_then(native_caret);
        // Never touch UIA on processes with fragile Qt/CEF accessibility bridges (e.g. DingTalk).
        let automation = if is_uia_excluded_pid(target.process) {
            AutomationRects::default()
        } else {
            let (reply, response) = mpsc::channel();
            // A one-element queue accommodates the worker returning from its previous request.
            if self
                .worker
                .try_send(AutomationRequest {
                    foreground: target.window.0 as usize,
                    reply,
                })
                .is_ok()
            {
                response
                    .recv_timeout(Duration::from_millis(110))
                    .unwrap_or_default()
            } else {
                AutomationRects::default()
            }
        };
        Anchors {
            caret: native_caret.or(automation.caret).or(automation.selection),
            focused_control: automation
                .control
                .or_else(|| target.control.and_then(window_rect)),
            mouse: mouse_position(),
        }
    }
}

fn is_uia_excluded_pid(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let base = path
            .trim()
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(base.as_str(), "dingtalk.exe" | "dingtalklauncher.exe")
    }
}

fn automation_rects(automation: &IUIAutomation, foreground: usize) -> Option<AutomationRects> {
    if unsafe { GetForegroundWindow() }.0 as usize != foreground {
        return None;
    }
    let element = unsafe { automation.GetFocusedElement() }.ok()?;
    let control = unsafe { element.CurrentBoundingRectangle() }
        .ok()
        .and_then(control_rect);
    let caret =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
            .ok()
            .and_then(|pattern| {
                let mut active = BOOL(0);
                let range = unsafe { pattern.GetCaretRange(&mut active) }.ok()?;
                active
                    .as_bool()
                    .then(|| caret_from_text_range(&range))
                    .flatten()
            });
    let selection = if caret.is_none() {
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            .ok()
            .and_then(|pattern| {
                let ranges = unsafe { pattern.GetSelection() }.ok()?;
                let length = unsafe { ranges.Length() }.ok()?;
                (0..length)
                    .rev()
                    .filter_map(|index| unsafe { ranges.GetElement(index) }.ok())
                    .find_map(|range| caret_from_text_range(&range))
            })
    } else {
        None
    };
    (unsafe { GetForegroundWindow() }.0 as usize == foreground).then_some(AutomationRects {
        caret,
        selection,
        control,
    })
}

struct Array(*mut SAFEARRAY);

impl Drop for Array {
    fn drop(&mut self) {
        let _ = unsafe { SafeArrayDestroy(self.0) };
    }
}

fn caret_from_text_range(range: &IUIAutomationTextRange) -> Option<Rect> {
    let end = TextPatternRangeEndpoint_End;
    let start = TextPatternRangeEndpoint_Start;
    if unsafe { range.CompareEndpoints(start, range, end) }.ok()? != 0 {
        return range_edge(range, end);
    }
    // UIA reports no bounding rectangles for a collapsed range. Use the edge of
    // a neighboring character to approximate the caret in provider-only controls.
    [(end, start, 1), (start, end, -1)]
        .into_iter()
        .find_map(|(move_end, edge, step)| {
            let adjacent = unsafe { range.Clone() }.ok()?;
            let moved =
                unsafe { adjacent.MoveEndpointByUnit(move_end, TextUnit_Character, step) }.ok()?;
            (moved == step)
                .then(|| range_edge(&adjacent, edge))
                .flatten()
        })
}

fn range_edge(range: &IUIAutomationTextRange, endpoint: TextPatternRangeEndpoint) -> Option<Rect> {
    let raw = unsafe { range.GetBoundingRectangles() }.ok()?;
    if raw.is_null() {
        return None;
    }
    let array = Array(raw);
    if unsafe { SafeArrayGetDim(array.0) } != 1
        || unsafe { SafeArrayGetVartype(array.0) }.ok()? != VT_R8
    {
        return None;
    }
    let low = unsafe { SafeArrayGetLBound(array.0, 1) }.ok()?;
    let high = unsafe { SafeArrayGetUBound(array.0, 1) }.ok()?;
    if high.checked_sub(low)? < 3 {
        return None;
    }
    let end = endpoint == TextPatternRangeEndpoint_End;
    let first = if end { high.checked_sub(3)? } else { low };
    let mut bounds = [0.0f64; 4];
    for (index, slot) in (first..=first.checked_add(3)?).zip(&mut bounds) {
        unsafe { SafeArrayGetElement(array.0, &index, (slot as *mut f64).cast()) }.ok()?;
    }
    let [left, top, width, height] = bounds;
    if height <= 0.0 || width < 0.0 || !bounds.iter().all(|v| v.is_finite()) {
        return None;
    }
    let x = if end { left + width } else { left }.round() as i32;
    Some(Rect::new(
        x,
        top.floor() as i32,
        x,
        (top + height).ceil() as i32,
    ))
}

pub(crate) fn work_area(anchor: Rect) -> windows::core::Result<WorkArea> {
    let monitor = if anchor.width() > 0 && anchor.height() > 0 {
        let raw = RECT {
            left: anchor.left,
            top: anchor.top,
            right: anchor.right,
            bottom: anchor.bottom,
        };
        unsafe { MonitorFromRect(&raw, MONITOR_DEFAULTTONEAREST) }
    } else {
        unsafe {
            MonitorFromPoint(
                POINT {
                    x: anchor.left,
                    y: anchor.top,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        }
    };
    monitor_work_area(monitor)
}

fn monitor_work_area(monitor: HMONITOR) -> windows::core::Result<WorkArea> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }.ok()?;
    let rect = control_rect(info.rcWork)
        .ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    let dpi = if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
        .is_ok()
        && dpi_x > 0
    {
        dpi_x
    } else {
        96
    };
    Ok(WorkArea { rect, dpi })
}
