use std::{
    error::Error as StdError,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            COLORREF, CloseHandle, E_FAIL, ERROR_ACCESS_DENIED, HINSTANCE, HWND, LPARAM, LRESULT,
            WPARAM,
        },
        Graphics::Gdi::{self, HFONT, HGDIOBJ},
        System::{
            Console::*,
            LibraryLoader::GetModuleHandleW,
            SystemServices::{SS_LEFT, SS_LEFTNOWORDWRAP, SS_NOPREFIX},
            Threading::*,
        },
        UI::{
            Accessibility::*,
            Controls::EM_SETLIMITTEXT,
            HiDpi::*,
            Input::{Ime::*, KeyboardAndMouse::*},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, Error, PCWSTR, PWSTR, w},
};

use crate::{
    inject::{
        ClipboardInjector, TextInjector,
        win::{Clipboard, PasteTarget},
    },
    layout::{self, Rect},
    recall_store::{ALICE, Memory, RecallStore},
    whisper::{Card, Whisper},
    win_anchor::{AnchorProbe, FocusTarget, mouse_position, window_rect, work_area},
};

type RunResult<T = ()> = Result<T, Box<dyn StdError>>;

const HOTKEY_ID: i32 = 1;
const EDIT_ID: u16 = 100;
const LIST_ID: u16 = 101;
const FOREGROUND_EVENT: u32 = WM_APP + 1;
const FILTER_EVENT: u32 = WM_APP + 2;
const ACCEPT_EVENT: u32 = WM_APP + 3;
const CANCEL_EVENT: u32 = WM_APP + 4;
const RELAYOUT_EVENT: u32 = WM_APP + 5;
const TOAST_DURATION: Duration = Duration::from_secs(4);
const TOAST_FADE: Duration = Duration::from_millis(300);
const TICK_MS: u32 = 40;
const TOAST_CLASS: PCWSTR = w!("TyperiaryWhisperToast");
const PANEL_CLASS: PCWSTR = w!("TyperiaryRecallPanel");

pub fn run(args: impl Iterator<Item = String>) -> RunResult {
    let Some((mode, hotkey)) = parse_args(args)? else {
        return Ok(());
    };
    set_process_dpi_awareness()?;
    match mode {
        Mode::CheckCaret => self_check_caret(),
        Mode::DemoWhisper => demo_whisper(),
        Mode::Daemon => daemon(hotkey, RecallStore::default(), None),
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Daemon,
    DemoWhisper,
    CheckCaret,
}

#[derive(Debug, Clone, Copy)]
struct Hotkey {
    modifiers: HOT_KEY_MODIFIERS,
    key: u32,
}

const DEFAULT_HOTKEY: &str = "Alt+Shift+Space";

fn parse_args(mut args: impl Iterator<Item = String>) -> RunResult<Option<(Mode, Hotkey)>> {
    let mut mode = Mode::Daemon;
    let mut hotkey = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "Typeriary Windows HUD\n\n  --demo-whisper     Show a toast and verify foreground/control focus\n  --self-check-caret Print the caret, fallbacks and popup layout\n  --hotkey CHORD     Run the daemon with a custom hotkey (default {DEFAULT_HOTKEY})\n\nUse Alt/Ctrl/Shift/Win and Space, A–Z, 0–9, or F1–F24. The daemon exits with Ctrl+C."
                );
                return Ok(None);
            }
            "--demo-whisper" | "--self-check-caret" if mode == Mode::Daemon => {
                mode = if arg == "--demo-whisper" {
                    Mode::DemoWhisper
                } else {
                    Mode::CheckCaret
                };
            }
            "--hotkey" if hotkey.is_none() => {
                hotkey = Some(parse_hotkey(
                    &args.next().ok_or("--hotkey requires a chord")?,
                )?);
            }
            _ => return Err(format!("Unexpected argument {arg:?}. Use --help for usage.").into()),
        }
    }
    if hotkey.is_some() && mode != Mode::Daemon {
        return Err("--hotkey applies to daemon mode".into());
    }
    Ok(Some((
        mode,
        hotkey.unwrap_or(parse_hotkey(DEFAULT_HOTKEY)?),
    )))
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

