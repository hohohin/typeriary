use std::{
    error::Error as StdError,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{self, HFONT, HGDIOBJ},
        System::{
            Console::*, LibraryLoader::GetModuleHandleW, SystemServices::SS_LEFTNOWORDWRAP,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Controls::EM_SETLIMITTEXT,
            HiDpi::*,
            Input::{Ime::*, KeyboardAndMouse::*},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, Error, PCWSTR, w},
};

use crate::{
    inject::{
        ClipboardInjector, TextInjector,
        win::{Clipboard, PasteTarget},
    },
    layout::{self, Rect},
    recall_store::{Memory, RecallStore},
    win_anchor::{AnchorProbe, FocusTarget, work_area},
};

type RunResult<T = ()> = Result<T, Box<dyn StdError>>;

const HOTKEY_ID: i32 = 1;
const STOP_TIMER_ID: usize = 1;
const RECOVERY_TIMER_ID: usize = 2;
const STOP_CHECK_MS: u32 = 100;
const EDIT_ID: u16 = 100;
const LIST_ID: u16 = 101;
const FILTER_EVENT: u32 = WM_APP + 2;
const ACCEPT_EVENT: u32 = WM_APP + 3;
const CANCEL_EVENT: u32 = WM_APP + 4;
const RELAYOUT_EVENT: u32 = WM_APP + 5;
const LOST_FOCUS_EVENT: u32 = WM_APP + 6;
const PANEL_CLASS: PCWSTR = w!("TyperiaryRecallPanel");

/// Runs the Windows HUD message loop with the caller's memories until the daemon exits.
pub fn run_daemon_with_store(hotkey_chord: &str, store: RecallStore) -> RunResult {
    let hotkey = parse_hotkey(hotkey_chord)?;
    set_process_dpi_awareness()?;
    daemon(hotkey, store, None)
}

/// Runs on the calling thread until the host requests shutdown.
pub fn run_daemon_with_provider(
    hotkey_chord: &str,
    stop: Arc<AtomicBool>,
    loader: Arc<dyn Fn() -> RecallStore + Send + Sync>,
) -> RunResult {
    let hotkey = parse_hotkey(hotkey_chord)?;
    set_process_dpi_awareness()?;
    daemon(
        hotkey,
        loader(),
        Some(Provider {
            stop: &stop,
            load: loader.as_ref(),
        }),
    )
}

struct Provider<'a> {
    stop: &'a AtomicBool,
    load: &'a dyn Fn() -> RecallStore,
}

fn set_process_dpi_awareness() -> windows::core::Result<()> {
    let already_set = ERROR_ACCESS_DENIED.to_hresult();
    let result = match unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    } {
        Err(error) if error.code() != already_set => unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE)
        },
        result => result,
    };
    match result {
        Err(error) if error.code() == already_set => Ok(()),
        result => result,
    }
}

#[derive(Debug, Clone, Copy)]
struct Hotkey {
    modifiers: HOT_KEY_MODIFIERS,
    key: u32,
}

fn parse_hotkey(chord: &str) -> RunResult<Hotkey> {
    let mut parts = chord
        .split('+')
        .map(|part| part.trim().to_ascii_uppercase());
    let mut key = None;
    let mut modifiers = MOD_NOREPEAT;
    for part in &mut parts {
        let modifier = match part.as_str() {
            "ALT" => MOD_ALT,
            "CTRL" | "CONTROL" => MOD_CONTROL,
            "SHIFT" => MOD_SHIFT,
            "WIN" => MOD_WIN,
            _ => {
                let parsed = match part.as_bytes() {
                    [ch] if ch.is_ascii_alphanumeric() => Some(u32::from(*ch)),
                    b"SPACE" => Some(u32::from(VK_SPACE.0)),
                    [b'F', rest @ ..] if !rest.is_empty() => part[1..]
                        .parse::<u32>()
                        .ok()
                        .filter(|number| (1..=24).contains(number))
                        .map(|number| u32::from(VK_F1.0) + number - 1),
                    _ => None,
                };
                if key.is_some() || parsed.is_none() {
                    return Err(format!("Invalid hotkey {chord:?}").into());
                }
                key = parsed;
                continue;
            }
        };
        if modifiers.0 & modifier.0 != 0 {
            return Err(format!("Duplicate modifier in {chord:?}").into());
        }
        modifiers |= modifier;
    }
    let key = key
        .filter(|_| modifiers != MOD_NOREPEAT)
        .ok_or("A hotkey requires a modifier and one key")?;
    Ok(Hotkey { modifiers, key })
}

