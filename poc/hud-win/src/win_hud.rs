use std::{
    cell::RefCell,
    error::Error as StdError,
    mem::{size_of, size_of_val},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            COLORREF, ERROR_ACCESS_DENIED, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
        },
        Graphics::{
            Dwm::{
                DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
                DWMWCP_ROUND, DwmSetWindowAttribute,
            },
            Gdi::{self, HBRUSH, HFONT, HGDIOBJ, HPEN},
        },
        System::{
            Console::*, LibraryLoader::GetModuleHandleW, SystemServices::SS_LEFTNOWORDWRAP,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            Controls::{
                DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETLIMITTEXT, EM_SETSEL, MEASUREITEMSTRUCT,
                ODS_SELECTED, WM_MOUSELEAVE,
            },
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
        win::{Clipboard, PasteTarget, flush_pending_restore},
    },
    layout::{self, LOCKED_BANNER_SIZE_DIP, RECALL_SIZE_DIP, Rect},
    recall_store::{Memory, RecallStore},
    win_anchor::{AnchorProbe, FocusTarget, work_area},
};

type RunResult<T = ()> = Result<T, Box<dyn StdError>>;

const HOTKEY_ID: i32 = 1;
const FOCUS_TIMER_ID: usize = 1;
const RECOVERY_TIMER_ID: usize = 2;
const FADE_TIMER_ID: usize = 3;
const FILTER_TIMER_ID: usize = 4;
const FILTER_DEBOUNCE_MS: u32 = 40;
const FOCUS_CHECK_MS: u32 = 100;
const FADE_TICK_MS: u32 = 16;
const FADE_DURATION_MS: f32 = 120.0;
const FADE_START_ALPHA: u8 = 20;
const ITEM_HEIGHT_DIP: i32 = 48;
const EDIT_ID: u16 = 100;
const LIST_ID: u16 = 101;
const FILTER_EVENT: u32 = WM_APP + 2;
const ACCEPT_EVENT: u32 = WM_APP + 3;
const CANCEL_EVENT: u32 = WM_APP + 4;
const RELAYOUT_EVENT: u32 = WM_APP + 5;
const LOST_FOCUS_EVENT: u32 = WM_APP + 6;
const SHUTDOWN_EVENT: u32 = WM_APP + 7;
const LOCK_CHANGED_EVENT: u32 = WM_APP + 8;
const THEME_CHANGED_EVENT: u32 = WM_APP + 9;
const PANEL_CLASS: PCWSTR = w!("TyperiaryRecallPanel");
const LOCKED_BANNER_TEXT: &str = "记忆库已锁定 · 按 Enter 打开控制台解锁 · Esc 取消";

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

/// Thread-safe wake handle that notifies a hosted Recall HUD message loop via `PostMessageW`
/// without any idle polling timer.
#[derive(Clone, Default)]
pub struct HudWakeHandle {
    stop: Arc<AtomicBool>,
    hwnd: Arc<AtomicUsize>,
}

