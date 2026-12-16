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
        Foundation::{
            ERROR_ACCESS_DENIED, FreeLibrary, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
        },
        Graphics::Gdi::{self, HBRUSH, HFONT, HGDIOBJ, HPEN},
        System::{
            Console::*,
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            SystemServices::SS_LEFTNOWORDWRAP,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            Controls::{DRAWITEMSTRUCT, EM_SETLIMITTEXT, MEASUREITEMSTRUCT, ODS_SELECTED},
            HiDpi::*,
            Input::{Ime::*, KeyboardAndMouse::*},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, Error, PCWSTR, s, w},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudTheme {
    pub bg: [u8; 3],
    pub input_bg: [u8; 3],
    pub list_bg: [u8; 3],
    pub border: [u8; 3],
    pub text: [u8; 3],
    pub text_muted: [u8; 3],
    pub accent: [u8; 3],
    pub on_accent: [u8; 3],
    pub selection_bg: [u8; 3],
    pub selection_text: [u8; 3],
    pub dark_mode: bool,
}

impl Default for HudTheme {
    fn default() -> Self {
        Self {
            bg: [255, 255, 255],
            input_bg: [250, 249, 254],
            list_bg: [244, 241, 252],
            border: [203, 193, 245],
            text: [27, 28, 36],
            text_muted: [88, 79, 126],
            accent: [212, 245, 66],
            on_accent: [21, 22, 29],
            selection_bg: [27, 28, 36],
            selection_text: [255, 255, 255],
            dark_mode: false,
        }
    }
}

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
    run_daemon_with_provider_and_theme(hotkey_chord, stop, loader, Arc::new(HudTheme::default))
}

/// Runs on the calling thread until the host requests shutdown, reloading theme on each open.
pub fn run_daemon_with_provider_and_theme(
    hotkey_chord: &str,
    stop: Arc<AtomicBool>,
    loader: Arc<dyn Fn() -> RecallStore + Send + Sync>,
    theme_loader: Arc<dyn Fn() -> HudTheme + Send + Sync>,
) -> RunResult {
    let hotkey = parse_hotkey(hotkey_chord)?;
    set_process_dpi_awareness()?;
    daemon(
        hotkey,
        loader(),
        Some(Provider {
            stop: &stop,
            load: loader.as_ref(),
            theme: theme_loader.as_ref(),
        }),
    )
}

struct Provider<'a> {
    stop: &'a AtomicBool,
    load: &'a dyn Fn() -> RecallStore,
    theme: &'a dyn Fn() -> HudTheme,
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
    let initial_theme = provider
        .as_ref()
        .map_or_else(HudTheme::default, |p| (p.theme)());
    let mut panel = Box::new(Panel::new(instance, store, initial_theme)?);
    unsafe { SetWindowLongPtrW(panel.window.0, GWLP_USERDATA, (&*panel as *const Panel) as isize) };
    apply_dwm_style(panel.window.0, &panel.theme);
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
                        panel.apply_theme((provider.theme)());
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
    dpi: u32,
    theme: HudTheme,
    brushes: GdiBrushes,
    native_border: bool,
    session: Option<Session>,
    action_key: Option<VIRTUAL_KEY>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.window.0, GWLP_USERDATA, 0);
        }
    }
}