fn daemon(hotkey: Hotkey, store: RecallStore, provider: Option<Provider<'_>>) -> RunResult {
    let instance = instance()?;
    register_class(instance, PANEL_CLASS, panel_proc, provider.is_some())?;
    let mut panel = Panel::new(instance, store)?;
    let _hotkey = RegisteredHotkey::new(panel.window.0, hotkey)?;
    let _stop_timer = provider
        .is_some()
        .then(|| Timer::new(panel.window.0, STOP_TIMER_ID, STOP_CHECK_MS))
        .transpose()?;
    let _console = provider.is_none().then(ConsoleExit::new).transpose()?;
    let probe = AnchorProbe::new()?;
    let mut injector = ClipboardInjector::new(Clipboard::new(panel.window.0));
    let mut msg = MSG::default();
    if provider.is_none() {
        println!(
            "Typeriary HUD ready. Press the registered hotkey to open /recall. Exit with Ctrl+C."
        );
    }
    let message_loop_result = loop {
        match next_message(&mut msg) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(error) => break Err(error),
        }
        if provider
            .as_ref()
            .is_some_and(|p| p.stop.load(Ordering::Relaxed))
        {
            break Ok(());
        }
        match msg.message {
            WM_HOTKEY if msg.hwnd == panel.window.0 && msg.wParam.0 == HOTKEY_ID as usize => {
                if panel.session.is_none() {
                    let target = FocusTarget::capture();
                    if let Some(provider) = &provider {
                        panel.store = (provider.load)();
                        if provider.stop.load(Ordering::Relaxed) {
                            break Ok(());
                        }
                    }
                    if let Err(err) = panel.show(&probe, target) {
                        eprintln!("/recall: {err}");
                    }
                }
            }
            WM_TIMER if msg.hwnd == panel.window.0 => {
                if panel.session.is_some() && unsafe { GetForegroundWindow() } != panel.window.0 {
                    panel.hide();
                }
                if injector.recover().is_ok() && msg.wParam.0 == RECOVERY_TIMER_ID {
                    let _ = unsafe { KillTimer(Some(panel.window.0), RECOVERY_TIMER_ID) };
                }
            }
            LOST_FOCUS_EVENT if msg.hwnd == panel.window.0 => {
                if panel.session.is_some() && unsafe { GetForegroundWindow() } != panel.window.0 {
                    panel.hide();
                }
            }
            FILTER_EVENT if msg.hwnd == panel.window.0 => panel.refresh(),
            ACCEPT_EVENT | CANCEL_EVENT if msg.hwnd == panel.window.0 => {
                finish_panel(
                    &mut panel,
                    &mut injector,
                    msg.message == ACCEPT_EVENT,
                    provider.is_none(),
                );
            }
            RELAYOUT_EVENT if msg.hwnd == panel.window.0 => {
                if let Some(anchor) = panel.session.as_ref().map(|session| session.anchor)
                    && let Err(err) = panel.place(anchor)
                {
                    eprintln!("/recall layout: {err}");
                }
            }
            WM_KEYDOWN | WM_KEYUP if panel.owns_key(&msg) => {
                if !panel.key_message(&msg) {
                    dispatch(&msg);
                }
            }
            _ => dispatch(&msg),
        }
    };
    if let Some(session) = &panel.session {
        session.target.restore_from(panel.window.0);
    }
    panel.hide();
    // Finish a pending restore before destroying the HWND that owns temporary data.
    for attempt in 0..8 {
        match injector.recover() {
            Ok(()) => break,
            Err(error) => {
                eprintln!("Clipboard recovery: {error}");
                if attempt < 7 {
                    thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    message_loop_result.map_err(Into::into)
}

fn finish_panel(
    panel: &mut Panel,
    injector: &mut ClipboardInjector<Clipboard>,
    accept: bool,
    start_recovery_timer: bool,
) {
    if unsafe { GetForegroundWindow() } != panel.window.0 {
        panel.hide();
        return;
    }
    panel.refresh();
    let Some(session) = &panel.session else {
        return;
    };
    let original = session.target;
    if accept {
        let Some(memory) = panel.selected() else {
            return;
        };
        let target = PasteTarget {
            original,
            panel: panel.window.0,
        };
        if let Err(err) = injector.inject(target, &memory.text) {
            eprintln!("/recall paste: {err}");
            if start_recovery_timer {
                let _ = unsafe { SetTimer(Some(panel.window.0), RECOVERY_TIMER_ID, 250, None) };
            }
        }
    }
    if !original.restore_from(panel.window.0) && unsafe { GetForegroundWindow() } == panel.window.0
    {
        eprintln!("/recall: could not return focus to the original window");
    }
    panel.hide();
}

struct Session {
    target: FocusTarget,
    anchor: Rect,
    query: Option<String>,
    results: Vec<Memory>,
}

struct Panel {
    store: RecallStore,
    window: Window,
    heading: HWND,
    edit: HWND,
    list: HWND,
    help: HWND,
    fonts: Option<Fonts>,
    session: Option<Session>,
    action_key: Option<VIRTUAL_KEY>,
}

impl Panel {
    fn new(instance: HINSTANCE, store: RecallStore) -> RunResult<Self> {
        let window = Window::new(
            instance,
            PANEL_CLASS,
            w!("Typeriary /recall"),
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            WS_POPUP | WS_BORDER | WS_CLIPCHILDREN,
        )?;
        let heading = child(
            &window,
            w!("STATIC"),
            w!("/recall · 查找工作记忆"),
            WINDOW_STYLE(SS_LEFTNOWORDWRAP.0),
            0,
        )?;
        let edit = child(
            &window,
            w!("EDIT"),
            w!(""),
            WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            EDIT_ID,
        )?;
        let list = child(
            &window,
            w!("LISTBOX"),
            w!(""),
            WS_BORDER
                | WS_TABSTOP
                | WS_VSCROLL
                | WINDOW_STYLE(LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32),
            LIST_ID,
        )?;
        let help = child(
            &window,
            w!("STATIC"),
            w!("↑ ↓ 选择    ·    Enter 粘贴    ·    Esc 取消"),
            WINDOW_STYLE(SS_LEFTNOWORDWRAP.0),
            0,
        )?;
        send(edit, EM_SETLIMITTEXT, 256, 0);
        Ok(Self {
            store,
            window,
            heading,
            edit,
            list,
            help,
            fonts: None,
            session: None,
            action_key: None,
        })
    }

    fn show(&mut self, probe: &AnchorProbe, target: Option<FocusTarget>) -> RunResult {
        let target = target.ok_or("No active window to return to")?;
        let (source, anchor) = probe
            .read(target)
            .preferred()
            .ok_or("No position for /recall")?;
        if !target.has_focus() {
            return Err("Foreground focus changed while opening /recall".into());
        }
        self.place(anchor)?;
        set_text(self.edit, "")?;
        self.session = Some(Session {
            target,
            anchor,
            query: None,
            results: Vec::new(),
        });
        self.refresh();
        if unsafe { GetForegroundWindow() } != target.window {
            self.hide();
            return Err("Foreground changed before /recall opened".into());
        }
        if let Err(err) = show_without_activation(self.window.0) {
            self.hide();
            return Err(err.into());
        }
        let _ = unsafe { SetForegroundWindow(self.window.0) };
        if unsafe { GetForegroundWindow() } != self.window.0 {
            self.hide();
            return Err(format!("Windows declined to activate /recall at {source:?}").into());
        }
        let _ = unsafe { SetFocus(Some(self.edit)) };
        Ok(())
    }

    fn place(&mut self, anchor: Rect) -> RunResult {
        let work = work_area(anchor)?;
        let placement = layout::place_recall(anchor, work).ok_or("Monitor work area is empty")?;
        position(self.window.0, placement.rect)?;
        let dpi = work.dpi;
        apply_fonts(
            &mut self.fonts,
            dpi,
            self.heading,
            &[self.edit, self.list, self.help],
        );
        let (width, height) = client_size(self.window.0)?;
        let pad = layout::scale(12, dpi);
        let content = (width - 2 * pad).max(0);
        let heading_height = layout::scale(24, dpi);
        let edit_height = layout::scale(30, dpi);
        let gap = layout::scale(8, dpi);
        let help_height = layout::scale(19, dpi);
        let edit_y = pad + heading_height + gap;
        let list_y = edit_y + edit_height + gap;
        let help_y = height - pad - help_height;
        child_pos(
            self.heading,
            width,
            height,
            pad,
            pad,
            content,
            heading_height,
        )?;
        child_pos(self.edit, width, height, pad, edit_y, content, edit_height)?;
        child_pos(
            self.list,
            width,
            height,
            pad,
            list_y,
            content,
            (help_y - gap - list_y).max(0),
        )?;
        child_pos(
            self.help,
            width,
            height,
            pad,
            help_y.max(list_y),
            content,
            help_height,
        )?;
        Ok(())
    }

    fn hide(&mut self) {
        self.session = None;
        self.action_key = None;
        let _ = unsafe { ShowWindow(self.window.0, SW_HIDE) };
    }

    fn refresh(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let query = get_text(self.edit, 257);
        if session.query.as_ref() == Some(&query) {
            return;
        }
        session.results = self.store.search(&query).into_iter().cloned().collect();
        session.query = Some(query);
        send(self.list, WM_SETREDRAW, 0, 0);
        send(self.list, LB_RESETCONTENT, 0, 0);
        session.results.retain(|entry| {
            let status = entry.status.label();
            let label = if status.is_empty() {
                format!("{}  ·  {}", entry.title, entry.peer)
            } else {
                format!("{}  ·  {}  ·  {status}", entry.title, entry.peer)
            };
            let wide = wide(&label);
            send(self.list, LB_ADDSTRING, 0, wide.as_ptr() as isize) >= 0
        });
        if !session.results.is_empty() {
            send(self.list, LB_SETCURSEL, 0, 0);
        }
        send(self.list, WM_SETREDRAW, 1, 0);
        let _ = unsafe { Gdi::InvalidateRect(Some(self.list), None, true) };
        let help = if session.results.is_empty() {
            "没有匹配的记忆    ·    Esc 取消"
        } else {
            "↑ ↓ 选择    ·    Enter 粘贴    ·    Esc 取消"
        };
        let _ = set_text(self.help, help);
    }

    fn selected(&self) -> Option<&Memory> {
        let index = usize::try_from(send(self.list, LB_GETCURSEL, 0, 0)).ok()?;
        self.session.as_ref()?.results.get(index)
    }

    fn owns_key(&self, msg: &MSG) -> bool {
        self.session.is_some() && [self.edit, self.list, self.window.0].contains(&msg.hwnd)
    }

    fn key_message(&mut self, msg: &MSG) -> bool {
        let key = VIRTUAL_KEY(msg.wParam.0 as u16);
        match (msg.message, key) {
            (WM_KEYUP, VK_RETURN | VK_ESCAPE) if self.action_key == Some(key) => {
                self.action_key = None;
                post(
                    self.window.0,
                    if key == VK_RETURN {
                        ACCEPT_EVENT
                    } else {
                        CANCEL_EVENT
                    },
                );
                true
            }
            (WM_KEYDOWN, VK_RETURN | VK_ESCAPE) if self.action_key == Some(key) => true,
            (WM_KEYDOWN, VK_RETURN | VK_ESCAPE | VK_UP | VK_DOWN) if !ime_composing(self.edit) => {
                if key == VK_RETURN || key == VK_ESCAPE {
                    // On key-up the originating app cannot receive an auto-repeated Enter.
                    self.action_key = Some(key);
                } else {
                    self.refresh();
                    let count = self
                        .session
                        .as_ref()
                        .map_or(0, |session| session.results.len());
                    if count > 0 {
                        let index = send(self.list, LB_GETCURSEL, 0, 0);
                        let step = if key == VK_UP { -1 } else { 1 };
                        send(
                            self.list,
                            LB_SETCURSEL,
                            (index + step).clamp(0, count as isize - 1) as usize,
                            0,
                        );
                    }
                }
                true
            }
            (WM_KEYDOWN, VK_TAB) => {
                let next = if msg.hwnd == self.edit {
                    self.list
                } else {
                    self.edit
                };
                let _ = unsafe { SetFocus(Some(next)) };
                true
            }
            _ => false,
        }
    }
}

fn ime_composing(edit: HWND) -> bool {
    let context = unsafe { ImmGetContext(edit) };
    if context.0.is_null() {
        return false;
    }
    let composing = unsafe { ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) } > 0;
    let _ = unsafe { ImmReleaseContext(edit, context) };
    composing
}

unsafe extern "system" fn panel_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let event = match message {
        WM_COMMAND => match (wparam.0 as u16, (wparam.0 >> 16) as u32) {
            (EDIT_ID, EN_CHANGE) => FILTER_EVENT,
            (LIST_ID, LBN_DBLCLK) => ACCEPT_EVENT,
            _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        },
        WM_ACTIVATE if (wparam.0 & 0xffff) == WA_INACTIVE as usize => LOST_FOCUS_EVENT,
        WM_CLOSE => CANCEL_EVENT,
        WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => RELAYOUT_EVENT,
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    };
    post(hwnd, event);
    LRESULT(0)
}

fn post(hwnd: HWND, message: u32) {
    let _ = unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) };
}