impl HudWakeHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_stop(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            hwnd: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.post(SHUTDOWN_EVENT);
    }

    pub fn notify_lock_changed(&self) {
        self.post(LOCK_CHANGED_EVENT);
    }

    pub fn notify_theme_changed(&self) {
        self.post(THEME_CHANGED_EVENT);
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn attach(&self, hwnd: HWND) {
        self.hwnd.store(hwnd.0 as usize, Ordering::Release);
        if self.stop.load(Ordering::Acquire) {
            self.post(SHUTDOWN_EVENT);
        }
    }

    fn detach(&self) {
        self.hwnd.store(0, Ordering::Release);
    }

    fn post(&self, message: u32) {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let _ =
                unsafe { PostMessageW(Some(HWND(raw as *mut _)), message, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// Callback that queries memories for the Recall HUD.
pub type HudSearchFn = Arc<dyn Fn(&str) -> Vec<Memory> + Send + Sync>;

/// Host callbacks for running the Recall HUD inside the desktop daemon.
pub struct HudHost {
    pub wake: HudWakeHandle,
    pub search: HudSearchFn,
    pub is_locked: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_clear_cache: Option<Arc<dyn Fn() + Send + Sync>>,
    pub theme: Arc<dyn Fn() -> HudTheme + Send + Sync>,
    pub on_open_console: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Runs the Windows HUD message loop with the caller's static memories until the daemon exits.
pub fn run_daemon_with_store(hotkey_chord: &str, store: RecallStore) -> RunResult {
    let hotkey = parse_hotkey(hotkey_chord)?;
    set_process_dpi_awareness()?;
    let store = Arc::new(store);
    daemon(
        hotkey,
        None,
        Arc::new(move |query| store.search(query).into_iter().cloned().collect()),
    )
}

/// Runs on the calling thread until `wake.request_stop()` is called.
pub fn run_daemon_with_provider(
    hotkey_chord: &str,
    wake: HudWakeHandle,
    loader: Arc<dyn Fn() -> RecallStore + Send + Sync>,
) -> RunResult {
    run_daemon_with_provider_and_theme(hotkey_chord, wake, loader, Arc::new(HudTheme::default))
}

/// Runs on the calling thread until `wake.request_stop()` is called, reloading store & theme on open.
pub fn run_daemon_with_provider_and_theme(
    hotkey_chord: &str,
    wake: HudWakeHandle,
    loader: Arc<dyn Fn() -> RecallStore + Send + Sync>,
    theme_loader: Arc<dyn Fn() -> HudTheme + Send + Sync>,
) -> RunResult {
    let cache: Arc<std::sync::Mutex<Option<RecallStore>>> = Arc::new(std::sync::Mutex::new(None));
    let search_cache = Arc::clone(&cache);
    let clear_cache = Arc::clone(&cache);
    let load_store = Arc::clone(&loader);
    let search: HudSearchFn = Arc::new(move |query| {
        let mut slot = search_cache.lock().unwrap();
        let store = slot.get_or_insert_with(|| load_store());
        store.search(query).into_iter().cloned().collect()
    });
    let on_clear: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        *clear_cache.lock().unwrap() = None;
    });
    run_daemon_with_host(
        hotkey_chord,
        HudHost {
            wake,
            search,
            is_locked: Arc::new(|| false),
            on_clear_cache: Some(on_clear),
            theme: theme_loader,
            on_open_console: None,
        },
    )
}

/// Runs on the calling thread with direct search, privacy-lock awareness, theme lookup, and
/// `PostMessageW`-based shutdown wakeup (zero idle polling).
pub fn run_daemon_with_host(hotkey_chord: &str, host: HudHost) -> RunResult {
    let hotkey = parse_hotkey(hotkey_chord)?;
    set_process_dpi_awareness()?;
    let search = Arc::clone(&host.search);
    daemon(hotkey, Some(host), search)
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

struct WakeGuard<'a>(&'a HudWakeHandle);

impl Drop for WakeGuard<'_> {
    fn drop(&mut self) {
        self.0.detach();
    }
}

fn daemon(hotkey: Hotkey, host: Option<HudHost>, search: HudSearchFn) -> RunResult {
    let instance = instance()?;
    register_class(instance, PANEL_CLASS, panel_proc, host.is_some())?;
    let initial_theme = host
        .as_ref()
        .map_or_else(HudTheme::default, |h| (h.theme)());
    let panel = Box::new(Panel::new(instance, initial_theme)?);
    // SAFETY: `panel` lives on the heap for the entire function scope, is never mutably
    // aliased (all interior mutation goes through `RefCell<PanelState>` with guards dropped
    // before any Win32 callback), and `Panel::drop` clears GWLP_USERDATA before DestroyWindow.
    unsafe {
        SetWindowLongPtrW(
            panel.window.0,
            GWLP_USERDATA,
            (&*panel as *const Panel) as isize,
        );
    }
    panel.apply_theme(initial_theme);
    let _hotkey = RegisteredHotkey::new(panel.window.0, hotkey)?;
    let _wake_guard = host.as_ref().map(|h| {
        h.wake.attach(panel.window.0);
        WakeGuard(&h.wake)
    });
    let _console = host.is_none().then(ConsoleExit::new).transpose()?;
    let probe = AnchorProbe::new()?;
    let mut injector = ClipboardInjector::new(Clipboard::new(panel.window.0));
    let mut msg = MSG::default();
    if host.is_none() {
        println!(
            "Typeriary HUD ready. Press the registered hotkey to open Recall HUD. Exit with Ctrl+C."
        );
    }
    let message_loop_result = loop {
        if host.as_ref().is_some_and(|h| h.wake.is_stopped()) {
            break Ok(());
        }
        match next_message(&mut msg) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(error) => break Err(error),
        }
        if host.as_ref().is_some_and(|h| h.wake.is_stopped()) {
            break Ok(());
        }
        match msg.message {
            SHUTDOWN_EVENT if msg.hwnd == panel.window.0 => {
                break Ok(());
            }
            LOCK_CHANGED_EVENT if msg.hwnd == panel.window.0 => {
                let locked = host.as_ref().is_some_and(|h| (h.is_locked)());
                if locked {
                    if let Some(clear) = host.as_ref().and_then(|h| h.on_clear_cache.as_ref()) {
                        clear();
                    }
                    if let Some(target) = panel.active_target()
                        && unsafe { GetForegroundWindow() } == panel.window.0
                    {
                        target.restore_from(panel.window.0);
                    }
                    panel.hide();
                    panel.clear_controls();
                }
            }
            THEME_CHANGED_EVENT if msg.hwnd == panel.window.0 => {
                if let Some(host) = &host {
                    panel.apply_theme((host.theme)());
                }
            }
            WM_HOTKEY if msg.hwnd == panel.window.0 && msg.wParam.0 == HOTKEY_ID as usize => {
                if !panel.is_open() {
                    let target = FocusTarget::capture();
                    if let Some(host) = &host {
                        panel.apply_theme((host.theme)());
                        if host.wake.is_stopped() {
                            break Ok(());
                        }
                        if (host.is_locked)() {
                            if let Some(clear) = &host.on_clear_cache {
                                clear();
                            }
                            if let Err(err) = panel.show_locked(&probe, target) {
                                eprintln!("Recall HUD locked banner: {err}");
                            }
                            continue;
                        }
                        if let Some(clear) = &host.on_clear_cache {
                            clear();
                        }
                    }
                    if let Err(err) = panel.show(&probe, target, search.as_ref()) {
                        eprintln!("Recall HUD: {err}");
                    }
                }
            }
            WM_TIMER if msg.hwnd == panel.window.0 => match msg.wParam.0 {
                FOCUS_TIMER_ID => {
                    if panel.is_open() && unsafe { GetForegroundWindow() } != panel.window.0 {
                        panel.hide();
                    }
                }
                FADE_TIMER_ID => {
                    panel.step_fade();
                }
                FILTER_TIMER_ID => {
                    let _ = unsafe { KillTimer(Some(panel.window.0), FILTER_TIMER_ID) };
                    post(panel.window.0, FILTER_EVENT);
                }
                RECOVERY_TIMER_ID => {
                    if injector.recover().is_ok() {
                        let _ = unsafe { KillTimer(Some(panel.window.0), RECOVERY_TIMER_ID) };
                    }
                }
                _ => {}
            },
            LOST_FOCUS_EVENT if msg.hwnd == panel.window.0 => {
                if panel.is_open() && unsafe { GetForegroundWindow() } != panel.window.0 {
                    panel.hide();
                }
            }
            FILTER_EVENT if msg.hwnd == panel.window.0 => {
                if host.as_ref().is_some_and(|h| (h.is_locked)()) {
                    panel.hide();
                    panel.clear_controls();
                } else {
                    panel.refresh(search.as_ref());
                }
            }
            ACCEPT_EVENT | CANCEL_EVENT if msg.hwnd == panel.window.0 => {
                finish_panel(
                    &panel,
                    &mut injector,
                    msg.message == ACCEPT_EVENT,
                    search.as_ref(),
                    host.as_ref().and_then(|h| h.on_open_console.as_deref()),
                    host.is_none(),
                );
            }
            RELAYOUT_EVENT if msg.hwnd == panel.window.0 => {
                if let Some((anchor, locked)) = panel.active_layout()
                    && let Err(err) = panel.place(anchor, locked)
                {
                    eprintln!("Recall HUD layout: {err}");
                }
            }
            WM_KEYDOWN | WM_KEYUP if panel.owns_key(&msg) => {
                if !panel.key_message(&msg, search.as_ref()) {
                    dispatch(&msg);
                }
            }
            WM_CHAR if panel.should_forward_list_char(&msg) => {
                panel.forward_char_to_edit(&msg);
            }
            _ => dispatch(&msg),
        }
    };
    if let Some(target) = panel.active_target() {
        target.restore_from(panel.window.0);
    }
    panel.hide();
    // Flush any pending delayed restore before destroying the HWND that owns temporary data.
    flush_pending_restore(panel.window.0);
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
    panel: &Panel,
    injector: &mut ClipboardInjector<Clipboard>,
    accept: bool,
    search: &dyn Fn(&str) -> Vec<Memory>,
    on_open_console: Option<&(dyn Fn() + Send + Sync)>,
    start_recovery_timer: bool,
) {
    if unsafe { GetForegroundWindow() } != panel.window.0 {
        panel.hide();
        return;
    }
    let Some((original, locked)) = panel.active_session_info() else {
        return;
    };
    if locked {
        panel.hide();
        if accept && let Some(open_console) = on_open_console {
            open_console();
            return;
        }
        if !original.restore_from(panel.window.0)
            && unsafe { GetForegroundWindow() } == panel.window.0
        {
            eprintln!("Recall HUD: could not return focus to the original window");
        }
        return;
    }
    panel.refresh(search);
    if accept {
        let Some(memory) = panel.selected() else {
            return;
        };
        let target = PasteTarget {
            original,
            panel: panel.window.0,
        };
        if let Err(err) = injector.inject(target, &memory.text) {
            eprintln!("Recall HUD paste: {err}");
            if start_recovery_timer {
                let _ = unsafe { SetTimer(Some(panel.window.0), RECOVERY_TIMER_ID, 250, None) };
            }
        }
    }
    if !original.restore_from(panel.window.0) && unsafe { GetForegroundWindow() } == panel.window.0
    {
        eprintln!("Recall HUD: could not return focus to the original window");
    }
    panel.hide();
}

struct Session {
    target: FocusTarget,
    anchor: Rect,
    locked: bool,
    query: Option<String>,
    query_terms: Vec<String>,
    results: Vec<Memory>,
}

struct RowDib {
    width: i32,
    height: i32,
    mem_dc: Gdi::HDC,
    dib: Gdi::HBITMAP,
    old_bmp: HGDIOBJ,
    bits: *mut core::ffi::c_void,
}

impl RowDib {
    fn acquire(reference_dc: Gdi::HDC, width: i32, height: i32) -> Option<Self> {
        let bmi = Gdi::BITMAPINFO {
            bmiHeader: Gdi::BITMAPINFOHEADER {
                biSize: size_of::<Gdi::BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: Gdi::BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let mem_dc = unsafe { Gdi::CreateCompatibleDC(Some(reference_dc)) };
        if mem_dc.is_invalid() {
            return None;
        }
        let Ok(dib) = (unsafe {
            Gdi::CreateDIBSection(Some(mem_dc), &bmi, Gdi::DIB_RGB_COLORS, &mut bits, None, 0)
        }) else {
            unsafe {
                let _ = Gdi::DeleteDC(mem_dc);
            }
            return None;
        };
        if bits.is_null() {
            unsafe {
                let _ = Gdi::DeleteObject(HGDIOBJ(dib.0));
                let _ = Gdi::DeleteDC(mem_dc);
            }
            return None;
        }
        let old_bmp = unsafe { Gdi::SelectObject(mem_dc, HGDIOBJ(dib.0)) };
        Some(Self {
            width,
            height,
            mem_dc,
            dib,
            old_bmp,
            bits,
        })
    }
}

impl Drop for RowDib {
    fn drop(&mut self) {
        unsafe {
            Gdi::SelectObject(self.mem_dc, self.old_bmp);
            let _ = Gdi::DeleteObject(HGDIOBJ(self.dib.0));
            let _ = Gdi::DeleteDC(self.mem_dc);
        }
    }
}

struct PanelState {
    fonts: Option<Fonts>,
    dpi: u32,
    theme: HudTheme,
    brushes: GdiBrushes,
    high_contrast: bool,
    row_dib: RefCell<Option<RowDib>>,
    native_border: bool,
    session: Option<Session>,
    action_key: Option<VIRTUAL_KEY>,
    hover_index: Option<usize>,
    fade_start: Option<Instant>,
}

struct Panel {
    window: Window,
    heading: HWND,
    edit: HWND,
    list: HWND,
    help: HWND,
    list_orig_proc: WNDPROC,
    state: RefCell<PanelState>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            if let Some(orig) = self.list_orig_proc {
                SetWindowLongPtrW(self.list, GWLP_WNDPROC, orig as usize as isize);
            }
            SetWindowLongPtrW(self.window.0, GWLP_USERDATA, 0);
        }
    }
}

impl Panel {
    fn new(instance: HINSTANCE, theme: HudTheme) -> RunResult<Self> {
        let window = Window::new(
            instance,
            PANEL_CLASS,
            w!("Typeriary 记忆检索浮窗"),
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
            WS_POPUP | WS_CLIPCHILDREN,
        )?;
        let _ = unsafe { SetLayeredWindowAttributes(window.0, COLORREF(0), 255, LWA_ALPHA) };
        let heading = child(
            &window,
            w!("STATIC"),
            w!("记忆检索浮窗"),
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
            w!("↑ ↓ / PgUp PgDn 选择  ·  Enter 粘贴  ·  Esc 取消"),
            WINDOW_STYLE(SS_LEFTNOWORDWRAP.0),
            0,
        )?;
        send(edit, EM_SETLIMITTEXT, 256, 0);
        let hint = wide("搜索工作记忆，支持 peer: / app: 筛选…");
        send(edit, EM_SETCUEBANNER, 1, hint.as_ptr() as isize);
        let prev_proc = unsafe {
            SetWindowLongPtrW(
                list,
                GWLP_WNDPROC,
                list_subclass_proc as *const () as usize as isize,
            )
        };
        let list_orig_proc: WNDPROC = if prev_proc != 0 {
            // SAFETY: Win32 returns the previous window procedure pointer for the standard LISTBOX class.
            Some(unsafe {
                std::mem::transmute::<
                    usize,
                    unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
                >(prev_proc as usize)
            })
        } else {
            None
        };
        Ok(Self {
            window,
            heading,
            edit,
            list,
            help,
            list_orig_proc,
            state: RefCell::new(PanelState {
                fonts: None,
                dpi: 96,
                brushes: GdiBrushes::new(&theme),
                high_contrast: high_contrast_active(),
                row_dib: RefCell::new(None),
                theme,
                native_border: false,
                session: None,
                action_key: None,
                hover_index: None,
                fade_start: None,
            }),
        })
    }

    fn is_open(&self) -> bool {
        self.state.borrow().session.is_some()
    }

    fn active_target(&self) -> Option<FocusTarget> {
        self.state.borrow().session.as_ref().map(|s| s.target)
    }

    fn active_session_info(&self) -> Option<(FocusTarget, bool)> {
        self.state
            .borrow()
            .session
            .as_ref()
            .map(|s| (s.target, s.locked))
    }

    fn active_layout(&self) -> Option<(Rect, bool)> {
        self.state
            .borrow()
            .session
            .as_ref()
            .map(|s| (s.anchor, s.locked))
    }

    fn apply_theme(&self, theme: HudTheme) {
        let native_border = apply_dwm_style(self.window.0, &theme);
        {
            let mut state = self.state.borrow_mut();
            if state.theme != theme {
                state.theme = theme;
                state.brushes = GdiBrushes::new(&theme);
            }
            state.high_contrast = high_contrast_active();
            state.native_border = native_border;
        }
        let _ = unsafe { Gdi::InvalidateRect(Some(self.window.0), None, true) };
        for control in [self.heading, self.edit, self.list, self.help] {
            let _ = unsafe { Gdi::InvalidateRect(Some(control), None, true) };
        }
    }

    fn show(
        &self,
        probe: &AnchorProbe,
        target: Option<FocusTarget>,
        search: &dyn Fn(&str) -> Vec<Memory>,
    ) -> RunResult {
        let target = target.ok_or("No active window to return to")?;
        let (source, anchor) = probe
            .read(target)
            .preferred()
            .ok_or("No position for Recall HUD")?;
        if !target.has_focus() {
            return Err("Foreground focus changed while opening Recall HUD".into());
        }
        self.place(anchor, false)?;
        set_text(self.heading, "记忆检索浮窗")?;
        set_text(self.edit, "")?;
        let _ = unsafe { ShowWindow(self.edit, SW_SHOW) };
        let _ = unsafe { ShowWindow(self.list, SW_SHOW) };
        {
            let mut state = self.state.borrow_mut();
            state.hover_index = None;
            state.action_key = None;
            state.session = Some(Session {
                target,
                anchor,
                locked: false,
                query: None,
                query_terms: Vec::new(),
                results: Vec::new(),
            });
        }
        self.refresh(search);
        if unsafe { GetForegroundWindow() } != target.window {
            self.hide();
            return Err("Foreground changed before Recall HUD opened".into());
        }
        self.begin_fade_and_show(source, self.edit)
    }

    fn show_locked(&self, probe: &AnchorProbe, target: Option<FocusTarget>) -> RunResult {
        let target = target.ok_or("No active window to return to")?;
        let (source, anchor) = probe
            .read(target)
            .preferred()
            .ok_or("No position for Recall HUD")?;
        if !target.has_focus() {
            return Err("Foreground focus changed while opening Recall HUD".into());
        }
        self.clear_controls();
        let _ = unsafe { ShowWindow(self.edit, SW_HIDE) };
        let _ = unsafe { ShowWindow(self.list, SW_HIDE) };
        set_text(self.heading, "记忆检索浮窗")?;
        set_text(self.help, LOCKED_BANNER_TEXT)?;
        self.place(anchor, true)?;
        {
            let mut state = self.state.borrow_mut();
            state.hover_index = None;
            state.action_key = None;
            state.session = Some(Session {
                target,
                anchor,
                locked: true,
                query: None,
                query_terms: Vec::new(),
                results: Vec::new(),
            });
        }
        if unsafe { GetForegroundWindow() } != target.window {
            self.hide();
            return Err("Foreground changed before Recall HUD opened".into());
        }
        self.begin_fade_and_show(source, self.window.0)
    }

    fn begin_fade_and_show(&self, source: layout::AnchorSource, focus_hwnd: HWND) -> RunResult {
        let animate = animations_enabled();
        if animate {
            let _ = unsafe {
                SetLayeredWindowAttributes(self.window.0, COLORREF(0), FADE_START_ALPHA, LWA_ALPHA)
            };
            self.state.borrow_mut().fade_start = Some(Instant::now());
        } else {
            let _ =
                unsafe { SetLayeredWindowAttributes(self.window.0, COLORREF(0), 255, LWA_ALPHA) };
            self.state.borrow_mut().fade_start = None;
        }
        if let Err(err) = show_without_activation(self.window.0) {
            self.hide();
            return Err(err.into());
        }
        let _ = unsafe { SetForegroundWindow(self.window.0) };
        if unsafe { GetForegroundWindow() } != self.window.0 {
            self.hide();
            return Err(format!("Windows declined to activate Recall HUD at {source:?}").into());
        }
        let _ = unsafe { SetFocus(Some(focus_hwnd)) };
        let _ = unsafe { SetTimer(Some(self.window.0), FOCUS_TIMER_ID, FOCUS_CHECK_MS, None) };
        if animate {
            let _ = unsafe { SetTimer(Some(self.window.0), FADE_TIMER_ID, FADE_TICK_MS, None) };
        }
        Ok(())
    }

    fn step_fade(&self) {
        let started = self.state.borrow().fade_start;
        let Some(started) = started else {
            let _ = unsafe { KillTimer(Some(self.window.0), FADE_TIMER_ID) };
            return;
        };
        let elapsed_ms = started.elapsed().as_secs_f32() * 1000.0;
        let (alpha, done) = fade_alpha(elapsed_ms);
        let _ = unsafe { SetLayeredWindowAttributes(self.window.0, COLORREF(0), alpha, LWA_ALPHA) };
        if done {
            self.state.borrow_mut().fade_start = None;
            let _ = unsafe { KillTimer(Some(self.window.0), FADE_TIMER_ID) };
        }
    }

    fn place(&self, anchor: Rect, locked: bool) -> RunResult {
        let work = work_area(anchor)?;
        let size_dip = if locked {
            LOCKED_BANNER_SIZE_DIP
        } else {
            RECALL_SIZE_DIP
        };
        let placement = layout::place_recall_sized(anchor, work, size_dip)
            .ok_or("Monitor work area is empty")?;
        position(self.window.0, placement.rect)?;
        let dpi = work.dpi;
        let (heading_font, body_font, meta_font, theme, old_fonts) = {
            let mut state = self.state.borrow_mut();
            state.dpi = dpi;
            state.high_contrast = high_contrast_active();
            let need_fonts = state.fonts.as_ref().is_none_or(|fonts| fonts.dpi != dpi);
            let old = if need_fonts {
                state.fonts.replace(Fonts::new(dpi))
            } else {
                None
            };
            let fonts = state.fonts.as_ref().unwrap();
            (fonts.heading, fonts.body, fonts.meta, state.theme, old)
        };
        send(self.heading, WM_SETFONT, heading_font.0 as usize, 1);
        send(self.edit, WM_SETFONT, body_font.0 as usize, 1);
        send(self.list, WM_SETFONT, body_font.0 as usize, 1);
        send(
            self.help,
            WM_SETFONT,
            if locked { body_font.0 } else { meta_font.0 } as usize,
            1,
        );
        // Drop previous HFONTs only after all child controls switch to the new handles.
        drop(old_fonts);
        send(
            self.list,
            LB_SETITEMHEIGHT,
            0,
            layout::scale(ITEM_HEIGHT_DIP, dpi).max(32) as isize,
        );
        let (width, height) = client_size(self.window.0)?;
        let pad = layout::scale(14, dpi);
        let content = (width - 2 * pad).max(0);
        let heading_inset = layout::scale(10, dpi);
        let heading_height = layout::scale(22, dpi);
        if locked {
            let gap = layout::scale(8, dpi);
            let banner_y = pad + heading_height + gap;
            let banner_h = (height - banner_y - pad).max(layout::scale(22, dpi));
            child_pos(
                self.heading,
                width,
                height,
                pad + heading_inset,
                pad,
                (content - heading_inset).max(0),
                heading_height,
            )?;
            child_pos(self.help, width, height, pad, banner_y, content, banner_h)?;
        } else {
            let edit_box_height = layout::scale(34, dpi);
            let edit_inset_x = layout::scale(10, dpi);
            let edit_inset_y = layout::scale(7, dpi);
            let list_inset = layout::scale(3, dpi);
            let gap = layout::scale(10, dpi);
            let help_height = layout::scale(18, dpi);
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
        }
        let native_border = apply_dwm_style(self.window.0, &theme);
        self.state.borrow_mut().native_border = native_border;
        let _ = unsafe { Gdi::InvalidateRect(Some(self.window.0), None, true) };
        Ok(())
    }

    fn clear_controls(&self) {
        let _ = set_text(self.edit, "");
        send(self.list, LB_RESETCONTENT, 0, 0);
    }

    fn hide(&self) {
        let _ = unsafe { KillTimer(Some(self.window.0), FOCUS_TIMER_ID) };
        let _ = unsafe { KillTimer(Some(self.window.0), FADE_TIMER_ID) };
        let _ = unsafe { KillTimer(Some(self.window.0), FILTER_TIMER_ID) };
        {
            let mut state = self.state.borrow_mut();
            state.session = None;
            state.action_key = None;
            state.hover_index = None;
            state.fade_start = None;
        }
        let _ = unsafe { ShowWindow(self.window.0, SW_HIDE) };
    }

    fn refresh(&self, search: &dyn Fn(&str) -> Vec<Memory>) {
        {
            let state = self.state.borrow();
            let Some(session) = &state.session else {
                return;
            };
            if session.locked {
                return;
            }
        }
        let query = get_text(self.edit, 257);
        {
            let state = self.state.borrow();
            let Some(session) = &state.session else {
                return;
            };
            if session.query.as_ref() == Some(&query) {
                return;
            }
        }
        let results = search(&query);
        let terms = query_highlight_terms(&query);
        let labels: Vec<Vec<u16>> = results
            .iter()
            .map(|entry| {
                let primary = primary_row_text(entry);
                wide(&primary)
            })
            .collect();
        {
            let mut state = self.state.borrow_mut();
            let Some(session) = &mut state.session else {
                return;
            };
            if session.locked {
                return;
            }
            session.results = results;
            session.query = Some(query);
            session.query_terms = terms;
            state.hover_index = None;
        }
        send(self.list, WM_SETREDRAW, 0, 0);
        send(self.list, LB_RESETCONTENT, 0, 0);
        let mut kept = Vec::with_capacity(labels.len());
        for wide_label in &labels {
            kept.push(send(self.list, LB_ADDSTRING, 0, wide_label.as_ptr() as isize) >= 0);
        }
        let result_count = {
            let mut state = self.state.borrow_mut();
            if let Some(session) = &mut state.session {
                let mut iter = kept.into_iter();
                session.results.retain(|_| iter.next().unwrap_or(false));
                session.results.len()
            } else {
                0
            }
        };
        if result_count > 0 {
            send(self.list, LB_SETCURSEL, 0, 0);
        }
        send(self.list, WM_SETREDRAW, 1, 0);
        let _ = unsafe { Gdi::InvalidateRect(Some(self.list), None, true) };
        let help = if result_count == 0 {
            "没有匹配的记忆  ·  Esc 取消"
        } else {
            "↑ ↓ / PgUp PgDn 选择  ·  Enter 粘贴  ·  Esc 取消"
        };
        let _ = set_text(self.help, help);
    }

    fn selected(&self) -> Option<Memory> {
        let index = usize::try_from(send(self.list, LB_GETCURSEL, 0, 0)).ok()?;
        self.state
            .borrow()
            .session
            .as_ref()?
            .results
            .get(index)
            .cloned()
    }

    fn owns_key(&self, msg: &MSG) -> bool {
        self.state.borrow().session.is_some()
            && [self.edit, self.list, self.window.0].contains(&msg.hwnd)
    }

    fn should_forward_list_char(&self, msg: &MSG) -> bool {
        if msg.hwnd != self.list {
            return false;
        }
        let state = self.state.borrow();
        let Some(session) = &state.session else {
            return false;
        };
        if session.locked {
            return false;
        }
        let code = msg.wParam.0 as u32;
        code >= 0x20 && code != 0x7f
    }

    fn forward_char_to_edit(&self, msg: &MSG) {
        let _ = unsafe { SetFocus(Some(self.edit)) };
        let len = get_text(self.edit, 257).encode_utf16().count();
        send(self.edit, EM_SETSEL, len, len as isize);
        send(self.edit, msg.message, msg.wParam.0, msg.lParam.0);
    }

    fn page_step(&self) -> isize {
        let dpi = self.state.borrow().dpi;
        let item_h = layout::scale(ITEM_HEIGHT_DIP, dpi).max(32);
        let list_h = client_size(self.list).map_or(item_h * 4, |(_, h)| h);
        (list_h / item_h).max(1) as isize
    }

    fn key_message(&self, msg: &MSG, search: &dyn Fn(&str) -> Vec<Memory>) -> bool {
        let key = VIRTUAL_KEY(msg.wParam.0 as u16);
        let (action_key, locked) = {
            let state = self.state.borrow();
            (
                state.action_key,
                state.session.as_ref().is_some_and(|s| s.locked),
            )
        };
        match (msg.message, key) {
            (WM_KEYUP, VK_RETURN | VK_ESCAPE) if action_key == Some(key) => {
                self.state.borrow_mut().action_key = None;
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
            (WM_KEYDOWN, VK_RETURN | VK_ESCAPE) if action_key == Some(key) => true,
            (WM_KEYDOWN, VK_RETURN | VK_ESCAPE) if locked || !ime_composing(self.edit) => {
                // On key-up the originating app cannot receive an auto-repeated Enter.
                self.state.borrow_mut().action_key = Some(key);
                true
            }
            (WM_KEYDOWN, VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT)
                if !locked && !ime_composing(self.edit) =>
            {
                self.refresh(search);
                let count = self
                    .state
                    .borrow()
                    .session
                    .as_ref()
                    .map_or(0, |session| session.results.len());
                if count > 0 {
                    let index = send(self.list, LB_GETCURSEL, 0, 0).max(0);
                    let step = match key {
                        VK_UP => -1,
                        VK_DOWN => 1,
                        VK_PRIOR => -self.page_step(),
                        VK_NEXT => self.page_step(),
                        _ => 0,
                    };
                    send(
                        self.list,
                        LB_SETCURSEL,
                        (index + step).clamp(0, count as isize - 1) as usize,
                        0,
                    );
                }
                true
            }
            (WM_KEYDOWN, VK_BACK) if !locked && msg.hwnd == self.list => {
                self.forward_char_to_edit(msg);
                true
            }
            (WM_KEYDOWN, VK_TAB) if !locked => {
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

unsafe extern "system" fn list_subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let parent = unsafe { GetParent(hwnd) }.ok();
    let panel = parent
        .and_then(|p| unsafe { (GetWindowLongPtrW(p, GWLP_USERDATA) as *const Panel).as_ref() });
    let orig = panel.and_then(|p| p.list_orig_proc);
    if let Some(panel) = panel {
        match message {
            WM_MOUSEMOVE => {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = unsafe { TrackMouseEvent(&mut tme) };
                let hit = if let Some(orig_fn) = orig {
                    unsafe {
                        CallWindowProcW(Some(orig_fn), hwnd, LB_ITEMFROMPOINT, WPARAM(0), lparam)
                    }
                    .0
                } else {
                    -1
                };
                let new_hover = if hit >= 0 && ((hit >> 16) & 0xffff) == 0 {
                    let idx = (hit & 0xffff) as usize;
                    panel
                        .state
                        .try_borrow()
                        .ok()
                        .and_then(|s| s.session.as_ref().map(|sess| idx < sess.results.len()))
                        .filter(|&valid| valid)
                        .map(|_| idx)
                } else {
                    None
                };
                let changed = panel.state.try_borrow_mut().ok().and_then(|mut s| {
                    if s.hover_index != new_hover {
                        let old = s.hover_index;
                        s.hover_index = new_hover;
                        Some((old, new_hover))
                    } else {
                        None
                    }
                });
                if let Some((old, new)) = changed {
                    invalidate_list_item(hwnd, orig, old);
                    invalidate_list_item(hwnd, orig, new);
                }
            }
            WM_MOUSELEAVE => {
                let old = panel
                    .state
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut s| s.hover_index.take());
                invalidate_list_item(hwnd, orig, old);
            }
            _ => {}
        }
    }
    if let Some(orig_fn) = orig {
        unsafe { CallWindowProcW(Some(orig_fn), hwnd, message, wparam, lparam) }
    } else {
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}

fn invalidate_list_item(hwnd: HWND, orig: WNDPROC, index: Option<usize>) {
    let Some(index) = index else {
        return;
    };
    let mut rect = RECT::default();
    let ok = if let Some(orig_fn) = orig {
        unsafe {
            CallWindowProcW(
                Some(orig_fn),
                hwnd,
                LB_GETITEMRECT,
                WPARAM(index),
                LPARAM((&raw mut rect) as isize),
            )
        }
        .0 >= 0
    } else {
        false
    };
    if ok {
        let _ = unsafe { Gdi::InvalidateRect(Some(hwnd), Some(&rect), false) };
    }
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
                && let Ok(state) = panel.state.try_borrow()
                && !state.high_contrast
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                let mut rect = RECT::default();
                if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
                    unsafe {
                        let _ = Gdi::FillRect(dc, &rect, state.brushes.bg);
                    }
                    return LRESULT(1);
                }
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_PAINT => {
            if let Some(panel) = panel
                && let Ok(state) = panel.state.try_borrow()
                && !state.high_contrast
            {
                let mut ps = Gdi::PAINTSTRUCT::default();
                let dc = unsafe { Gdi::BeginPaint(hwnd, &mut ps) };
                paint_panel_chrome(dc, panel.window.0, &state);
                let _ = unsafe { Gdi::EndPaint(hwnd, &ps) };
                return LRESULT(0);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_CTLCOLORSTATIC => {
            if let Some(panel) = panel
                && let Ok(state) = panel.state.try_borrow()
                && !state.high_contrast
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                let control = HWND(lparam.0 as *mut _);
                let locked = state.session.as_ref().is_some_and(|s| s.locked);
                unsafe {
                    Gdi::SetBkColor(dc, colorref(state.theme.bg));
                    let text = if control == panel.help && !locked {
                        state.theme.text_muted
                    } else {
                        state.theme.text
                    };
                    Gdi::SetTextColor(dc, colorref(text));
                }
                return LRESULT(state.brushes.bg.0 as isize);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_CTLCOLOREDIT => {
            if let Some(panel) = panel
                && let Ok(state) = panel.state.try_borrow()
                && !state.high_contrast
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                unsafe {
                    Gdi::SetBkColor(dc, colorref(state.theme.input_bg));
                    Gdi::SetTextColor(dc, colorref(state.theme.text));
                }
                return LRESULT(state.brushes.input_bg.0 as isize);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_CTLCOLORLISTBOX => {
            if let Some(panel) = panel
                && let Ok(state) = panel.state.try_borrow()
                && !state.high_contrast
            {
                let dc = Gdi::HDC(wparam.0 as *mut _);
                unsafe {
                    Gdi::SetBkColor(dc, colorref(state.theme.list_bg));
                    Gdi::SetTextColor(dc, colorref(state.theme.text));
                }
                return LRESULT(state.brushes.list_bg.0 as isize);
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_MEASUREITEM => {
            let measure = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
            let dpi = panel
                .and_then(|p| p.state.try_borrow().ok().map(|s| s.dpi))
                .unwrap_or(96);
            measure.itemHeight = layout::scale(ITEM_HEIGHT_DIP, dpi).max(32) as u32;
            return LRESULT(1);
        }
        WM_DRAWITEM => {
            if let Some(panel) = panel
                && let Ok(state) = panel.state.try_borrow()
            {
                let draw = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
                if draw.CtlID == u32::from(LIST_ID) {
                    draw_list_item(draw, &state);
                    return LRESULT(1);
                }
            }
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        WM_COMMAND => match (wparam.0 as u16, (wparam.0 >> 16) as u32) {
            (EDIT_ID, EN_CHANGE) => {
                let _ = unsafe { SetTimer(Some(hwnd), FILTER_TIMER_ID, FILTER_DEBOUNCE_MS, None) };
            }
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

const fn colorref(rgb: [u8; 3]) -> COLORREF {
    COLORREF((rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16))
}

fn blend_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2])]
}

fn fade_alpha(elapsed_ms: f32) -> (u8, bool) {
    let t = (elapsed_ms / FADE_DURATION_MS).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - t).powi(3);
    let start = f32::from(FADE_START_ALPHA);
    let alpha = (start + (255.0 - start) * eased)
        .round()
        .clamp(start, 255.0) as u8;
    (alpha, t >= 1.0)
}

struct GdiBrushes {
    bg: HBRUSH,
    input_bg: HBRUSH,
    list_bg: HBRUSH,
    accent: HBRUSH,
    hl_selected: HBRUSH,
    border: HPEN,
}

impl GdiBrushes {
    fn new(theme: &HudTheme) -> Self {
        let sel_hl = if theme.selection_bg == theme.accent {
            blend_rgb(theme.selection_bg, theme.selection_text, 0.24)
        } else {
            theme.accent
        };
        unsafe {
            Self {
                bg: Gdi::CreateSolidBrush(colorref(theme.bg)),
                input_bg: Gdi::CreateSolidBrush(colorref(theme.input_bg)),
                list_bg: Gdi::CreateSolidBrush(colorref(theme.list_bg)),
                accent: Gdi::CreateSolidBrush(colorref(theme.accent)),
                hl_selected: Gdi::CreateSolidBrush(colorref(sel_hl)),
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
            let _ = Gdi::DeleteObject(HGDIOBJ(self.hl_selected.0));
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

fn animations_enabled() -> bool {
    if high_contrast_active() {
        return false;
    }
    let mut enabled = BOOL(1);
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            Default::default(),
        )
    }
    .is_ok()
        && enabled.as_bool()
}

fn apply_dwm_style(window: HWND, theme: &HudTheme) -> bool {
    if high_contrast_active() {
        return false;
    }
    let dark = BOOL::from(theme.dark_mode);
    let corner = DWMWCP_ROUND;
    let border = colorref(theme.border).0;
    unsafe {
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of_val(&dark) as u32,
        );
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of_val(&corner) as u32,
        );
        DwmSetWindowAttribute(
            window,
            DWMWA_BORDER_COLOR,
            (&raw const border).cast(),
            size_of_val(&border) as u32,
        )
        .is_ok()
    }
}

fn paint_panel_chrome(dc: Gdi::HDC, window: HWND, state: &PanelState) {
    let Ok((width, height)) = client_size(window) else {
        return;
    };
    let dpi = state.dpi;
    let pad = layout::scale(14, dpi);
    let content = (width - 2 * pad).max(0);
    let heading_height = layout::scale(22, dpi);
    let locked = state.session.as_ref().is_some_and(|s| s.locked);

    unsafe {
        let old_pen = Gdi::SelectObject(dc, HGDIOBJ(state.brushes.border.0));
        let old_brush = Gdi::SelectObject(dc, HGDIOBJ(state.brushes.input_bg.0));

        if !locked {
            let edit_box_height = layout::scale(34, dpi);
            let gap = layout::scale(10, dpi);
            let help_height = layout::scale(18, dpi);
            let edit_y = pad + heading_height + gap;
            let list_y = edit_y + edit_box_height + gap;
            let help_y = height - pad - help_height;

            let edit_r = layout::scale(10, dpi);
            let _ = Gdi::RoundRect(
                dc,
                pad,
                edit_y,
                pad + content,
                edit_y + edit_box_height,
                edit_r,
                edit_r,
            );

            Gdi::SelectObject(dc, HGDIOBJ(state.brushes.list_bg.0));
            let list_bottom = (help_y - gap).max(list_y);
            let list_r = layout::scale(12, dpi);
            let _ = Gdi::RoundRect(dc, pad, list_y, pad + content, list_bottom, list_r, list_r);
        }

        // Left accent pill beside the Recall HUD heading.
        let pill_w = layout::scale(4, dpi).max(2);
        let pill_top = pad + layout::scale(3, dpi);
        let pill_bottom = (pad + heading_height - layout::scale(3, dpi)).max(pill_top + 4);
        let null_pen = Gdi::GetStockObject(Gdi::NULL_PEN);
        Gdi::SelectObject(dc, null_pen);
        Gdi::SelectObject(dc, HGDIOBJ(state.brushes.accent.0));
        let _ = Gdi::RoundRect(dc, pad, pill_top, pad + pill_w, pill_bottom, pill_w, pill_w);

        if !state.native_border {
            Gdi::SelectObject(dc, HGDIOBJ(state.brushes.border.0));
            Gdi::SelectObject(dc, Gdi::GetStockObject(Gdi::NULL_BRUSH));
            let _ = Gdi::Rectangle(dc, 0, 0, width, height);
        }

        Gdi::SelectObject(dc, old_brush);
        Gdi::SelectObject(dc, old_pen);
    }
}

fn collapse_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(256));
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn primary_row_text(entry: &Memory) -> String {
    let collapsed = collapse_text(&entry.text);
    if !collapsed.is_empty() {
        collapsed
    } else {
        collapse_text(&entry.title)
    }
}

fn format_row_meta(entry: &Memory) -> String {
    let peer = entry.peer.trim();
    let title = entry.title.trim();
    let app = entry.tags.trim();
    let secondary = if !title.is_empty() { title } else { app };
    let status = entry.status.label();
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if !peer.is_empty() {
        parts.push(peer);
    }
    if !secondary.is_empty()
        && !parts
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(secondary))
    {
        parts.push(secondary);
    }
    if !status.is_empty() {
        parts.push(status);
    }
    parts.join(" · ")
}

fn query_highlight_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for raw in query.split_whitespace() {
        if let Some((prefix, _)) = raw.split_once(':')
            && ["peer", "app", "tag", "status"]
                .iter()
                .any(|field| prefix.eq_ignore_ascii_case(field))
        {
            continue;
        }
        let lowered = raw.to_lowercase();
        if !lowered.is_empty() && !terms.contains(&lowered) {
            terms.push(lowered);
        }
    }
    terms
}

fn find_match_spans(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }
    // Map each lowered UTF-8 byte index back to its original UTF-8 byte span in `text`.
    let mut lowered = String::with_capacity(text.len());
    let mut orig_start: Vec<usize> = Vec::with_capacity(text.len());
    let mut orig_end: Vec<usize> = Vec::with_capacity(text.len());
    for (byte_idx, ch) in text.char_indices() {
        let ch_end = byte_idx + ch.len_utf8();
        for lower_ch in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let encoded = lower_ch.encode_utf8(&mut buf);
            for _ in encoded.as_bytes() {
                orig_start.push(byte_idx);
                orig_end.push(ch_end);
            }
            lowered.push_str(encoded);
        }
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let mut search_from = 0;
        while let Some(pos) = lowered[search_from..].find(term.as_str()) {
            let match_start = search_from + pos;
            let match_end = match_start + term.len();
            if match_end <= orig_end.len() && match_start < match_end {
                let start_byte = orig_start[match_start];
                let end_byte = orig_end[match_end - 1];
                if start_byte < end_byte {
                    spans.push((start_byte, end_byte));
                }
            }
            search_from = match_end;
        }
    }
    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

#[derive(Clone, Copy)]
struct RectF {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

struct PixelCanvas<'a> {
    pixels: &'a mut [u8],
    width: usize,
    height: usize,
}

struct HighlightStyle {
    body_font: HFONT,
    bold_font: HFONT,
    fg: [u8; 3],
    hl_brush: HBRUSH,
    hl_fg: [u8; 3],
    dpi: u32,
}

/// Signed distance from point `(px, py)` to a rounded rectangle.
fn sdf_rounded_rect(px: f32, py: f32, rect: RectF, radius: f32) -> f32 {
    let cx = (rect.left + rect.right) * 0.5;
    let cy = (rect.top + rect.bottom) * 0.5;
    let hx = ((rect.right - rect.left) * 0.5).max(0.0);
    let hy = ((rect.bottom - rect.top) * 0.5).max(0.0);
    let r = radius.min(hx).min(hy).max(0.0);
    let dx = (px - cx).abs() - (hx - r);
    let dy = (py - cy).abs() - (hy - r);
    let outside = dx.max(0.0).hypot(dy.max(0.0));
    let inside = dx.max(dy).min(0.0);
    outside + inside - r
}

fn paint_aa_rounded_rect(canvas: &mut PixelCanvas<'_>, rect: RectF, radius: f32, fill: [u8; 3]) {
    let x0 = (rect.left.floor() as isize - 1).clamp(0, canvas.width as isize) as usize;
    let x1 = (rect.right.ceil() as isize + 1).clamp(0, canvas.width as isize) as usize;
    let y0 = (rect.top.floor() as isize - 1).clamp(0, canvas.height as isize) as usize;
    let y1 = (rect.bottom.ceil() as isize + 1).clamp(0, canvas.height as isize) as usize;
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let dist = sdf_rounded_rect(px, py, rect, radius);
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let idx = (y * canvas.width + x) * 4;
            if cov >= 1.0 {
                canvas.pixels[idx] = fill[2];
                canvas.pixels[idx + 1] = fill[1];
                canvas.pixels[idx + 2] = fill[0];
                canvas.pixels[idx + 3] = 255;
            } else {
                let inv = 1.0 - cov;
                canvas.pixels[idx] =
                    (canvas.pixels[idx] as f32 * inv + fill[2] as f32 * cov).round() as u8;
                canvas.pixels[idx + 1] =
                    (canvas.pixels[idx + 1] as f32 * inv + fill[1] as f32 * cov).round() as u8;
                canvas.pixels[idx + 2] =
                    (canvas.pixels[idx + 2] as f32 * inv + fill[0] as f32 * cov).round() as u8;
                canvas.pixels[idx + 3] = 255;
            }
        }
    }
}

fn draw_highlighted_line(
    dc: Gdi::HDC,
    text: &str,
    spans: &[(usize, usize)],
    rect: RECT,
    style: &HighlightStyle,
) {
    if spans.is_empty() {
        let mut w = wide(text);
        w.pop();
        let mut r = rect;
        unsafe {
            Gdi::SelectObject(dc, HGDIOBJ(style.body_font.0));
            Gdi::SetTextColor(dc, colorref(style.fg));
            Gdi::DrawTextW(
                dc,
                &mut w,
                &mut r,
                Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_END_ELLIPSIS | Gdi::DT_NOPREFIX,
            );
        }
        return;
    }

    let mut segments: Vec<(&str, bool)> = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor = 0;
    for &(start, end) in spans {
        if start > cursor {
            segments.push((&text[cursor..start], false));
        }
        segments.push((&text[start..end], true));
        cursor = end;
    }
    if cursor < text.len() {
        segments.push((&text[cursor..], false));
    }

    let mut x = rect.left;
    let max_x = rect.right;
    let pad_hl = layout::scale(2, style.dpi).max(1);
    let hl_r = layout::scale(4, style.dpi).max(2);
    let hl_brush = style.hl_brush;
    let null_pen = unsafe { Gdi::GetStockObject(Gdi::NULL_PEN) };

    for (seg, matched) in segments {
        if x >= max_x {
            break;
        }
        let mut w = wide(seg);
        w.pop();
        if w.is_empty() {
            continue;
        }
        let font = if matched {
            style.bold_font
        } else {
            style.body_font
        };
        unsafe { Gdi::SelectObject(dc, HGDIOBJ(font.0)) };
        let mut size = windows::Win32::Foundation::SIZE::default();
        let _ = unsafe { Gdi::GetTextExtentPoint32W(dc, &w, &mut size) };
        let remaining = max_x - x;
        let seg_w = size.cx;
        let draw_w = seg_w.min(remaining);
        if matched && draw_w > 0 {
            let pill_left = (x - pad_hl).max(rect.left);
            let pill_right = (x + draw_w + pad_hl).min(max_x);
            let pill_top = rect.top + layout::scale(1, style.dpi);
            let pill_bottom = (rect.bottom - layout::scale(1, style.dpi)).max(pill_top + 4);
            unsafe {
                let old_pen = Gdi::SelectObject(dc, null_pen);
                let old_brush = Gdi::SelectObject(dc, HGDIOBJ(hl_brush.0));
                let _ =
                    Gdi::RoundRect(dc, pill_left, pill_top, pill_right, pill_bottom, hl_r, hl_r);
                Gdi::SelectObject(dc, old_brush);
                Gdi::SelectObject(dc, old_pen);
            }
        }
        let mut seg_rect = RECT {
            left: x,
            top: rect.top,
            right: (x + seg_w).min(max_x),
            bottom: rect.bottom,
        };
        let flags = if seg_w > remaining {
            Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_END_ELLIPSIS | Gdi::DT_NOPREFIX
        } else {
            Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_NOPREFIX
        };
        unsafe {
            Gdi::SetTextColor(dc, colorref(if matched { style.hl_fg } else { style.fg }));
            Gdi::DrawTextW(dc, &mut w, &mut seg_rect, flags);
        }
        x += seg_w;
    }
}

fn draw_list_item(draw: &DRAWITEMSTRUCT, state: &PanelState) {
    if draw.itemID == u32::MAX {
        return;
    }
    let item_idx = draw.itemID as usize;
    let hc = state.high_contrast;
    let selected = (draw.itemState.0 & ODS_SELECTED.0) != 0;
    let hovered = !selected && state.hover_index == Some(item_idx);
    let rect = draw.rcItem;
    let dc = draw.hDC;
    let dpi = state.dpi;

    let entry_and_terms = state.session.as_ref().and_then(|s| {
        s.results
            .get(item_idx)
            .map(|e| (e, s.query_terms.as_slice()))
    });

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
            Gdi::SetTextColor(dc, COLORREF(fg));
        }
        if let Some((entry, _)) = entry_and_terms {
            let pad_x = layout::scale(10, dpi);
            let top_pad = layout::scale(5, dpi);
            let line1_h = layout::scale(20, dpi);
            let mut r1 = RECT {
                left: rect.left + pad_x,
                top: rect.top + top_pad,
                right: rect.right - pad_x,
                bottom: (rect.top + top_pad + line1_h).min(rect.bottom),
            };
            let mut r2 = RECT {
                left: rect.left + pad_x,
                top: r1.bottom,
                right: rect.right - pad_x,
                bottom: (rect.bottom - layout::scale(4, dpi)).max(r1.bottom),
            };
            let primary = primary_row_text(entry);
            let meta = format_row_meta(entry);
            let mut w1 = wide(&primary);
            w1.pop();
            let mut w2 = wide(&meta);
            w2.pop();
            let old_font = state
                .fonts
                .as_ref()
                .map(|f| unsafe { Gdi::SelectObject(dc, HGDIOBJ(f.body.0)) });
            unsafe {
                Gdi::DrawTextW(
                    dc,
                    &mut w1,
                    &mut r1,
                    Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_END_ELLIPSIS | Gdi::DT_NOPREFIX,
                );
                if let Some(fonts) = &state.fonts {
                    Gdi::SelectObject(dc, HGDIOBJ(fonts.meta.0));
                }
                if !w2.is_empty() {
                    Gdi::DrawTextW(
                        dc,
                        &mut w2,
                        &mut r2,
                        Gdi::DT_SINGLELINE
                            | Gdi::DT_VCENTER
                            | Gdi::DT_END_ELLIPSIS
                            | Gdi::DT_NOPREFIX,
                    );
                }
                if let Some(old) = old_font {
                    Gdi::SelectObject(dc, old);
                }
            }
        }
        return;
    }

    let w = (rect.right - rect.left).max(0);
    let h = (rect.bottom - rect.top).max(0);
    if w == 0 || h == 0 {
        return;
    }
    let mut cached = state.row_dib.borrow_mut();
    let need_alloc = cached
        .as_ref()
        .is_none_or(|d| d.width != w || d.height != h);
    if need_alloc {
        *cached = RowDib::acquire(dc, w, h);
    }
    let Some(row_dib) = cached.as_ref() else {
        return;
    };
    let mem_dc = row_dib.mem_dc;
    let buf_w = w as usize;
    let buf_h = h as usize;
    let pixels =
        unsafe { std::slice::from_raw_parts_mut(row_dib.bits.cast::<u8>(), buf_w * buf_h * 4) };
    let list_bg = state.theme.list_bg;
    for px in pixels.chunks_exact_mut(4) {
        px[0] = list_bg[2];
        px[1] = list_bg[1];
        px[2] = list_bg[0];
        px[3] = 255;
    }

    let pad_x = layout::scale(4, dpi) as f32;
    let pad_y = layout::scale(2, dpi) as f32;
    let pill = RectF {
        left: pad_x,
        top: pad_y,
        right: (w as f32 - pad_x).max(pad_x),
        bottom: (h as f32 - pad_y).max(pad_y),
    };
    let radius = layout::scale(10, dpi) as f32;
    let mut canvas = PixelCanvas {
        pixels,
        width: buf_w,
        height: buf_h,
    };

    if selected {
        paint_aa_rounded_rect(&mut canvas, pill, radius, state.theme.selection_bg);
        if state.theme.selection_bg != state.theme.accent {
            let bar_w = layout::scale(3, dpi).max(2) as f32;
            let bar_x = pill.left + layout::scale(6, dpi) as f32;
            let bar_pad = layout::scale(9, dpi) as f32;
            let bar = RectF {
                left: bar_x,
                top: pill.top + bar_pad,
                right: bar_x + bar_w,
                bottom: (pill.bottom - bar_pad).max(pill.top + bar_pad + 4.0),
            };
            paint_aa_rounded_rect(&mut canvas, bar, bar_w * 0.5, state.theme.accent);
        }
    } else if hovered {
        let hover_bg = blend_rgb(
            state.theme.list_bg,
            state.theme.text,
            if state.theme.dark_mode { 0.11 } else { 0.065 },
        );
        paint_aa_rounded_rect(&mut canvas, pill, radius, hover_bg);
    }

    if let Some((entry, terms)) = entry_and_terms
        && let Some(fonts) = &state.fonts
    {
        let text_left = pill.left as i32 + layout::scale(if selected { 15 } else { 11 }, dpi);
        let text_right = (pill.right as i32 - layout::scale(10, dpi)).max(text_left);
        let line1_top = pill.top as i32 + layout::scale(5, dpi);
        let line1_h = layout::scale(20, dpi);
        let line1_rect = RECT {
            left: text_left,
            top: line1_top,
            right: text_right,
            bottom: (line1_top + line1_h).min(pill.bottom as i32),
        };
        let line2_rect = RECT {
            left: text_left,
            top: line1_rect.bottom + layout::scale(1, dpi),
            right: text_right,
            bottom: (pill.bottom as i32 - layout::scale(4, dpi)).max(line1_rect.bottom),
        };

        let primary = primary_row_text(entry);
        let meta = format_row_meta(entry);
        let spans = find_match_spans(&primary, terms);
        let fg = if selected {
            state.theme.selection_text
        } else {
            state.theme.text
        };
        let (hl_brush, hl_fg) = if selected {
            (state.brushes.hl_selected, state.theme.selection_text)
        } else {
            (state.brushes.accent, state.theme.on_accent)
        };
        let meta_fg = if selected {
            blend_rgb(state.theme.selection_text, state.theme.selection_bg, 0.30)
        } else {
            state.theme.text_muted
        };
        let hl_style = HighlightStyle {
            body_font: fonts.body,
            bold_font: fonts.body_bold,
            fg,
            hl_brush,
            hl_fg,
            dpi,
        };

        unsafe {
            Gdi::SetBkMode(mem_dc, Gdi::TRANSPARENT);
            let old_font = Gdi::SelectObject(mem_dc, HGDIOBJ(fonts.body.0));
            draw_highlighted_line(mem_dc, &primary, &spans, line1_rect, &hl_style);
            if !meta.is_empty() {
                Gdi::SelectObject(mem_dc, HGDIOBJ(fonts.meta.0));
                Gdi::SetTextColor(mem_dc, colorref(meta_fg));
                let mut w_meta = wide(&meta);
                w_meta.pop();
                let mut r2 = line2_rect;
                Gdi::DrawTextW(
                    mem_dc,
                    &mut w_meta,
                    &mut r2,
                    Gdi::DT_SINGLELINE | Gdi::DT_VCENTER | Gdi::DT_END_ELLIPSIS | Gdi::DT_NOPREFIX,
                );
            }
            Gdi::SelectObject(mem_dc, old_font);
        }
    }

    unsafe {
        let _ = Gdi::BitBlt(
            dc,
            rect.left,
            rect.top,
            w,
            h,
            Some(mem_dc),
            0,
            0,
            Gdi::SRCCOPY,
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
    body_bold: HFONT,
    meta: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Self {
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
        Self {
            dpi,
            heading: create(16, 600),
            body: create(14, 400),
            body_bold: create(14, 600),
            meta: create(12, 400),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            let _ = Gdi::DeleteObject(HGDIOBJ(self.heading.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.body.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.body_bold.0));
            let _ = Gdi::DeleteObject(HGDIOBJ(self.meta.0));
        }
    }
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
        unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, hotkey.modifiers, hotkey.key) }.map_err(
            |err| format!("Could not register the global hotkey. Choose another chord ({err})"),
        )?;
        Ok(Self(hwnd))
    }
}

