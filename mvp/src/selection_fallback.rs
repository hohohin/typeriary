use std::{
    cell::RefCell,
    mem::size_of,
    sync::mpsc::{self, Receiver, Sender, SyncSender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use typeriary_poc_hud_win::win_clipboard::ClipboardProbeSnapshot;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetDoubleClickTime, INPUT, INPUT_0, INPUT_KEYBOARD,
            KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_C,
            VK_CONTROL, VK_LBUTTON, VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            CURSOR_SHOWING, CURSORINFO, CallNextHookEx, DispatchMessageW, GA_ROOT, GetAncestor,
            GetCursorInfo, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId,
            HCURSOR, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
            LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, LoadCursorW, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
            PeekMessageW, PostThreadMessageW, SM_CXDOUBLECLK, SM_CYDOUBLECLK, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP,
            WM_QUIT, WindowFromPoint,
        },
    },
};

use crate::rime_pipe::{AnchorRect, WindowKey, foreground_window};

pub(crate) const DRAG_THRESHOLD_PX: i32 = 8;
pub(crate) const DOUBLE_CLICK_MIN_SLOP_PX: i32 = 6;
pub(crate) const SETTLE_UIA_EXCLUDED: Duration = Duration::from_millis(55);
pub(crate) const SETTLE_UIA_ENABLED: Duration = Duration::from_millis(170);
pub(crate) const SHIFT_RELEASE_WAIT_MAX: Duration = Duration::from_millis(500);

const COPY_POLL_INTERVAL: Duration = Duration::from_millis(10);
const COPY_POLL_TIMEOUT: Duration = Duration::from_millis(120);
const COPY_FORMAT_GRACE: Duration = Duration::from_millis(25);
const SELECTION_PROBE_TAG: usize = 0x5459_4350;

/// Processes where synthetic `Ctrl+C` fallback probing must NEVER run:
/// - Terminals / shells / SSH clients (`Ctrl+C` sends `SIGINT`).
/// - IDEs / code editors with integrated terminals or empty-selection copy-whole-line behavior.
/// - File managers (`Ctrl+C` copies selected files onto the clipboard).
/// - Remote desktop / VM clients (`Ctrl+C` crosses into remote hosts or remote shells).
/// - Spreadsheets (`Ctrl+C` activates marching-ants copy mode and copies huge ranges).
/// - Graphics / 3D / CAD tools (`Ctrl+C` clones heavy scene/layer objects).
const CLIPBOARD_PROBE_EXCLUDED_PROCESSES: &[&str] = &[
    // Terminals, shells, SSH clients
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "conhost.exe",
    "windowsterminal.exe",
    "wt.exe",
    "openconsole.exe",
    "mintty.exe",
    "bash.exe",
    "sh.exe",
    "zsh.exe",
    "wsl.exe",
    "git-bash.exe",
    "alacritty.exe",
    "wezterm-gui.exe",
    "wezterm.exe",
    "kitty.exe",
    "hyper.exe",
    "tabby.exe",
    "terminus.exe",
    "rio.exe",
    "warp.exe",
    "putty.exe",
    "xshell.exe",
    "xshellcore.exe",
    "securecrt.exe",
    "mobaxterm.exe",
    "mobaxterm_personal.exe",
    "termius.exe",
    "finalshell.exe",
    "electerm.exe",
    "windterm.exe",
    "conemu.exe",
    "conemu64.exe",
    "cmder.exe",
    // IDEs and code editors with integrated terminals / copy-line-on-empty-selection
    "code.exe",
    "code - insiders.exe",
    "cursor.exe",
    "windsurf.exe",
    "trae.exe",
    "antigravity.exe",
    "devenv.exe",
    "zed.exe",
    "idea64.exe",
    "pycharm64.exe",
    "webstorm64.exe",
    "clion64.exe",
    "goland64.exe",
    "rider64.exe",
    "rustrover64.exe",
    "phpstorm64.exe",
    "datagrip64.exe",
    "studio64.exe",
    "sublime_text.exe",
    // File managers
    "explorer.exe",
    "totalcmd.exe",
    "totalcmd64.exe",
    "dopus.exe",
    "files.exe",
    "onecommander.exe",
    // Remote desktop & VM viewers
    "mstsc.exe",
    "vmware.exe",
    "vmware-vmx.exe",
    "virtualboxvm.exe",
    "vmconnect.exe",
    "todesk.exe",
    "sunloginclient.exe",
    "teamviewer.exe",
    "anydesk.exe",
    "parsec.exe",
    "rustdesk.exe",
    "moonlight.exe",
    // Spreadsheets
    "excel.exe",
    "et.exe",
    // Graphics / 3D / CAD
    "photoshop.exe",
    "illustrator.exe",
    "afterfx.exe",
    "blender.exe",
    "acad.exe",
    "solidworks.exe",
    "figma.exe",
    "sketchup.exe",
    "clipstudiopaint.exe",
    "krita.exe",
];