impl Panel {
    fn new(instance: HINSTANCE, store: RecallStore, theme: HudTheme) -> RunResult<Self> {
        let window = Window::new(
            instance,
            PANEL_CLASS,
            w!("Typeriary /recall"),
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            WS_POPUP | WS_CLIPCHILDREN,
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
            WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            EDIT_ID,
        )?;
        let list = child(
            &window,
            w!("LISTBOX"),
            w!(""),
            WS_TABSTOP
                | WS_VSCROLL
                | WINDOW_STYLE(
                    LBS_OWNERDRAWFIXED as u32
                        | LBS_HASSTRINGS as u32
                        | LBS_NOTIFY as u32
                        | LBS_NOINTEGRALHEIGHT as u32,
                ),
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
            dpi: 96,
            brushes: GdiBrushes::new(&theme),
            theme,
            native_border: false,
            session: None,
            action_key: None,
        })
    }

    fn apply_theme(&mut self, theme: HudTheme) {
        if self.theme != theme {
            self.theme = theme;
            self.brushes = GdiBrushes::new(&theme);
        }
        self.native_border = apply_dwm_style(self.window.0, &self.theme);
        let _ = unsafe { Gdi::InvalidateRect(Some(self.window.0), None, true) };
        for control in [self.heading, self.edit, self.list, self.help] {
            let _ = unsafe { Gdi::InvalidateRect(Some(control), None, true) };
        }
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
        self.dpi = dpi;
        apply_fonts(
            &mut self.fonts,
            dpi,
            self.heading,
            &[self.edit, self.list, self.help],
        );
        send(self.list, LB_SETITEMHEIGHT, 0, layout::scale(34, dpi) as isize);
        let (width, height) = client_size(self.window.0)?;
        let pad = layout::scale(14, dpi);
        let content = (width - 2 * pad).max(0);
        let heading_inset = layout::scale(10, dpi);
        let heading_height = layout::scale(24, dpi);
        let edit_box_height = layout::scale(34, dpi);
        let edit_inset_x = layout::scale(8, dpi);
        let edit_inset_y = layout::scale(7, dpi);
        let list_inset = layout::scale(2, dpi);
        let gap = layout::scale(10, dpi);
        let help_height = layout::scale(19, dpi);
        let edit_y = pad + heading_height + gap;
        let list_y = edit_y + edit_box_height + gap;
        let help_y = height - pad - help_height;
        child_pos(
            self.heading,
            width,
            height,
            pad + heading_inset,
            pad,
            (content - heading_inset).max(0),
            heading_height,
        )?;
        child_pos(
            self.edit,
            width,
            height,
            pad + edit_inset_x,
            edit_y + edit_inset_y,
            (content - 2 * edit_inset_x).max(0),
            (edit_box_height - 2 * edit_inset_y).max(12),
        )?;
        child_pos(
            self.list,
            width,
            height,
            pad + list_inset,
            list_y + list_inset,
            (content - 2 * list_inset).max(0),
            (help_y - gap - list_y - 2 * list_inset).max(0),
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
        self.native_border = apply_dwm_style(self.window.0, &self.theme);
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
    let panel = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Panel).as_ref() };
    match message {
        WM_ERASEBKGND => {
            if let Some(panel) = panel
                && !high_contrast_active()
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                let mut rect = RECT::default();
                if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
                    unsafe {
                        let _ = Gdi::FillRect(dc, &rect, panel.brushes.bg);
                    }
                    return LRESULT(1);
                }
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_PAINT => {
            if let Some(panel) = panel
                && !high_contrast_active()
            {
                let mut ps = Gdi::PAINTSTRUCT::default();
                let dc = unsafe { Gdi::BeginPaint(hwnd, &mut ps) };
                paint_panel_chrome(dc, panel);
                let _ = unsafe { Gdi::EndPaint(hwnd, &ps) };
                return LRESULT(0);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_CTLCOLORSTATIC => {
            if let Some(panel) = panel
                && !high_contrast_active()
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                let control = HWND(lparam.0 as *mut _);
                unsafe {
                    Gdi::SetBkColor(dc, colorref(panel.theme.bg));
                    let text = if control == panel.help {
                        panel.theme.text_muted
                    } else {
                        panel.theme.text
                    };
                    Gdi::SetTextColor(dc, colorref(text));
                }
                return LRESULT(panel.brushes.bg.0 as isize);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_CTLCOLOREDIT => {
            if let Some(panel) = panel
                && !high_contrast_active()
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                unsafe {
                    Gdi::SetBkColor(dc, colorref(panel.theme.input_bg));
                    Gdi::SetTextColor(dc, colorref(panel.theme.text));
                }
                return LRESULT(panel.brushes.input_bg.0 as isize);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_CTLCOLORLISTBOX => {
            if let Some(panel) = panel
                && !high_contrast_active()
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                unsafe {
                    Gdi::SetBkColor(dc, colorref(panel.theme.list_bg));
                    Gdi::SetTextColor(dc, colorref(panel.theme.text));
                }
                return LRESULT(panel.brushes.list_bg.0 as isize);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_MEASUREITEM => {
            let measure = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
            let dpi = panel.map_or(96, |p| p.dpi);
            measure.itemHeight = layout::scale(34, dpi).max(20) as u32;
            return LRESULT(1);
        }
        WM_DRAWITEM => {
            if let Some(panel) = panel {
                let draw = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
                if draw.CtlID == u32::from(LIST_ID) {
                    draw_list_item(draw, panel);
                    return LRESULT(1);
                }
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_COMMAND => match (wparam.0 as u16, (wparam.0 >> 16) as u32) {
            (EDIT_ID, EN_CHANGE) => post(hwnd, FILTER_EVENT),
            (LIST_ID, LBN_DBLCLK) => post(hwnd, ACCEPT_EVENT),
            _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        },
        WM_ACTIVATE if (wparam.0 & 0xffff) == WA_INACTIVE as usize => post(hwnd, LOST_FOCUS_EVENT),
        WM_CLOSE => post(hwnd, CANCEL_EVENT),
        WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => post(hwnd, RELAYOUT_EVENT),
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    LRESULT(0)
}

const fn colorref(rgb: [u8; 3]) -> windows::Win32::Foundation::COLORREF {
    windows::Win32::Foundation::COLORREF(
        (rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16),
    )
}

struct GdiBrushes {
    bg: HBRUSH,
    input_bg: HBRUSH,
    list_bg: HBRUSH,
    accent: HBRUSH,
    border: HPEN,
}

impl GdiBrushes {
    fn new(theme: &HudTheme) -> Self {
        unsafe {
            Self {
                bg: Gdi::CreateSolidBrush(colorref(theme.bg)),
                input_bg: Gdi::CreateSolidBrush(colorref(theme.input_bg)),
                list_bg: Gdi::CreateSolidBrush(colorref(theme.list_bg)),
                accent: Gdi::CreateSolidBrush(colorref(theme.accent)),
                border: Gdi::CreatePen(Gdi::PS_SOLID, 1, colorref(theme.border)),
            }
        }
    }
}

impl Drop for GdiBrushes {
    fn drop(&mut self) {
        unsafe {
            let _ = Gdi::DeleteObject(HGDIOBJ(self.bg.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.input_bg.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.list_bg.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.accent.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.border.0));
        }
    }
}

fn high_contrast_active() -> bool {
    let mut hc = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some((&raw mut hc).cast()),
            Default::default(),
        )
    }
    .is_ok()
        && hc.dwFlags.contains(HCF_HIGHCONTRASTON)
}

fn apply_dwm_style(window: HWND, theme: &HudTheme) -> bool {
    if high_contrast_active() {
        return false;
    }
    unsafe {
        let Ok(dwm) = LoadLibraryExW(w!("dwmapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return false;
        };
        let applied = GetProcAddress(dwm, s!("DwmSetWindowAttribute")).is_some_and(|proc| {
            type SetAttribute = unsafe extern "system" fn(HWND, u32, *const u32, u32) -> i32;
            let set: SetAttribute = std::mem::transmute(proc);
            const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
            const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
            const DWMWA_BORDER_COLOR: u32 = 34;
            const DWMWCP_ROUND: u32 = 2;
            let dark: u32 = u32::from(theme.dark_mode);
            let border = colorref(theme.border).0;
            let _ = set(
                window,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark,
                size_of::<u32>() as u32,
            );
            let _ = set(
                window,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &DWMWCP_ROUND,
                size_of::<u32>() as u32,
            );
            set(window, DWMWA_BORDER_COLOR, &border, size_of::<u32>() as u32) >= 0
        });
        let _ = FreeLibrary(dwm);
        applied
    }
}

fn paint_panel_chrome(dc: Gdi::HDC, panel: &Panel) {
    let Ok((width, height)) = client_size(panel.window.0) else {
        return;
    };
    let dpi = panel.dpi;
    let pad = layout::scale(14, dpi);
    let content = (width - 2 * pad).max(0);
    let heading_height = layout::scale(24, dpi);
    let edit_box_height = layout::scale(34, dpi);
    let gap = layout::scale(10, dpi);
    let help_height = layout::scale(19, dpi);
    let edit_y = pad + heading_height + gap;
    let list_y = edit_y + edit_box_height + gap;
    let help_y = height - pad - help_height;

    unsafe {
        let old_pen = Gdi::SelectObject(dc, HGDIOBJ(panel.brushes.border.0));
        let old_brush = Gdi::SelectObject(dc, HGDIOBJ(panel.brushes.input_bg.0));
        let edit_r = layout::scale(10, dpi);
        let _ = Gdi::RoundRect(dc, pad, edit_y, pad + content, edit_y + edit_box_height, edit_r, edit_r);

        Gdi::SelectObject(dc, HGDIOBJ(panel.brushes.list_bg.0));
        let list_bottom = (help_y - gap).max(list_y);
        let list_r = layout::scale(12, dpi);
        let _ = Gdi::RoundRect(dc, pad, list_y, pad + content, list_bottom, list_r, list_r);

        // Left accent pill beside the /recall heading.
        let pill_w = layout::scale(4, dpi).max(2);
        let pill_top = pad + layout::scale(4, dpi);
        let pill_bottom = (pad + heading_height - layout::scale(4, dpi)).max(pill_top + 4);
        let null_pen = Gdi::GetStockObject(Gdi::NULL_PEN);
        Gdi::SelectObject(dc, null_pen);
        Gdi::SelectObject(dc, HGDIOBJ(panel.brushes.accent.0));
        let _ = Gdi::RoundRect(dc, pad, pill_top, pad + pill_w, pill_bottom, pill_w, pill_w);

        if !panel.native_border {
            Gdi::SelectObject(dc, HGDIOBJ(panel.brushes.border.0));
            Gdi::SelectObject(dc, Gdi::GetStockObject(Gdi::NULL_BRUSH));
            let _ = Gdi::Rectangle(dc, 0, 0, width, height);
        }

        Gdi::SelectObject(dc, old_brush);
        Gdi::SelectObject(dc, old_pen);
    }
}

fn draw_list_item(draw: &DRAWITEMSTRUCT, panel: &Panel) {
    if draw.itemID == u32::MAX {
        return;
    }
    let hc = high_contrast_active();
    let selected = (draw.itemState.0 & ODS_SELECTED.0) != 0;
    let rect = draw.rcItem;
    let dc = draw.hDC;
    if hc {
        let bg = unsafe {
            Gdi::GetSysColorBrush(if selected {
                Gdi::COLOR_HIGHLIGHT
            } else {
                Gdi::COLOR_WINDOW
            })
        };
        let fg = unsafe {
            Gdi::GetSysColor(if selected {
                Gdi::COLOR_HIGHLIGHTTEXT
            } else {
                Gdi::COLOR_WINDOWTEXT
            })
        };
        unsafe {
            let _ = Gdi::FillRect(dc, &rect, bg);
            Gdi::SetBkMode(dc, Gdi::TRANSPARENT);
            Gdi::SetTextColor(dc, windows::Win32::Foundation::COLORREF(fg));
        }
        if let Some(entry) = panel
            .session
            .as_ref()
            .and_then(|s| s.results.get(draw.itemID as usize))
        {
            let status = entry.status.label();
            let label = if status.is_empty() {
                format!("{}  ·  {}", entry.title, entry.peer)
            } else {
                format!("{}  ·  {}  ·  {status}", entry.title, entry.peer)
            };
            let mut text_rect = rect;
            text_rect.left += layout::scale(8, panel.dpi);
            text_rect.right -= layout::scale(8, panel.dpi);
            let mut w = wide(&label);
            w.pop();
            unsafe {
                Gdi::DrawTextW(
                    dc,
                    &mut w,
                    &mut text_rect,
                    Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_END_ELLIPSIS | Gdi::DT_NOPREFIX,
                );
            }
        }
        return;
    }

    unsafe {
        let _ = Gdi::FillRect(dc, &rect, panel.brushes.list_bg);
        Gdi::SetBkMode(dc, Gdi::TRANSPARENT);
    }
    let pad_x = layout::scale(4, panel.dpi);
    let pad_y = layout::scale(2, panel.dpi);
    let pill = RECT {
        left: rect.left + pad_x,
        top: rect.top + pad_y,
        right: (rect.right - pad_x).max(rect.left + pad_x),
        bottom: (rect.bottom - pad_y).max(rect.top + pad_y),
    };
    if selected {
        let r = layout::scale(10, panel.dpi);
        unsafe {
            let sel_brush = Gdi::CreateSolidBrush(colorref(panel.theme.selection_bg));
            let null_pen = Gdi::GetStockObject(Gdi::NULL_PEN);
            let old_pen = Gdi::SelectObject(dc, null_pen);
            let old_brush = Gdi::SelectObject(dc, HGDIOBJ(sel_brush.0));
            let _ = Gdi::RoundRect(dc, pill.left, pill.top, pill.right, pill.bottom, r, r);
            if panel.theme.selection_bg != panel.theme.accent {
                let bar_w = layout::scale(3, panel.dpi).max(2);
                let bar_x = pill.left + layout::scale(6, panel.dpi);
                let bar_pad = layout::scale(7, panel.dpi);
                Gdi::SelectObject(dc, HGDIOBJ(panel.brushes.accent.0));
                let _ = Gdi::RoundRect(
                    dc,
                    bar_x,
                    pill.top + bar_pad,
                    bar_x + bar_w,
                    (pill.bottom - bar_pad).max(pill.top + bar_pad + 4),
                    bar_w,
                    bar_w,
                );
            }
            Gdi::SelectObject(dc, old_brush);
            Gdi::SelectObject(dc, old_pen);
            let _ = Gdi::DeleteObject(HGDIOBJ(sel_brush.0));
        }
    }

    let Some(entry) = panel
        .session
        .as_ref()
        .and_then(|s| s.results.get(draw.itemID as usize))
    else {
        return;
    };
    let status = entry.status.label();
    let label = if status.is_empty() {
        format!("{}  ·  {}", entry.title, entry.peer)
    } else {
        format!("{}  ·  {}  ·  {status}", entry.title, entry.peer)
    };
    let mut text_rect = pill;
    text_rect.left += layout::scale(if selected { 15 } else { 10 }, panel.dpi);
    text_rect.right -= layout::scale(10, panel.dpi);
    let fg = if selected {
        panel.theme.selection_text
    } else {
        panel.theme.text
    };
    let mut w = wide(&label);
    w.pop();
    unsafe {
        Gdi::SetTextColor(dc, colorref(fg));
        Gdi::DrawTextW(
            dc,
            &mut w,
            &mut text_rect,
            Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_END_ELLIPSIS | Gdi::DT_NOPREFIX,
        );
    }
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