impl Drop for RegisteredHotkey {
    fn drop(&mut self) {
        let _ = unsafe { UnregisterHotKey(Some(self.0), HOTKEY_ID) };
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
    use crate::recall_store::Status;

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
    fn row_formatting_collapses_newlines_and_omits_dangling_separator() {
        let no_peer = Memory::new(
            "",
            "Notes",
            "editor.exe",
            Status::Memory,
            "第一行\r\n  第二行\t内容",
        );
        assert_eq!(primary_row_text(&no_peer), "第一行 第二行 内容");
        assert_eq!(format_row_meta(&no_peer), "Notes");

        let with_peer = Memory::new("张三", "微信", "Weixin.exe", Status::Memory, "周四灰度发布");
        assert_eq!(format_row_meta(&with_peer), "张三 · 微信");

        let app_fallback = Memory::new("", "", "Weixin.exe", Status::Open, "正文");
        assert_eq!(format_row_meta(&app_fallback), "Weixin.exe · OPEN");
    }

    #[test]
    fn match_spans_highlight_bilingual_and_overlapping_terms_safely() {
        let terms = query_highlight_terms("peer:张三 灰度 release");
        assert_eq!(terms, ["灰度", "release"]);
        let text = "安排灰度发布 Release 清单";
        let spans = find_match_spans(text, &terms);
        let slices: Vec<&str> = spans.into_iter().map(|(s, e)| &text[s..e]).collect();
        assert_eq!(slices, ["灰度", "Release"]);
    }

    #[test]
    fn fade_curve_starts_low_and_finishes_opaque_at_120ms() {
        let (a0, done0) = fade_alpha(0.0);
        let (amid, done_mid) = fade_alpha(60.0);
        let (aend, done_end) = fade_alpha(120.0);
        assert_eq!(a0, FADE_START_ALPHA);
        assert!(!done0);
        assert!(amid > 200 && !done_mid);
        assert_eq!(aend, 255);
        assert!(done_end);
    }

    #[test]
    fn hosted_hud_reloads_on_hotkey_and_wakes_immediately_on_stop() {
        use std::sync::mpsc;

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
            let wake = HudWakeHandle::new();
            let worker_wake = wake.clone();
            let worker = thread::spawn(move || {
                let calls = Arc::new(AtomicU32::new(0));
                let count = calls.clone();
                let on_hotkey = worker_wake.clone();
                let theme_calls = Arc::new(AtomicU32::new(0));
                let theme_count = theme_calls.clone();
                let host = HudHost {
                    wake: worker_wake,
                    search: Arc::new(move |_| {
                        count.fetch_add(1, Ordering::Relaxed);
                        Vec::new()
                    }),
                    is_locked: Arc::new(|| false),
                    on_clear_cache: None,
                    theme: Arc::new(move || {
                        if theme_count.fetch_add(1, Ordering::Relaxed) == 0 {
                            ready.send(unsafe { GetCurrentThreadId() }).unwrap();
                        } else {
                            on_hotkey.request_stop();
                        }
                        HudTheme::default()
                    }),
                    on_open_console: None,
                };
                let result = run_daemon_with_host("Alt+Ctrl+Shift+F23", host)
                    .map_err(|error| error.to_string());
                finished
                    .send((result, theme_calls.load(Ordering::Relaxed)))
                    .unwrap();
            });
            let thread_id = started.recv_timeout(timeout).unwrap();
            if refresh {
                let start = Instant::now();
                while !post_hotkey(thread_id) && start.elapsed() < timeout {
                    thread::sleep(Duration::from_millis(10));
                }
            } else {
                // Wait briefly until HWND is attached, then wake immediately via PostMessageW.
                let start = Instant::now();
                while wake.hwnd.load(Ordering::Acquire) == 0 && start.elapsed() < timeout {
                    thread::sleep(Duration::from_millis(5));
                }
                wake.request_stop();
            }
            let result = done.recv_timeout(timeout);
            wake.request_stop();
            let (result, theme_loads) = result.expect("hosted HUD did not stop");
            worker.join().unwrap();
            result.unwrap();
            assert_eq!(theme_loads, if refresh { 2 } else { 1 });
        }
    }