fn instance() -> windows::core::Result<HINSTANCE> {
    unsafe { GetModuleHandleW(None) }.map(|module| HINSTANCE(module.0))
}

fn register_class(
    instance: HINSTANCE,
    name: PCWSTR,
    proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    allow_existing: bool,
) -> RunResult {
    let class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: name,
        lpfnWndProc: Some(proc),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }?,
        hbrBackground: unsafe { Gdi::GetSysColorBrush(Gdi::COLOR_WINDOW) },
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        let error = Error::from_thread();
        // Window classes outlive the worker thread when the host restarts the HUD.
        if !allow_existing
            || error.code() != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS.to_hresult()
        {
            return Err(error.into());
        }
    }
    Ok(())
}

struct Window(HWND, HINSTANCE);

impl Window {
    fn new(
        instance: HINSTANCE,
        class: PCWSTR,
        title: PCWSTR,
        ex: WINDOW_EX_STYLE,
        style: WINDOW_STYLE,
    ) -> windows::core::Result<Self> {
        unsafe {
            CreateWindowExW(
                ex,
                class,
                title,
                style,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map(|hwnd| Self(hwnd, instance))
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn child(
    parent: &Window,
    class: PCWSTR,
    text: PCWSTR,
    style: WINDOW_STYLE,
    id: u16,
) -> windows::core::Result<HWND> {
    let id = (id != 0).then_some(HMENU(id as usize as *mut _));
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            text,
            style | WS_CHILD | WS_VISIBLE,
            0,
            0,
            1,
            1,
            Some(parent.0),
            id,
            Some(parent.1),
            None,
        )
    }
}

fn send(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(hwnd, message, Some(WPARAM(wparam)), Some(LPARAM(lparam))) }.0
}

fn position(hwnd: HWND, rect: Rect) -> windows::core::Result<()> {
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    }
}