pub(crate) fn is_clipboard_probe_excluded_process(process_name: &str) -> bool {
    let base = process_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(process_name)
        .trim()
        .to_ascii_lowercase();
    CLIPBOARD_PROBE_EXCLUDED_PROCESSES.contains(&base.as_str())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MouseModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub win: bool,
}

impl MouseModifiers {
    fn has_non_shift(self) -> bool {
        self.ctrl || self.alt || self.win
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseButtonKind {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MouseButtonEvent {
    pub kind: MouseButtonKind,
    pub at: Instant,
    pub pt: (i32, i32),
    pub hit_window: WindowKey,
    pub hit_rect: Option<AnchorRect>,
    pub fg_window: WindowKey,
    pub fg_rect: Option<AnchorRect>,
    pub cursor_pid: u32,
    pub own_pid: u32,
    pub dpi: u32,
    pub modifiers: MouseModifiers,
    pub resize_or_no_cursor: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionProbeRequest {
    pub window: WindowKey,
    pub anchor: AnchorRect,
    pub released_at: Instant,
    pub wait_for_shift: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseSelectionAction {
    None,
    ClearFallback,
    ScheduleProbe(SelectionProbeRequest),
}

#[derive(Clone, Copy, Debug)]
struct DownState {
    pt: (i32, i32),
    window: WindowKey,
    rect: Option<AnchorRect>,
    disqualified: bool,
}

#[derive(Clone, Copy, Debug)]
struct ClickRecord {
    at: Instant,
    pt: (i32, i32),
    window: WindowKey,
}

/// Pure gesture recognizer for mouse text selection (drag, double/triple click, Shift+Click).
/// Rejects window moves/resizes, modified clicks, and clicks on Typeriary's own HUD.
pub(crate) struct MouseSelectionMachine {
    down: Option<DownState>,
    last_click: Option<ClickRecord>,
    double_click_time: Duration,
    double_click_slop: (i32, i32),
}

impl MouseSelectionMachine {
    pub(crate) fn from_system_metrics() -> Self {
        let dbl_ms = unsafe { GetDoubleClickTime() };
        let double_click_time = Duration::from_millis(u64::from(dbl_ms.clamp(200, 1200)));
        let cx = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) }
            .abs()
            .max(DOUBLE_CLICK_MIN_SLOP_PX);
        let cy = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) }
            .abs()
            .max(DOUBLE_CLICK_MIN_SLOP_PX);
        Self::new(double_click_time, (cx, cy))
    }

    pub(crate) fn new(double_click_time: Duration, double_click_slop: (i32, i32)) -> Self {
        Self {
            down: None,
            last_click: None,
            double_click_time,
            double_click_slop: (
                double_click_slop.0.max(DOUBLE_CLICK_MIN_SLOP_PX),
                double_click_slop.1.max(DOUBLE_CLICK_MIN_SLOP_PX),
            ),
        }
    }

    pub(crate) fn handle(&mut self, ev: MouseButtonEvent) -> MouseSelectionAction {
        match ev.kind {
            MouseButtonKind::Down => {
                // Clicking or dragging Typeriary's own Translate HUD must not clear selection.
                if ev.cursor_pid != 0 && ev.cursor_pid == ev.own_pid {
                    self.down = None;
                    return MouseSelectionAction::None;
                }
                if ev.hit_window.0 == 0 || ev.hit_window.1 == 0 || ev.hit_window.1 == ev.own_pid {
                    self.down = None;
                    return MouseSelectionAction::ClearFallback;
                }
                let disqualified = ev.modifiers.has_non_shift() || ev.resize_or_no_cursor;
                self.down = Some(DownState {
                    pt: ev.pt,
                    window: ev.hit_window,
                    rect: ev.hit_rect,
                    disqualified,
                });
                MouseSelectionAction::ClearFallback
            }
            MouseButtonKind::Up => {
                let Some(down) = self.down.take() else {
                    return MouseSelectionAction::None;
                };
                if down.disqualified || ev.modifiers.has_non_shift() || ev.resize_or_no_cursor {
                    self.last_click = None;
                    return MouseSelectionAction::ClearFallback;
                }
                if ev.fg_window.0 == 0
                    || ev.fg_window.1 == 0
                    || ev.fg_window.1 == ev.own_pid
                    || down.window != ev.fg_window
                    || down.rect.is_none()
                    || down.rect != ev.fg_rect
                {
                    self.last_click = None;
                    return MouseSelectionAction::ClearFallback;
                }

                let dx = (ev.pt.0 - down.pt.0).abs();
                let dy = (ev.pt.1 - down.pt.1).abs();
                if dx >= DRAG_THRESHOLD_PX || dy >= DRAG_THRESHOLD_PX {
                    self.last_click = None;
                    return MouseSelectionAction::ScheduleProbe(SelectionProbeRequest {
                        window: ev.fg_window,
                        anchor: drag_anchor_rect(down.pt, ev.pt, ev.dpi),
                        released_at: ev.at,
                        wait_for_shift: ev.modifiers.shift,
                    });
                }

                if ev.cursor_pid != ev.fg_window.1 {
                    self.last_click = None;
                    return MouseSelectionAction::ClearFallback;
                }

                let is_multi_click = self.last_click.is_some_and(|prev| {
                    prev.window == ev.fg_window
                        && ev.at.saturating_duration_since(prev.at) <= self.double_click_time
                        && (ev.pt.0 - prev.pt.0).abs() <= self.double_click_slop.0
                        && (ev.pt.1 - prev.pt.1).abs() <= self.double_click_slop.1
                });
                self.last_click = Some(ClickRecord {
                    at: ev.at,
                    pt: ev.pt,
                    window: ev.fg_window,
                });
                if is_multi_click {
                    return MouseSelectionAction::ScheduleProbe(SelectionProbeRequest {
                        window: ev.fg_window,
                        anchor: point_anchor_rect(ev.pt, ev.dpi),
                        released_at: ev.at,
                        wait_for_shift: ev.modifiers.shift,
                    });
                }
                if ev.modifiers.shift {
                    return MouseSelectionAction::ScheduleProbe(SelectionProbeRequest {
                        window: ev.fg_window,
                        anchor: point_anchor_rect(ev.pt, ev.dpi),
                        released_at: ev.at,
                        wait_for_shift: true,
                    });
                }
                MouseSelectionAction::ClearFallback
            }
        }
    }
}

fn scaled_px(dip: i32, dpi: u32) -> i32 {
    let dpi = dpi.max(96) as i32;
    (dip * dpi + 48) / 96
}

fn drag_anchor_rect(down_pt: (i32, i32), up_pt: (i32, i32), dpi: u32) -> AnchorRect {
    let v_pad = scaled_px(12, dpi);
    let left = down_pt.0.min(up_pt.0);
    let right = down_pt.0.max(up_pt.0).max(left.saturating_add(1));
    let top = down_pt.1.min(up_pt.1).saturating_sub(v_pad);
    let bottom = down_pt.1.max(up_pt.1).saturating_add(v_pad);
    AnchorRect {
        left,
        top,
        right,
        bottom,
    }
}

fn point_anchor_rect(pt: (i32, i32), dpi: u32) -> AnchorRect {
    let h_pad = scaled_px(4, dpi);
    let v_pad = scaled_px(12, dpi);
    AnchorRect {
        left: pt.0.saturating_sub(h_pad),
        top: pt.1.saturating_sub(v_pad),
        right: pt.0.saturating_add(h_pad),
        bottom: pt.1.saturating_add(v_pad),
    }
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 }
}

