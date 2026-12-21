use std::{
    cell::Cell,
    ffi::{OsStr, OsString},
    fs,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    platform::{
        run_return::EventLoopExtRunReturn,
        windows::{WindowBuilderExtWindows, WindowExtWindows},
    },
    window::{Window, WindowBuilder},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FreeLibrary,
            GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
        },
        Graphics::{
            Dwm::{
                DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
                DwmSetWindowAttribute,
            },
            Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO},
        },
        System::{
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
            Threading::CreateMutexW,
        },
        UI::{
            Shell::{
                DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIN_SELECT, NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass,
                Shell_NotifyIconW, ShellExecuteW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, HSTRING, PCSTR, PCWSTR, w},
};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

use crate::{
    app_icon::IconPalette,
    config::WindowBounds,
    daemon::ConsoleStop,
    gui_server::{GuiServer, TrayMenuState},
    theme::ThemeVisualSnapshot,
};

const WINDOW_TITLE: &str = "Typeriary · 本地记忆控制台";
const DEFAULT_WINDOW_WIDTH: f64 = 1180.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 800.0;
const MIN_WINDOW_WIDTH: f64 = 460.0;
const MIN_WINDOW_HEIGHT: f64 = 500.0;
const TRAY_MESSAGE: u32 = WM_APP + 1;
const WAKEUP_MESSAGE: u32 = WM_APP + 2;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const MAIN_WAKEUP_SUBCLASS_ID: usize = 2;

const OPEN_PANEL: usize = 1;
const LOCK_PRIVACY: usize = 2;
const TOGGLE_TRANSLATE: usize = 3;
const EXIT_APP: usize = 4;

type MenuStateProvider = Arc<dyn Fn() -> TrayMenuState + Send + Sync>;

struct GuiInstance {
    _mutex: OwnedHandle,
    class: String,
}

impl GuiInstance {
    fn acquire(data_dir: &Path) -> Result<Option<Self>> {
        fs::create_dir_all(data_dir).context("create GUI data directory")?;
        let canonical = fs::canonicalize(data_dir).context("resolve GUI data directory")?;
        // FNV-1a over the normalized Windows path gives both processes the same window class.
        let hash = canonical
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
        let class = format!("TyperiaryGuiSingleInstance-{hash:016x}");
        let name = HSTRING::from(format!(r"Local\{class}"));
        let handle =
            unsafe { CreateMutexW(None, false, &name) }.context("create GUI instance mutex")?;
        let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let mutex = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        if already_running {
            if let Ok(hwnd) =
                unsafe { FindWindowW(&HSTRING::from(&class), &HSTRING::from(WINDOW_TITLE)) }
            {
                unsafe {
                    let mut pid = 0u32;
                    let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid != 0 {
                        let _ = AllowSetForegroundWindow(pid);
                    }
                    let _ = PostMessageW(Some(hwnd), WAKEUP_MESSAGE, WPARAM(0), LPARAM(0));
                }
            }
            return Ok(None);
        }
        Ok(Some(Self {
            _mutex: mutex,
            class,
        }))
    }
}

pub fn run(data_dir: &Path, no_daemon: bool, browser: bool) -> Result<()> {
    let Some(instance) = GuiInstance::acquire(data_dir)? else {
        return Ok(());
    };
    let server = GuiServer::start(data_dir, !no_daemon)?;
    let url = server.url();
    if !browser {
        match native_window(data_dir, &url, &instance.class, &server) {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("typeriary: {error:#}. Opening the default browser."),
        }
    }
    browser_window(&url)
}