fn show_without_activation(hwnd: HWND) -> windows::core::Result<()> {
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER,
        )
    }
}

fn client_size(hwnd: HWND) -> windows::core::Result<(i32, i32)> {
    let mut rect = Default::default();
    unsafe { GetClientRect(hwnd, &mut rect) }?;
    Ok((rect.right, rect.bottom))
}

fn child_pos(
    hwnd: HWND,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> windows::core::Result<()> {
    let x = x.clamp(0, width);
    let y = y.clamp(0, height);
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w.min(width - x),
            h.min(height - y),
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn set_text(hwnd: HWND, text: &str) -> windows::core::Result<()> {
    let text = wide(text);
    unsafe { SetWindowTextW(hwnd, PCWSTR(text.as_ptr())) }
}

fn get_text(hwnd: HWND, capacity: usize) -> String {
    let mut buffer = vec![0; capacity];
    let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

struct Fonts {
    dpi: u32,
    heading: HFONT,
    body: HFONT,
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            let _ = Gdi::DeleteObject(HGDIOBJ(self.heading.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.body.0));
        }
    }
}

fn apply_fonts(fonts: &mut Option<Fonts>, dpi: u32, heading: HWND, body: &[HWND]) {
    if fonts.as_ref().is_some_and(|fonts| fonts.dpi == dpi) {
        return;
    }
    let create = |dip, weight| unsafe {
        Gdi::CreateFontW(
            -layout::scale(dip, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            Gdi::DEFAULT_CHARSET,
            Gdi::OUT_DEFAULT_PRECIS,
            Gdi::CLIP_DEFAULT_PRECIS,
            Gdi::CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    };
    let next = Fonts {
        dpi,
        heading: create(18, 600),
        body: create(15, 400),
    };
    send(heading, WM_SETFONT, next.heading.0 as usize, 1);
    for &control in body {
        send(control, WM_SETFONT, next.body.0 as usize, 1);
    }
    *fonts = Some(next);
}

fn next_message(msg: &mut MSG) -> windows::core::Result<bool> {
    match unsafe { GetMessageW(msg, None, 0, 0) }.0 {
        -1 => Err(Error::from_thread()),
        0 => Ok(false),
        _ => Ok(true),
    }
}

fn dispatch(msg: &MSG) {
    unsafe {
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
    }
}

struct RegisteredHotkey(HWND);

impl RegisteredHotkey {
    fn new(hwnd: HWND, hotkey: Hotkey) -> RunResult<Self> {
        unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, hotkey.modifiers, hotkey.key) }
            .map_err(|err| format!("Could not register the global hotkey. Choose another chord ({err})"))?;
        Ok(Self(hwnd))
    }
}

impl Drop for RegisteredHotkey {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterHotKey(Some(self.0), HOTKEY_ID) };
    }
}