fn read_modifiers() -> MouseModifiers {
    MouseModifiers {
        shift: key_down(VK_SHIFT),
        ctrl: key_down(VK_CONTROL),
        alt: key_down(VK_MENU),
        win: key_down(VK_LWIN) || key_down(VK_RWIN),
    }
}

pub(crate) fn any_modifier_or_mouse_down() -> bool {
    key_down(VK_SHIFT)
        || key_down(VK_CONTROL)
        || key_down(VK_MENU)
        || key_down(VK_LWIN)
        || key_down(VK_RWIN)
        || key_down(VK_LBUTTON)
        || key_down(VK_RBUTTON)
        || key_down(VK_MBUTTON)
}

pub(crate) fn shift_only_down() -> bool {
    key_down(VK_SHIFT)
        && !(key_down(VK_CONTROL)
            || key_down(VK_MENU)
            || key_down(VK_LWIN)
            || key_down(VK_RWIN)
            || key_down(VK_LBUTTON)
            || key_down(VK_RBUTTON)
            || key_down(VK_MBUTTON))
}

fn window_rect(hwnd: HWND) -> Option<AnchorRect> {
    if hwnd.is_invalid() {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }
        .ok()
        .map(|()| AnchorRect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        })
}

fn hit_window_at(pt: POINT) -> (WindowKey, Option<AnchorRect>, u32) {
    let hit = unsafe { WindowFromPoint(pt) };
    if hit.is_invalid() {
        return ((0, 0), None, 0);
    }
    let mut cursor_pid = 0u32;
    unsafe { GetWindowThreadProcessId(hit, Some(&mut cursor_pid)) };
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    let root = if root.is_invalid() { hit } else { root };
    let mut root_pid = 0u32;
    unsafe { GetWindowThreadProcessId(root, Some(&mut root_pid)) };
    (
        (root.0 as usize as u64, root_pid),
        window_rect(root),
        cursor_pid,
    )
}