enum TrayAction {
    Open,
    Toggle,
    LockPrivacy,
    ToggleTranslatePause,
    TaskbarCreated,
    Exit,
    ThemeChanged(ThemeVisualSnapshot),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkArea {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl WorkArea {
    fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

fn active_monitor_work_areas() -> Vec<WorkArea> {
    unsafe extern "system" fn collect_monitor(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let areas = unsafe { &mut *(data.0 as *mut Vec<WorkArea>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            let rc = info.rcWork;
            if rc.right > rc.left && rc.bottom > rc.top {
                areas.push(WorkArea {
                    left: rc.left,
                    top: rc.top,
                    right: rc.right,
                    bottom: rc.bottom,
                });
            }
        }
        BOOL(1)
    }

    let mut areas = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM((&raw mut areas) as isize),
        );
    }
    areas
}

fn clamp_window_bounds(
    bounds: WindowBounds,
    work_areas: &[WorkArea],
    min_width: u32,
    min_height: u32,
) -> WindowBounds {
    let raw_w = bounds.width.max(min_width);
    let raw_h = bounds.height.max(min_height);
    if work_areas.is_empty() {
        return WindowBounds {
            width: raw_w,
            height: raw_h,
            ..bounds
        };
    }

    let left = i64::from(bounds.x);
    let top = i64::from(bounds.y);
    let right = left + i64::from(raw_w);
    let bottom = top + i64::from(raw_h);
    let cx = left + i64::from(raw_w) / 2;
    let cy = top + i64::from(raw_h) / 2;

    let best = work_areas
        .iter()
        .copied()
        .max_by(|a, b| {
            let overlap = |area: WorkArea| -> i64 {
                let ox = (right.min(i64::from(area.right)) - left.max(i64::from(area.left))).max(0);
                let oy = (bottom.min(i64::from(area.bottom)) - top.max(i64::from(area.top))).max(0);
                ox.saturating_mul(oy)
            };
            let dist_sq = |area: WorkArea| -> i128 {
                let ax = i128::from(area.left) + i128::from(area.width()) / 2;
                let ay = i128::from(area.top) + i128::from(area.height()) / 2;
                let dx = i128::from(cx) - ax;
                let dy = i128::from(cy) - ay;
                dx * dx + dy * dy
            };
            overlap(*a)
                .cmp(&overlap(*b))
                .then_with(|| dist_sq(*b).cmp(&dist_sq(*a)))
        })
        .unwrap_or(work_areas[0]);

    let work_w = best.width() as u32;
    let work_h = best.height() as u32;
    let width = raw_w.clamp(min_width.min(work_w), work_w);
    let height = raw_h.clamp(min_height.min(work_h), work_h);
    let max_x = best.right.saturating_sub(width as i32);
    let max_y = best.bottom.saturating_sub(height as i32);
    let x = bounds.x.clamp(best.left, max_x.max(best.left));
    let y = bounds.y.clamp(best.top, max_y.max(best.top));

    WindowBounds {
        x,
        y,
        width,
        height,
        maximized: bounds.maximized,
    }
}

fn colorref_rgb(rgb: [u8; 3]) -> u32 {
    u32::from(rgb[0]) | (u32::from(rgb[1]) << 8) | (u32::from(rgb[2]) << 16)
}

fn enable_dark_context_menus() {
    unsafe {
        let Ok(uxtheme) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        else {
            return;
        };
        // Ordinal 135: SetPreferredAppMode(AllowDark = 1)
        if let Some(proc) = GetProcAddress(uxtheme, PCSTR(135usize as *const u8)) {
            type SetPreferredAppMode = unsafe extern "system" fn(i32) -> i32;
            let set_mode: SetPreferredAppMode = std::mem::transmute(proc);
            let _ = set_mode(1);
        }
        // Ordinal 136: FlushMenuThemes()
        if let Some(proc) = GetProcAddress(uxtheme, PCSTR(136usize as *const u8)) {
            type FlushMenuThemes = unsafe extern "system" fn();
            let flush: FlushMenuThemes = std::mem::transmute(proc);
            flush();
        }
        let _ = FreeLibrary(uxtheme);
    }
}

fn apply_window_theme(hwnd: HWND, visual: &ThemeVisualSnapshot) {
    let dark = BOOL::from(visual.dark_mode);
    let border = colorref_rgb(visual.dwm_border);
    let caption = colorref_rgb(visual.dwm_caption);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const caption).cast(),
            size_of::<u32>() as u32,
        );
    }
}