fn self_check_caret() -> RunResult {
    let target = FocusTarget::capture().ok_or("No foreground window on this desktop")?;
    let anchors = AnchorProbe::new()?.read(target);
    if !target.has_focus() {
        return Err("Foreground focus changed during the caret check".into());
    }
    let (source, anchor) = anchors
        .preferred()
        .ok_or("No usable caret, focus rectangle or pointer")?;
    let work = work_area(anchor)?;
    let placement = layout::place_recall(anchor, work).ok_or("Monitor work area is empty")?;
    let rect = placement.rect;
    println!(
        "Foreground HWND={:?}  focused HWND={:?}",
        target.window.0,
        target.control.map(|window| window.0)
    );
    println!(
        "Caret={:?}\nFocused control={:?}\nMouse={:?}",
        anchors.caret, anchors.focused_control, anchors.mouse
    );
    println!(
        "Anchor={source:?} {anchor:?}\nMonitor work area={:?}  dpi={}",
        work.rect, work.dpi
    );
    println!(
        "Recall layout (x, y, width, height)=({}, {}, {}, {})  above={}",
        rect.left,
        rect.top,
        rect.width(),
        rect.height(),
        placement.above
    );
    Ok(())
}

fn demo_whisper() -> RunResult {
    let target = FocusTarget::capture().ok_or("No foreground window on this desktop")?;
    let instance = instance()?;
    register_class(instance, TOAST_CLASS, toast_proc, false)?;
    let mut toast = Toast::new(instance)?;
    let _hook = ForegroundHook::new()?;
    let _timer = Timer::new(toast.window.0)?;
    let card = Card::for_peer(&RecallStore::default(), ALICE).ok_or("Demo card is missing")?;
    println!(
        "Before toast: foreground HWND={:?}  focused HWND={:?}",
        target.window.0,
        target.control.map(|window| window.0)
    );
    toast.show(target.window, card, Instant::now())?;
    let mut msg = MSG::default();
    while toast.deadline.is_some() {
        if !next_message(&mut msg)? {
            return Err("Message loop exited before focus verification finished".into());
        }
        if !target.has_focus()
            || (msg.message == FOREGROUND_EVENT && msg.lParam.0 != target.window.0 as isize)
        {
            return Err(
                "Foreground window or focused control changed while the toast was visible".into(),
            );
        }
        if msg.message == WM_TIMER {
            toast.tick(Instant::now());
        }
        dispatch(&msg);
    }
    println!(
        "After toast: foreground HWND={:?}  focused HWND={:?}",
        target.window.0,
        target.control.map(|window| window.0)
    );
    println!("PASS: Whisper closed on schedule and foreground/control focus was retained.");
    Ok(())
}