    #[test]
    fn lock_change_clears_cache_without_stopping_hotkey_loop() {
        use std::sync::mpsc;

        let timeout = Duration::from_secs(5);
        let (cleared_tx, cleared_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let wake = HudWakeHandle::new();
        let worker_wake = wake.clone();
        let locked = Arc::new(AtomicBool::new(false));
        let worker_locked = Arc::clone(&locked);
        let worker = thread::spawn(move || {
            let host = HudHost {
                wake: worker_wake,
                search: Arc::new(|_| Vec::new()),
                is_locked: Arc::new(move || worker_locked.load(Ordering::Acquire)),
                on_clear_cache: Some(Arc::new(move || {
                    let _ = cleared_tx.send(());
                })),
                theme: Arc::new(HudTheme::default),
                on_open_console: None,
            };
            let result =
                run_daemon_with_host("Alt+Ctrl+Shift+F22", host).map_err(|error| error.to_string());
            let _ = finished_tx.send(result);
        });

        let start = Instant::now();
        while wake.hwnd.load(Ordering::Acquire) == 0 && start.elapsed() < timeout {
            thread::sleep(Duration::from_millis(5));
        }
        locked.store(true, Ordering::Release);
        wake.notify_lock_changed();
        cleared_rx
            .recv_timeout(timeout)
            .expect("lock change did not clear cache");
        // The hotkey loop must remain alive after privacy lock engages.
        assert!(finished_rx.try_recv().is_err());

        wake.request_stop();
        let result = finished_rx
            .recv_timeout(timeout)
            .expect("HUD did not stop after request_stop");
        worker.join().unwrap();
        result.unwrap();
    }
}