struct Timer(HWND, usize);

impl Timer {
    fn new(hwnd: HWND, id: usize, interval_ms: u32) -> windows::core::Result<Self> {
        let timer = unsafe { SetTimer(Some(hwnd), id, interval_ms, None) };
        if timer == 0 {
            Err(Error::from_thread())
        } else {
            Ok(Self(hwnd, timer))
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let _ = unsafe { KillTimer(Some(self.0), self.1) };
    }
}

static EXIT_THREAD: AtomicU32 = AtomicU32::new(0);

struct ConsoleExit;

impl ConsoleExit {
    fn new() -> windows::core::Result<Self> {
        EXIT_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
        unsafe { SetConsoleCtrlHandler(Some(exit_console), true) }?;
        Ok(Self)
    }
}

impl Drop for ConsoleExit {
    fn drop(&mut self) {
        EXIT_THREAD.store(0, Ordering::Relaxed);
        let _ = unsafe { SetConsoleCtrlHandler(Some(exit_console), false) };
    }
}

unsafe extern "system" fn exit_console(event: u32) -> BOOL {
    let thread = EXIT_THREAD.load(Ordering::Relaxed);
    if thread != 0 && matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        return unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) }
            .is_ok()
            .into();
    }
    BOOL(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn accepts_preconfigured_process_dpi_awareness() {
        set_process_dpi_awareness().unwrap();
        set_process_dpi_awareness().unwrap();
    }

    #[test]
    fn parses_default_and_custom_hotkeys() {
        let hotkey = parse_hotkey(" Alt+shift+SPACE ").unwrap();
        assert_eq!(hotkey.modifiers, MOD_ALT | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(hotkey.key, u32::from(VK_SPACE.0));
        assert_eq!(parse_hotkey("Ctrl+F24").unwrap().key, u32::from(VK_F24.0));
        for invalid in ["Alt+Alt+A", "Space", "Ctrl+F25", "Alt+", "Ctrl+A+B"] {
            assert!(parse_hotkey(invalid).is_err());
        }
    }

    #[test]
    fn hosted_hud_reloads_on_hotkey_and_releases_the_chord_on_stop() {
        use std::sync::mpsc;
        // Target only our worker's hidden window. No input goes to the foreground application.
        fn post_hotkey(thread_id: u32) -> bool {
            let mut after = None;
            while let Ok(hwnd) = unsafe { FindWindowExW(None, after, PANEL_CLASS, PCWSTR::null()) }
            {
                if unsafe { GetWindowThreadProcessId(hwnd, None) } == thread_id {
                    return unsafe {
                        PostMessageW(Some(hwnd), WM_HOTKEY, WPARAM(HOTKEY_ID as usize), LPARAM(0))
                    }
                    .is_ok();
                }
                after = Some(hwnd);
            }
            false
        }

        let timeout = Duration::from_secs(5);
        for refresh in [true, false] {
            let (ready, started) = mpsc::channel();
            let (finished, done) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let worker = thread::spawn(move || {
                let calls = Arc::new(AtomicU32::new(0));
                let count = calls.clone();
                let on_reload = worker_stop.clone();
                let loader = Arc::new(move || {
                    if count.fetch_add(1, Ordering::Relaxed) == 0 {
                        ready.send(unsafe { GetCurrentThreadId() }).unwrap();
                    } else {
                        on_reload.store(true, Ordering::Relaxed);
                    }
                    RecallStore::from_memories(vec![])
                });
                let result = run_daemon_with_provider("Alt+Ctrl+Shift+F23", worker_stop, loader)
                    .map_err(|error| error.to_string());
                finished
                    .send((result, calls.load(Ordering::Relaxed)))
                    .unwrap();
            });
            let thread_id = started.recv_timeout(timeout).unwrap();
            if refresh {
                let start = Instant::now();
                while !post_hotkey(thread_id) && start.elapsed() < timeout {
                    thread::sleep(Duration::from_millis(10));
                }
            } else {
                stop.store(true, Ordering::Relaxed);
            }
            let result = done.recv_timeout(timeout);
            stop.store(true, Ordering::Relaxed);
            let (result, calls) = result.expect("hosted HUD did not stop");
            worker.join().unwrap();
            result.unwrap();
            assert_eq!(calls, if refresh { 2 } else { 1 });
        }
    }
}