fn daemon(hotkey: Hotkey, store: RecallStore, provider: Option<Provider<'_>>) -> RunResult {
    let instance = instance()?;
    register_class(instance, TOAST_CLASS, toast_proc, provider.is_some())?;
    register_class(instance, PANEL_CLASS, panel_proc, provider.is_some())?;
    let mut toast = Toast::new(instance)?;
    let mut panel = Panel::new(instance, store)?;
    let _hotkey = RegisteredHotkey::new(panel.window.0, hotkey)?;
    let _hook = ForegroundHook::new()?;
    let _timer = Timer::new(panel.window.0)?;
    let _console = provider.is_none().then(ConsoleExit::new).transpose()?;
    let probe = AnchorProbe::new()?;
    let mut whisper = Whisper::default();
    let mut foreground = Foreground::default();
    let mut injector = ClipboardInjector::new(Clipboard::new(panel.window.0));
    let start = Instant::now();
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
                    if let Some(provider) = &provider {
                        panel.store = (provider.load)();
                        if provider.stop.load(Ordering::Relaxed) {
                            break Ok(());
                        }
                    }
                    if let Err(err) = panel.show(&probe) {
                        eprintln!("/recall: {err}");
                    }
                    if panel.session.is_some() {
                        toast.hide();
                    }
                }
            }
            FOREGROUND_EVENT | WM_TIMER => {
                let now = Instant::now();
                toast.tick(now);
                let reported_switch =
                    msg.message == FOREGROUND_EVENT && msg.lParam.0 != foreground.window.0 as isize;
                if panel.session.is_some() && unsafe { GetForegroundWindow() } != panel.window.0 {
                    panel.hide();
                }
                if msg.message == WM_TIMER {
                    let _ = injector.recover();
                }
                let in_panel = panel.session.is_some();
                let (window, process, title, changed_window) = foreground.read(in_panel);
                if changed_window || reported_switch {
                    whisper.observe(start.elapsed(), "", "");
                    toast.hide();
                }
                if whisper.observe(start.elapsed(), process, &title) {
                    toast.hide();
                }
                if let Some(card) = whisper.tick(start.elapsed(), &panel.store)
                    && let Err(err) = toast.show(window, card, now)
                {
                    eprintln!("Whisper: {err}");
                }
            }
            FILTER_EVENT if msg.hwnd == panel.window.0 => panel.refresh(),
            ACCEPT_EVENT | CANCEL_EVENT if msg.hwnd == panel.window.0 => {
                finish_panel(&mut panel, &mut injector, msg.message == ACCEPT_EVENT);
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
    while let Err(error) = injector.recover() {
        eprintln!("Clipboard recovery: {error}");
        thread::sleep(Duration::from_millis(250));
    }
    message_loop_result.map_err(Into::into)
}

fn finish_panel(panel: &mut Panel, injector: &mut ClipboardInjector<Clipboard>, accept: bool) {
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
        }
    }
    if !original.restore_from(panel.window.0) && unsafe { GetForegroundWindow() } == panel.window.0
    {
        eprintln!("/recall: could not return focus to the original window");
    }
    panel.hide();
}

#[derive(Default)]
struct Foreground {
    window: HWND,
    pid: u32,
    process: String,
}

impl Foreground {
    fn read(&mut self, in_panel: bool) -> (HWND, &str, String, bool) {
        let mut pid = 0;
        let window = if in_panel {
            HWND::default()
        } else {
            unsafe { GetForegroundWindow() }
        };
        if !window.is_invalid() {
            unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        }
        let changed_window = self.window != window;
        if changed_window || self.pid != pid {
            self.window = window;
            self.pid = pid;
            self.process = process_name(pid).unwrap_or_default();
        }
        let title = if self.process.is_empty() {
            String::new()
        } else {
            get_text(window, 1024)
        };
        (window, &self.process, title, changed_window)
    }
}