struct MouseHookState {
    tx: Sender<MouseButtonEvent>,
    own_pid: u32,
    disallowed_cursors: Vec<HCURSOR>,
}

thread_local! {
    static MOUSE_HOOK_STATE: RefCell<Option<*const MouseHookState>> = const { RefCell::new(None) };
}

struct ClearMouseHookTls;
impl Drop for ClearMouseHookTls {
    fn drop(&mut self) {
        MOUSE_HOOK_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

fn is_disallowed_cursor(disallowed: &[HCURSOR]) -> bool {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetCursorInfo(&mut info) }.is_err() || info.flags != CURSOR_SHOWING {
        return false;
    }
    disallowed.contains(&info.hCursor)
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP {
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let injected = (ms.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0;
            if !injected {
                MOUSE_HOOK_STATE.with(|slot| {
                    let Some(ptr) = *slot.borrow() else {
                        return;
                    };
                    let state = unsafe { &*ptr };
                    let kind = if msg == WM_LBUTTONDOWN {
                        MouseButtonKind::Down
                    } else {
                        MouseButtonKind::Up
                    };
                    let (hit_window, hit_rect, cursor_pid) = hit_window_at(ms.pt);
                    let fg_window = foreground_window();
                    let fg_hwnd = HWND(fg_window.0 as usize as _);
                    let fg_rect = window_rect(fg_hwnd);
                    let dpi_hwnd = if !fg_hwnd.is_invalid() {
                        fg_hwnd
                    } else {
                        HWND(hit_window.0 as usize as _)
                    };
                    let dpi = if dpi_hwnd.is_invalid() {
                        96
                    } else {
                        unsafe { GetDpiForWindow(dpi_hwnd) }.max(96)
                    };
                    let ev = MouseButtonEvent {
                        kind,
                        at: Instant::now(),
                        pt: (ms.pt.x, ms.pt.y),
                        hit_window,
                        hit_rect,
                        fg_window,
                        fg_rect,
                        cursor_pid,
                        own_pid: state.own_pid,
                        dpi,
                        modifiers: read_modifiers(),
                        resize_or_no_cursor: is_disallowed_cursor(&state.disallowed_cursors),
                    };
                    let _ = state.tx.send(ev);
                });
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Lightweight `WH_MOUSE_LL` listener running on a Per-Monitor-V2 DPI-aware thread.
/// Observes only `WM_LBUTTONDOWN` and `WM_LBUTTONUP` and never swallows any input.
pub(crate) struct MouseSelectionHook {
    rx: Receiver<MouseButtonEvent>,
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl MouseSelectionHook {
    pub(crate) fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<u32>>(1);
        let join = thread::Builder::new()
            .name("selection-mouse-hook".into())
            .spawn(move || mouse_hook_loop(tx, ready_tx))
            .ok()?;
        let thread_id = ready_rx.recv().ok().flatten()?;
        Some(Self {
            rx,
            thread_id,
            join: Some(join),
        })
    }

    pub(crate) fn try_recv(&self) -> Result<MouseButtonEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for MouseSelectionHook {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn mouse_hook_loop(tx: Sender<MouseButtonEvent>, ready: SyncSender<Option<u32>>) {
    let _dpi = typeriary_poc_wechat_ocr::window::PerMonitorDpi::enter().ok();
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let tid = unsafe { GetCurrentThreadId() };
    let disallowed_cursors = [
        IDC_SIZEALL,
        IDC_SIZENESW,
        IDC_SIZENS,
        IDC_SIZENWSE,
        IDC_SIZEWE,
        IDC_NO,
    ]
    .into_iter()
    .filter_map(|id| unsafe { LoadCursorW(None, id) }.ok())
    .collect();
    let state = Box::new(MouseHookState {
        tx,
        own_pid: std::process::id(),
        disallowed_cursors,
    });
    MOUSE_HOOK_STATE.with(|slot| {
        *slot.borrow_mut() = Some(&*state as *const MouseHookState);
    });
    let _clear = ClearMouseHookTls;

    let hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), None, 0) }
    {
        Ok(hook) => hook,
        Err(_) => {
            let _ = ready.send(None);
            return;
        }
    };

    if ready.send(Some(tid)).is_ok() {
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let _ = unsafe { UnhookWindowsHookEx(hook) };
}

fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                dwExtraInfo: SELECTION_PROBE_TAG,
                ..Default::default()
            },
        },
    }
}

/// Temporarily probes the foreground app's text selection via synthetic `Ctrl+C`,
/// preserving the user's clipboard completely (and leaving it untouched when nothing
/// is selected).
pub(crate) fn probe_selection_via_copy(
    owner: HWND,
    expected_window: WindowKey,
    max_bytes: usize,
) -> Option<String> {
    if foreground_window() != expected_window || any_modifier_or_mouse_down() {
        return None;
    }
    let snapshot = ClipboardProbeSnapshot::capture(owner).ok()??;
    let seq_before = snapshot.sequence_before();
    if foreground_window() != expected_window || any_modifier_or_mouse_down() {
        return None;
    }
    let inputs = [
        key_input(VK_CONTROL, false),
        key_input(VK_C, false),
        key_input(VK_C, true),
        key_input(VK_CONTROL, true),
    ];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
    if sent != inputs.len() {
        if sent > 0 {
            let release = if sent == 2 { &inputs[2..] } else { &inputs[3..] };
            unsafe { SendInput(release, size_of::<INPUT>() as i32) };
        }
        if ClipboardProbeSnapshot::current_sequence() != seq_before {
            let _ = snapshot.read_and_restore(max_bytes);
        }
        return None;
    }

    let deadline = Instant::now() + COPY_POLL_TIMEOUT;
    let mut changed_at: Option<Instant> = None;
    while Instant::now() < deadline {
        let seq_now = ClipboardProbeSnapshot::current_sequence();
        if seq_now != seq_before {
            if ClipboardProbeSnapshot::is_unicode_available() {
                break;
            }
            let first = *changed_at.get_or_insert_with(Instant::now);
            if first.elapsed() >= COPY_FORMAT_GRACE {
                break;
            }
        } else if foreground_window() != expected_window {
            return None;
        }
        thread::sleep(COPY_POLL_INTERVAL);
    }

    if ClipboardProbeSnapshot::current_sequence() == seq_before {
        // Nothing was copied; drop snapshot without opening or touching the clipboard.
        return None;
    }
    let still_same = foreground_window() == expected_window;
    let text = snapshot.read_and_restore(max_bytes).ok().flatten();
    still_same.then_some(text).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN_PID: u32 = 9999;
    const HOST_WIN: WindowKey = (0x1001, 2000);
    const OTHER_WIN: WindowKey = (0x2002, 3000);
    const HOST_RECT: AnchorRect = AnchorRect {
        left: 100,
        top: 100,
        right: 900,
        bottom: 700,
    };

    fn ev(
        kind: MouseButtonKind,
        at: Instant,
        pt: (i32, i32),
        window: WindowKey,
        rect: Option<AnchorRect>,
    ) -> MouseButtonEvent {
        MouseButtonEvent {
            kind,
            at,
            pt,
            hit_window: window,
            hit_rect: rect,
            fg_window: window,
            fg_rect: rect,
            cursor_pid: window.1,
            own_pid: OWN_PID,
            dpi: 96,
            modifiers: MouseModifiers::default(),
            resize_or_no_cursor: false,
        }
    }

    #[test]
    fn excluded_process_denylist_blocks_terminals_ides_and_allows_chat_and_browsers() {
        for blocked in [
            "cmd.exe",
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\PowerShell.exe",
            "WindowsTerminal.exe",
            "wt.exe",
            "Code.exe",
            "idea64.exe",
            "explorer.exe",
            "EXCEL.EXE",
            "mstsc.exe",
            "Photoshop.exe",
        ] {
            assert!(
                is_clipboard_probe_excluded_process(blocked),
                "{blocked} should be excluded from clipboard probing"
            );
        }
        for allowed in [
            "DingTalk.exe",
            "DingTalkLauncher.exe",
            "WeChat.exe",
            "Weixin.exe",
            "QQ.exe",
            "Feishu.exe",
            "chrome.exe",
            "msedge.exe",
            "SumatraPDF.exe",
            "wps.exe",
            "WINWORD.EXE",
        ] {
            assert!(
                !is_clipboard_probe_excluded_process(allowed),
                "{allowed} should be allowed for selection fallback probing"
            );
        }
    }

    #[test]
    fn drag_in_host_schedules_probe_even_when_clicking_from_unfocused_window() {
        let mut machine = MouseSelectionMachine::new(Duration::from_millis(500), (6, 6));
        let t0 = Instant::now();
        // Mouse down on DingTalk while another window is still foreground (before focus activates).
        let mut down = ev(MouseButtonKind::Down, t0, (200, 300), HOST_WIN, Some(HOST_RECT));
        down.fg_window = OTHER_WIN;
        assert_eq!(machine.handle(down), MouseSelectionAction::ClearFallback);

        // By mouse up, DingTalk is foreground and its window rect has not moved.
        let up = ev(
            MouseButtonKind::Up,
            t0 + Duration::from_millis(120),
            (360, 305),
            HOST_WIN,
            Some(HOST_RECT),
        );
        match machine.handle(up) {
            MouseSelectionAction::ScheduleProbe(req) => {
                assert_eq!(req.window, HOST_WIN);
                assert!(!req.wait_for_shift);
                assert_eq!(req.anchor.left, 200);
                assert_eq!(req.anchor.right, 360);
                assert_eq!(req.anchor.top, 288);
                assert_eq!(req.anchor.bottom, 317);
            }
            other => panic!("expected ScheduleProbe, got {other:?}"),
        }
    }

    #[test]
    fn window_move_or_resize_drag_is_rejected() {
        let mut machine = MouseSelectionMachine::new(Duration::from_millis(500), (6, 6));
        let t0 = Instant::now();
        machine.handle(ev(
            MouseButtonKind::Down,
            t0,
            (200, 110),
            HOST_WIN,
            Some(HOST_RECT),
        ));
        let moved_rect = AnchorRect {
            left: 250,
            top: 140,
            right: 1050,
            bottom: 740,
        };
        let up = ev(
            MouseButtonKind::Up,
            t0 + Duration::from_millis(120),
            (350, 140),
            HOST_WIN,
            Some(moved_rect),
        );
        assert_eq!(machine.handle(up), MouseSelectionAction::ClearFallback);
    }

    #[test]
    fn resize_cursor_or_ctrl_modifier_disqualifies_drag() {
        let mut machine = MouseSelectionMachine::new(Duration::from_millis(500), (6, 6));
        let t0 = Instant::now();
        let mut down = ev(MouseButtonKind::Down, t0, (200, 300), HOST_WIN, Some(HOST_RECT));
        down.resize_or_no_cursor = true;
        machine.handle(down);
        let up = ev(
            MouseButtonKind::Up,
            t0 + Duration::from_millis(100),
            (320, 300),
            HOST_WIN,
            Some(HOST_RECT),
        );
        assert_eq!(machine.handle(up), MouseSelectionAction::ClearFallback);

        let mut down_ctrl = ev(
            MouseButtonKind::Down,
            t0 + Duration::from_millis(200),
            (200, 300),
            HOST_WIN,
            Some(HOST_RECT),
        );
        down_ctrl.modifiers.ctrl = true;
        machine.handle(down_ctrl);
        let up_ctrl = ev(
            MouseButtonKind::Up,
            t0 + Duration::from_millis(300),
            (320, 300),
            HOST_WIN,
            Some(HOST_RECT),
        );
        assert_eq!(machine.handle(up_ctrl), MouseSelectionAction::ClearFallback);
    }

    #[test]
    fn clicking_own_hud_does_not_clear_fallback_selection() {
        let mut machine = MouseSelectionMachine::new(Duration::from_millis(500), (6, 6));
        let t0 = Instant::now();
        let own_win = (0x9999, OWN_PID);
        let down = ev(MouseButtonKind::Down, t0, (400, 200), own_win, Some(HOST_RECT));
        assert_eq!(machine.handle(down), MouseSelectionAction::None);
        let up = ev(
            MouseButtonKind::Up,
            t0 + Duration::from_millis(60),
            (460, 210),
            own_win,
            Some(HOST_RECT),
        );
        assert_eq!(machine.handle(up), MouseSelectionAction::None);
    }

    #[test]
    fn double_and_triple_click_schedule_probe_while_single_click_clears() {
        let mut machine = MouseSelectionMachine::new(Duration::from_millis(500), (6, 6));
        let t0 = Instant::now();

        // First click clears fallback.
        assert_eq!(
            machine.handle(ev(MouseButtonKind::Down, t0, (250, 300), HOST_WIN, Some(HOST_RECT))),
            MouseSelectionAction::ClearFallback
        );
        assert_eq!(
            machine.handle(ev(
                MouseButtonKind::Up,
                t0 + Duration::from_millis(40),
                (251, 300),
                HOST_WIN,
                Some(HOST_RECT)
            )),
            MouseSelectionAction::ClearFallback
        );

        // Second click within double-click time schedules probe (select word).
        machine.handle(ev(
            MouseButtonKind::Down,
            t0 + Duration::from_millis(140),
            (252, 301),
            HOST_WIN,
            Some(HOST_RECT),
        ));
        assert!(matches!(
            machine.handle(ev(
                MouseButtonKind::Up,
                t0 + Duration::from_millis(180),
                (252, 301),
                HOST_WIN,
                Some(HOST_RECT)
            )),
            MouseSelectionAction::ScheduleProbe(SelectionProbeRequest {
                window: HOST_WIN,
                wait_for_shift: false,
                ..
            })
        ));

        // Third click within double-click time also schedules probe (select paragraph).
        machine.handle(ev(
            MouseButtonKind::Down,
            t0 + Duration::from_millis(320),
            (252, 301),
            HOST_WIN,
            Some(HOST_RECT),
        ));
        assert!(matches!(
            machine.handle(ev(
                MouseButtonKind::Up,
                t0 + Duration::from_millis(360),
                (252, 301),
                HOST_WIN,
                Some(HOST_RECT)
            )),
            MouseSelectionAction::ScheduleProbe(SelectionProbeRequest {
                window: HOST_WIN,
                wait_for_shift: false,
                ..
            })
        ));
    }

    #[test]
    fn shift_click_schedules_probe_waiting_for_shift_release() {
        let mut machine = MouseSelectionMachine::new(Duration::from_millis(500), (6, 6));
        let t0 = Instant::now();
        let mut down = ev(MouseButtonKind::Down, t0, (250, 300), HOST_WIN, Some(HOST_RECT));
        down.modifiers.shift = true;
        machine.handle(down);
        let mut up = ev(
            MouseButtonKind::Up,
            t0 + Duration::from_millis(50),
            (250, 300),
            HOST_WIN,
            Some(HOST_RECT),
        );
        up.modifiers.shift = true;
        assert!(matches!(
            machine.handle(up),
            MouseSelectionAction::ScheduleProbe(SelectionProbeRequest {
                window: HOST_WIN,
                wait_for_shift: true,
                ..
            })
        ));
    }
}