fn is_taskbar_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if len == 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..len]);
    matches!(
        class.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

struct MainWindowHook {
    hwnd: HWND,
    _proxy: Box<EventLoopProxy<TrayAction>>,
}

impl MainWindowHook {
    fn install(hwnd: HWND, proxy: EventLoopProxy<TrayAction>) -> Option<Self> {
        let boxed = Box::new(proxy);
        let ptr = (&*boxed as *const EventLoopProxy<TrayAction>) as usize;
        let ok = unsafe {
            SetWindowSubclass(hwnd, Some(main_window_proc), MAIN_WAKEUP_SUBCLASS_ID, ptr)
        }
        .as_bool();
        if ok {
            Some(Self {
                hwnd,
                _proxy: boxed,
            })
        } else {
            None
        }
    }
}

impl Drop for MainWindowHook {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveWindowSubclass(
                self.hwnd,
                Some(main_window_proc),
                MAIN_WAKEUP_SUBCLASS_ID,
            );
        }
    }
}

unsafe extern "system" fn main_window_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    if msg == WAKEUP_MESSAGE {
        let proxy = unsafe { &*(data as *const EventLoopProxy<TrayAction>) };
        let _ = proxy.send_event(TrayAction::Open);
        return LRESULT(0);
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn capture_bounds(window: &Window, last_normal: &mut Option<WindowBounds>) -> Option<WindowBounds> {
    if window.is_minimized() {
        return *last_normal;
    }
    if window.is_maximized() {
        return last_normal.map(|mut b| {
            b.maximized = true;
            b
        });
    }
    let pos = window.outer_position().ok()?;
    let size = window.inner_size();
    if size.width == 0 || size.height == 0 {
        return *last_normal;
    }
    let bounds = WindowBounds {
        x: pos.x,
        y: pos.y,
        width: size.width,
        height: size.height,
        maximized: false,
    };
    *last_normal = Some(bounds);
    Some(bounds)
}

fn show_and_focus_window(window: &Window, view: &wry::WebView, main_hwnd: HWND) {
    let _ = view.set_visible(true);
    window.set_visible(true);
    window.set_minimized(false);
    unsafe {
        if IsIconic(main_hwnd).as_bool() {
            let _ = ShowWindow(main_hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(main_hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(main_hwnd);
    }
    let _ = view.evaluate_script("window.dispatchEvent(new Event('typeriary-tray-shown'))");
}

fn native_window(data_dir: &Path, url: &str, class: &str, server: &GuiServer) -> Result<()> {
    enable_dark_context_menus();
    let mut event_loop = EventLoopBuilder::<TrayAction>::with_user_event().build();
    let initial_visual = server.current_theme_visual();
    let window_icon = crate::app_icon::tao_icon_for(32, initial_visual.icon).ok();
    let taskbar_icon = crate::app_icon::tao_icon_for(64, initial_visual.icon).ok();
    let restored_bounds = server.window_bounds().map(|saved| {
        let areas = active_monitor_work_areas();
        clamp_window_bounds(
            saved,
            &areas,
            MIN_WINDOW_WIDTH as u32,
            MIN_WINDOW_HEIGHT as u32,
        )
    });
    let mut builder = WindowBuilder::new()
        .with_window_icon(window_icon)
        .with_taskbar_icon(taskbar_icon)
        .with_window_classname(class)
        .with_title(WINDOW_TITLE)
        .with_min_inner_size(LogicalSize::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT))
        .with_visible(false);
    builder = if let Some(bounds) = restored_bounds {
        builder
            .with_inner_size(PhysicalSize::new(bounds.width, bounds.height))
            .with_position(PhysicalPosition::new(bounds.x, bounds.y))
            .with_maximized(bounds.maximized)
    } else {
        builder.with_inner_size(LogicalSize::new(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT))
    };
    let window = builder.build(&event_loop).context("create desktop window")?;
    let main_hwnd = HWND(window.hwnd() as _);
    let _wakeup_hook = MainWindowHook::install(main_hwnd, event_loop.create_proxy());
    apply_window_theme(main_hwnd, &initial_visual);

    let mut context = WebContext::new(Some(std::path::absolute(data_dir)?.join("webview2")));
    let allowed = url.to_owned();
    let bg = initial_visual.bg_app;
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_url(url)
        .with_background_color((bg[0], bg[1], bg[2], 255))
        .with_devtools(false)
        .with_navigation_handler(move |target| target == allowed)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .build(&window)
        .context("create WebView2 control")?;

    let state_server = server.clone_menu_state_handle();
    let mut tray = Tray::install(event_loop.create_proxy(), initial_visual.icon, state_server)
        .context("create notification area icon")?;

    let open_proxy = event_loop.create_proxy();
    server.set_open_console_handler(Arc::new(move || {
        let _ = open_proxy.send_event(TrayAction::Open);
    }));
    let theme_proxy = event_loop.create_proxy();
    server.set_theme_observer(Arc::new(move |snapshot| {
        let _ = theme_proxy.send_event(TrayAction::ThemeChanged(snapshot));
    }));

    let mut last_normal_bounds = restored_bounds.map(|mut b| {
        b.maximized = false;
        b
    });
    if last_normal_bounds.is_none() {
        let _ = capture_bounds(&window, &mut last_normal_bounds);
    }
    let mut last_saved_bounds = restored_bounds;
    let mut focused_lost_to_tray_at: Option<Instant> = None;

    let persist_bounds = |bounds: Option<WindowBounds>, last_saved: &mut Option<WindowBounds>| {
        if let Some(bounds) = bounds
            && *last_saved != Some(bounds)
        {
            server.save_window_bounds(bounds);
            *last_saved = Some(bounds);
        }
    };

    window.set_visible(true);
    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Moved(_) | WindowEvent::Resized(_),
                ..
            } if window_id == window.id() => {
                let _ = capture_bounds(&window, &mut last_normal_bounds);
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Focused(focused),
                ..
            } if window_id == window.id() => {
                if focused {
                    focused_lost_to_tray_at = None;
                } else {
                    let fg = unsafe { GetForegroundWindow() };
                    focused_lost_to_tray_at = is_taskbar_window(fg).then(Instant::now);
                    let current = capture_bounds(&window, &mut last_normal_bounds);
                    persist_bounds(current, &mut last_saved_bounds);
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == window.id() => {
                let current = capture_bounds(&window, &mut last_normal_bounds);
                persist_bounds(current, &mut last_saved_bounds);
                if server.minimize_to_tray() && tray.registered.get() {
                    server.lock_privacy();
                    let _ = view.evaluate_script(
                        "window.dispatchEvent(new Event('typeriary-tray-hidden'))",
                    );
                    let _ = view.set_visible(false);
                    window.set_visible(false);
                    unsafe {
                        let _ = ShowWindow(main_hwnd, SW_HIDE);
                    }
                } else {
                    *flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(TrayAction::Open) => {
                show_and_focus_window(&window, &view, main_hwnd);
            }
            Event::UserEvent(TrayAction::Toggle) => {
                let foregrounded = unsafe { GetForegroundWindow() } == main_hwnd
                    || focused_lost_to_tray_at
                        .is_some_and(|at| at.elapsed() < Duration::from_millis(500));
                if tray.registered.get()
                    && window.is_visible()
                    && !window.is_minimized()
                    && foregrounded
                {
                    let current = capture_bounds(&window, &mut last_normal_bounds);
                    persist_bounds(current, &mut last_saved_bounds);
                    server.lock_privacy();
                    let _ = view.evaluate_script(
                        "window.dispatchEvent(new Event('typeriary-tray-hidden'))",
                    );
                    let _ = view.set_visible(false);
                    window.set_visible(false);
                    unsafe {
                        let _ = ShowWindow(main_hwnd, SW_HIDE);
                    }
                    focused_lost_to_tray_at = None;
                } else {
                    show_and_focus_window(&window, &view, main_hwnd);
                }
            }
            Event::UserEvent(TrayAction::LockPrivacy) => {
                server.lock_privacy();
                let _ = view.evaluate_script(
                    "window.dispatchEvent(new Event('typeriary-privacy-locked'))",
                );
            }
            Event::UserEvent(TrayAction::ToggleTranslatePause) => {
                server.toggle_translate_pause();
            }
            Event::UserEvent(TrayAction::TaskbarCreated) => {
                tray.reinstall();
                if !tray.registered.get() {
                    show_and_focus_window(&window, &view, main_hwnd);
                }
            }
            Event::UserEvent(TrayAction::Exit) => {
                let current = capture_bounds(&window, &mut last_normal_bounds);
                persist_bounds(current, &mut last_saved_bounds);
                *flow = ControlFlow::Exit;
            }
            Event::UserEvent(TrayAction::ThemeChanged(visual)) => {
                window.set_window_icon(crate::app_icon::tao_icon_for(32, visual.icon).ok());
                window.set_taskbar_icon(crate::app_icon::tao_icon_for(64, visual.icon).ok());
                let bg = visual.bg_app;
                let _ = view.set_background_color((bg[0], bg[1], bg[2], 255));
                tray.set_icon(visual.icon);
                apply_window_theme(main_hwnd, &visual);
            }
            _ => {}
        }
    });
    let final_bounds = capture_bounds(&window, &mut last_normal_bounds);
    persist_bounds(final_bounds, &mut last_saved_bounds);
    Ok(())
}

struct Tray {
    icon: NOTIFYICONDATAW,
    registered: Cell<bool>,
    palette: IconPalette,
    taskbar_created: u32,
    proxy: EventLoopProxy<TrayAction>,
    menu_state: MenuStateProvider,
    // Released after Tray::drop detaches the subclass and deletes the shell icon and window.
    _owned_icon: Option<crate::app_icon::OwnedIcon>,
}

impl Tray {
    fn install(
        proxy: EventLoopProxy<TrayAction>,
        palette: IconPalette,
        menu_state: MenuStateProvider,
    ) -> Result<Box<Self>> {
        unsafe {
            let owned_icon = crate::app_icon::create_tray_icon_for(palette).ok();
            let icon = match &owned_icon {
                Some(icon) => icon.raw(),
                None => LoadIconW(None, IDI_APPLICATION)?,
            };
            // A hidden top-level window also receives Explorer's TaskbarCreated broadcast.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )?;
            let mut tip = [0u16; 128];
            for (slot, ch) in tip
                .iter_mut()
                .zip("Typeriary · 本地工作记忆".encode_utf16())
            {
                *slot = ch;
            }
            let tray = Box::new(Self {
                icon: NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                    uCallbackMessage: TRAY_MESSAGE,
                    hIcon: icon,
                    szTip: tip,
                    ..Default::default()
                },
                registered: Cell::new(false),
                palette,
                taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
                proxy,
                menu_state,
                _owned_icon: owned_icon,
            });
            // The boxed state remains at this address until Drop detaches the callback.
            SetWindowSubclass(hwnd, Some(tray_proc), 1, (&*tray as *const Tray) as usize).ok()?;
            // Do not fail window creation if Explorer's taskbar is still starting up;
            // TaskbarCreated will register the icon once Explorer is ready.
            tray.registered
                .set(Shell_NotifyIconW(NIM_ADD, &tray.icon).as_bool());
            Ok(tray)
        }
    }

    fn set_icon(&mut self, palette: IconPalette) {
        self.palette = palette;
        let Ok(next_owned) = crate::app_icon::create_tray_icon_for(palette) else {
            return;
        };
        self.icon.hIcon = next_owned.raw();
        if self.registered.get() {
            let updated = unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.icon) }.as_bool();
            if updated {
                self._owned_icon = Some(next_owned);
            } else if let Some(prev) = &self._owned_icon {
                self.icon.hIcon = prev.raw();
            }
        } else {
            self._owned_icon = Some(next_owned);
        }
    }

    fn reinstall(&mut self) {
        if let Ok(next_owned) = crate::app_icon::create_tray_icon_for(self.palette) {
            self.icon.hIcon = next_owned.raw();
            self._owned_icon = Some(next_owned);
        }
        self.registered
            .set(unsafe { Shell_NotifyIconW(NIM_ADD, &self.icon) }.as_bool());
    }

    fn popup(&self, hwnd: HWND) {
        let state = (self.menu_state)();
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let _ = AppendMenuW(menu, MF_STRING, OPEN_PANEL, w!("打开控制面板"));
            let _ = SetMenuDefaultItem(menu, OPEN_PANEL as u32, 0);
            if state.privacy_lock_enabled {
                let flags = if state.privacy_locked {
                    MF_STRING | MF_GRAYED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, LOCK_PRIVACY, w!("立即锁定记忆库"));
            }
            if state.translate_enabled && !state.translate_paused {
                let _ = AppendMenuW(menu, MF_STRING, TOGGLE_TRANSLATE, w!("暂停实时翻译"));
            } else {
                let flags = if !state.translate_enabled && state.privacy_locked {
                    MF_STRING | MF_GRAYED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, TOGGLE_TRANSLATE, w!("恢复实时翻译"));
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, EXIT_APP, w!("退出 Typeriary"));

            let mut point = POINT::default();
            if GetCursorPos(&mut point).is_err() {
                let _ = DestroyMenu(menu);
                return;
            }
            let _ = SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                hwnd,
                None,
            )
            .0 as usize;
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            match command {
                OPEN_PANEL => {
                    let _ = self.proxy.send_event(TrayAction::Open);
                }
                LOCK_PRIVACY => {
                    let _ = self.proxy.send_event(TrayAction::LockPrivacy);
                }
                TOGGLE_TRANSLATE => {
                    let _ = self.proxy.send_event(TrayAction::ToggleTranslatePause);
                }
                EXIT_APP => {
                    let _ = self.proxy.send_event(TrayAction::Exit);
                }
                _ => {}
            }
        }
    }
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let tray = unsafe { &*(data as *const Tray) };
    if msg == TRAY_MESSAGE {
        match (lp.0 & 0xffff) as u32 {
            WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT => {
                let _ = tray.proxy.send_event(TrayAction::Toggle);
            }
            WM_LBUTTONDBLCLK => {
                let _ = tray.proxy.send_event(TrayAction::Open);
            }
            WM_RBUTTONUP | WM_CONTEXTMENU => tray.popup(hwnd),
            _ => {}
        }
        return LRESULT(0);
    }
    if msg != 0 && msg == tray.taskbar_created {
        let _ = tray.proxy.send_event(TrayAction::TaskbarCreated);
        return LRESULT(0);
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveWindowSubclass(self.icon.hWnd, Some(tray_proc), 1);
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.icon);
            let _ = DestroyWindow(self.icon.hWnd);
        }
    }
}