fn process_name(pid: u32) -> Option<String> {
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut name = [0u16; 1024];
    let mut len = name.len() as u32;
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(name.as_mut_ptr()),
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(process) };
    result.ok()?;
    let image = String::from_utf16_lossy(&name[..len as usize]);
    image.rsplit(['\\', '/']).next().map(str::to_owned)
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

    fn show(&mut self, probe: &AnchorProbe) -> RunResult {
        let target = FocusTarget::capture().ok_or("No active window to return to")?;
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

struct Toast {
    window: Window,
    heading: HWND,
    body: HWND,
    commitment: HWND,
    fonts: Option<Fonts>,
    deadline: Option<Instant>,
    animate: bool,
}

impl Toast {
    fn new(instance: HINSTANCE) -> RunResult<Self> {
        let window = Window::new(
            instance,
            TOAST_CLASS,
            w!("Typeriary Whisper"),
            WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            WS_POPUP | WS_BORDER | WS_CLIPCHILDREN,
        )?;
        let heading = child(
            &window,
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(SS_LEFTNOWORDWRAP.0),
            0,
        )?;
        let body = child(
            &window,
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(SS_LEFT.0 | SS_NOPREFIX.0),
            0,
        )?;
        let commitment = child(
            &window,
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(SS_LEFTNOWORDWRAP.0),
            0,
        )?;
        let mut animation = BOOL(0);
        let _ = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut animation as *mut BOOL).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        Ok(Self {
            window,
            heading,
            body,
            commitment,
            fonts: None,
            deadline: None,
            animate: animation.as_bool(),
        })
    }

    fn show(&mut self, target: HWND, card: Card, now: Instant) -> RunResult {
        let anchor = window_rect(target)
            .or_else(mouse_position)
            .ok_or("No monitor for Whisper")?;
        let work = work_area(anchor)?;
        position(
            self.window.0,
            layout::place_whisper(work).ok_or("Monitor work area is empty")?,
        )?;
        if unsafe { GetForegroundWindow() } != target {
            return Err("Foreground changed before Whisper opened".into());
        }
        let dpi = work.dpi;
        apply_fonts(
            &mut self.fonts,
            dpi,
            self.heading,
            &[self.body, self.commitment],
        );
        let (width, height) = client_size(self.window.0)?;
        let pad = layout::scale(14, dpi);
        let content = (width - 2 * pad).max(0);
        let body_y = pad + layout::scale(29, dpi);
        let commitment_y = height - pad - layout::scale(20, dpi);
        child_pos(
            self.heading,
            width,
            height,
            pad,
            pad,
            content,
            layout::scale(25, dpi),
        )?;
        child_pos(
            self.body,
            width,
            height,
            pad,
            body_y,
            content,
            (commitment_y - body_y).max(0),
        )?;
        child_pos(
            self.commitment,
            width,
            height,
            pad,
            commitment_y.max(body_y),
            content,
            layout::scale(20, dpi),
        )?;
        set_text(self.heading, &card.heading)?;
        set_text(self.body, &card.last_discussion)?;
        let commitment = card
            .commitment
            .map(|(status, title)| format!("{status}  ·  {title}"))
            .unwrap_or_default();
        set_text(self.commitment, &commitment)?;
        unsafe { SetLayeredWindowAttributes(self.window.0, COLORREF(0), 255, LWA_ALPHA) }?;
        let _ = unsafe { ShowWindow(self.window.0, SW_SHOWNOACTIVATE) };
        if !unsafe { IsWindowVisible(self.window.0) }.as_bool() {
            // STARTUPINFO may override a process's first ShowWindow command.
            show_without_activation(self.window.0)?;
        }
        self.deadline = Some(now + TOAST_DURATION);
        Ok(())
    }

    fn tick(&mut self, now: Instant) {
        let Some(deadline) = self.deadline else {
            return;
        };
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            self.hide();
        } else if self.animate && remaining < TOAST_FADE {
            let alpha = (255 * remaining.as_millis() / TOAST_FADE.as_millis()) as u8;
            let _ =
                unsafe { SetLayeredWindowAttributes(self.window.0, COLORREF(0), alpha, LWA_ALPHA) };
        }
    }

    fn hide(&mut self) {
        if self.deadline.take().is_some() {
            let _ = unsafe { ShowWindow(self.window.0, SW_HIDE) };
        }
    }
}

unsafe extern "system" fn toast_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATEANDEAT as isize),
        WM_POINTERACTIVATE => LRESULT(PA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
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
    String::from_utf16_lossy(&buffer[..len as usize])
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
            .map_err(|err| format!("Could not register the global hotkey. Choose another chord with --hotkey ({err})"))?;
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
    fn new(hwnd: HWND) -> windows::core::Result<Self> {
        let id = unsafe { SetTimer(Some(hwnd), 1, TICK_MS, None) };
        if id == 0 {
            Err(Error::from_thread())
        } else {
            Ok(Self(hwnd, id))
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let _ = unsafe { KillTimer(Some(self.0), self.1) };
    }
}

struct ForegroundHook(HWINEVENTHOOK);

impl ForegroundHook {
    fn new() -> windows::core::Result<Self> {
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.0.is_null() {
            Err(Error::from_hresult(E_FAIL))
        } else {
            Ok(Self(hook))
        }
    }
}

impl Drop for ForegroundHook {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

unsafe extern "system" fn foreground_event(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    // An out-of-context WinEvent hook runs on its registering thread.
    let _ = unsafe {
        PostThreadMessageW(
            GetCurrentThreadId(),
            FOREGROUND_EVENT,
            WPARAM(0),
            LPARAM(window.0 as isize),
        )
    };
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