fn format_autostart_command(exe: &Path, data_dir: Option<&Path>) -> OsString {
    let mut command = OsString::from("\"");
    command.push(exe);
    command.push("\"");
    if exe
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("typeriary.exe"))
    {
        command.push(" gui");
    }
    if let Some(dir) = data_dir {
        command.push(" --data-dir \"");
        command.push(dir);
        // In a quoted Windows argument trailing backslashes must be doubled.
        for _ in dir
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .rev()
            .take_while(|&&c| c == b'\\')
        {
            command.push("\\");
        }
        command.push("\"");
    }
    command
}

pub fn sync_autostart(enabled: bool) -> Result<()> {
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name = w!("Typeriary");
    let status = if enabled {
        let exe = std::env::current_exe()?;
        let mut args = std::env::args_os().skip(1);
        let data_dir = args
            .find(|arg| arg == OsStr::new("--data-dir"))
            .and_then(|_| args.next())
            .map(std::path::absolute)
            .transpose()?;
        let command = format_autostart_command(&exe, data_dir.as_deref());
        let wide: Vec<_> = command.encode_wide().chain([0]).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                u32::try_from(size_of_val(wide.as_slice()))?,
            )
        }
    } else {
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, name) };
        if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(());
        }
        status
    };
    status
        .ok()
        .context("update Typeriary in the current user's Run key")
}

fn browser_window(url: &str) -> Result<()> {
    let console = ConsoleStop::install()?;
    let target: Vec<_> = url.encode_utf16().chain([0]).collect();
    // Launch the registered HTTP handler without interpreting the URL as shell code.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        bail!(
            "could not open the default browser (Windows error {})",
            result.0 as isize
        );
    }
    eprintln!("Typeriary is open in the default browser. Press Ctrl+C to stop.");
    while !console.requested() {
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_is_scoped_to_the_canonical_directory_and_released_on_drop() -> Result<()> {
        let dir = crate::test_support::ScratchDir::new()?;
        let first = GuiInstance::acquire(dir.path())?.unwrap();
        assert!(GuiInstance::acquire(&dir.path().join("."))?.is_none());
        let other = GuiInstance::acquire(&dir.path().join("other"))?.unwrap();
        assert_ne!(first.class, other.class);
        drop(first);
        assert!(GuiInstance::acquire(dir.path())?.is_some());
        Ok(())
    }

    #[test]
    fn autostart_quotes_paths_and_reopens_the_gui() {
        assert_eq!(
            format_autostart_command(Path::new(r"C:\我的 工具\typeriary-gui.exe"), None),
            OsStr::new(r#""C:\我的 工具\typeriary-gui.exe""#)
        );
        assert_eq!(
            format_autostart_command(
                Path::new(r"C:\Tools\TYPERIARY.EXE"),
                Some(Path::new(r"D:\"))
            ),
            OsStr::new(r#""C:\Tools\TYPERIARY.EXE" gui --data-dir "D:\\""#)
        );
    }

    #[test]
    fn clamps_window_bounds_across_connected_and_disconnected_monitors() {
        let primary = WorkArea {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let secondary = WorkArea {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };

        // Preserves valid bounds on secondary monitor.
        let on_second = WindowBounds {
            x: 2100,
            y: 120,
            width: 1100,
            height: 760,
            maximized: false,
        };
        assert_eq!(
            clamp_window_bounds(on_second, &[primary, secondary], 460, 500),
            on_second
        );

        // Pulls bounds back onto primary monitor if secondary was unplugged.
        let unplugged = clamp_window_bounds(on_second, &[primary], 460, 500);
        assert_eq!(unplugged.x, 1920 - 1100);
        assert_eq!(unplugged.y, 120);
        assert_eq!(unplugged.width, 1100);
        assert_eq!(unplugged.height, 760);

        // Enforces minimum and maximum dimensions while preserving maximized flag.
        let tiny = WindowBounds {
            x: -500,
            y: -200,
            width: 200,
            height: 200,
            maximized: true,
        };
        assert_eq!(
            clamp_window_bounds(tiny, &[primary], 460, 500),
            WindowBounds {
                x: 0,
                y: 0,
                width: 460,
                height: 500,
                maximized: true,
            }
        );

        let huge = WindowBounds {
            x: 100,
            y: 100,
            width: 4000,
            height: 2500,
            maximized: false,
        };
        assert_eq!(
            clamp_window_bounds(huge, &[primary], 460, 500),
            WindowBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1040,
                maximized: false,
            }
        );
    }
}
