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
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    platform::{
        run_return::EventLoopExtRunReturn,
        windows::{WindowBuilderExtWindows, WindowExtWindows},
    },
    window::WindowBuilder,
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FreeLibrary,
            GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM,
        },
        System::{
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
            Threading::CreateMutexW,
        },
        UI::{
            Shell::{
                DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW,
                ShellExecuteW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, s, w},
};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

use crate::{
    app_icon::IconPalette,
    daemon::ConsoleStop,
    gui_server::GuiServer,
    theme::ThemeVisualSnapshot,
};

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
            if let Ok(hwnd) = unsafe {
                FindWindowW(&HSTRING::from(&class), w!("Typeriary · 本地记忆控制台"))
            } {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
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
    Exit,
    ThemeChanged(ThemeVisualSnapshot),
}

fn colorref_rgb(rgb: [u8; 3]) -> u32 {
    u32::from(rgb[0]) | (u32::from(rgb[1]) << 8) | (u32::from(rgb[2]) << 16)
}

fn apply_window_theme(hwnd: HWND, visual: &ThemeVisualSnapshot) {
    unsafe {
        let Ok(dwm) = LoadLibraryExW(w!("dwmapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return;
        };
        if let Some(proc) = GetProcAddress(dwm, s!("DwmSetWindowAttribute")) {
            type SetAttribute = unsafe extern "system" fn(HWND, u32, *const u32, u32) -> i32;
            let set: SetAttribute = std::mem::transmute(proc);
            const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
            const DWMWA_BORDER_COLOR: u32 = 34;
            const DWMWA_CAPTION_COLOR: u32 = 35;
            let dark = u32::from(visual.dark_mode);
            let border = colorref_rgb(visual.dwm_border);
            let caption = colorref_rgb(visual.dwm_caption);
            let _ = set(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark,
                size_of::<u32>() as u32,
            );
            let _ = set(hwnd, DWMWA_BORDER_COLOR, &border, size_of::<u32>() as u32);
            let _ = set(hwnd, DWMWA_CAPTION_COLOR, &caption, size_of::<u32>() as u32);
        }
        let _ = FreeLibrary(dwm);
    }
}

fn native_window(data_dir: &Path, url: &str, class: &str, server: &GuiServer) -> Result<()> {
    let mut event_loop = EventLoopBuilder::<TrayAction>::with_user_event().build();
    let initial_visual = server.current_theme_visual();
    let window_icon = crate::app_icon::tao_icon_for(32, initial_visual.icon).ok();
    let taskbar_icon = crate::app_icon::tao_icon_for(64, initial_visual.icon).ok();
    let window = WindowBuilder::new()
        .with_window_icon(window_icon)
        .with_taskbar_icon(taskbar_icon)
        .with_window_classname(class)
        .with_title("Typeriary · 本地记忆控制台")
        .with_inner_size(LogicalSize::new(1180, 800))
        .with_min_inner_size(LogicalSize::new(900, 620))
        .with_visible(false)
        .build(&event_loop)
        .context("create desktop window")?;
    apply_window_theme(HWND(window.hwnd() as _), &initial_visual);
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
    let mut tray = Tray::install(event_loop.create_proxy(), initial_visual.icon)
        .context("create notification area icon")?;
    let theme_proxy = event_loop.create_proxy();
    server.set_theme_observer(Arc::new(move |snapshot| {
        let _ = theme_proxy.send_event(TrayAction::ThemeChanged(snapshot));
    }));
    window.set_visible(true);
    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == window.id() => {
                if server.minimize_to_tray() && tray.registered.get() {
                    server.lock_privacy();
                    let _ = view.evaluate_script(
                        "window.dispatchEvent(new Event('typeriary-tray-hidden'))",
                    );
                    window.set_visible(false);
                    // A second process can SW_RESTORE this HWND while tao still considers it hidden.
                    unsafe {
                        let _ = ShowWindow(HWND(window.hwnd() as _), SW_HIDE);
                    }
                } else {
                    *flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(TrayAction::Open) => {
                window.set_visible(true);
                window.set_minimized(false);
                unsafe {
                    let _ = SetForegroundWindow(HWND(window.hwnd() as _));
                }
            }
            Event::UserEvent(TrayAction::Exit) => *flow = ControlFlow::Exit,
            Event::UserEvent(TrayAction::ThemeChanged(visual)) => {
                window.set_window_icon(crate::app_icon::tao_icon_for(32, visual.icon).ok());
                window.set_taskbar_icon(crate::app_icon::tao_icon_for(64, visual.icon).ok());
                tray.set_icon(visual.icon);
                apply_window_theme(HWND(window.hwnd() as _), &visual);
            }
            _ => {}
        }
    });
    Ok(())
}

const TRAY_MESSAGE: u32 = WM_APP + 1;
const OPEN_PANEL: usize = 1;
const EXIT_APP: usize = 2;

struct Tray {
    icon: NOTIFYICONDATAW,
    registered: Cell<bool>,
    menu: HMENU,
    taskbar_created: u32,
    proxy: EventLoopProxy<TrayAction>,
    // Released after Tray::drop detaches the subclass and deletes the shell icon and window.
    _owned_icon: Option<crate::app_icon::OwnedIcon>,
}

impl Tray {
    fn install(proxy: EventLoopProxy<TrayAction>, palette: IconPalette) -> Result<Box<Self>> {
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
            let mut tray = Box::new(Self {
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
                menu: HMENU::default(),
                registered: Cell::new(false),
                taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
                proxy,
                _owned_icon: owned_icon,
            });
            tray.menu = CreatePopupMenu()?;
            AppendMenuW(tray.menu, MF_STRING, OPEN_PANEL, w!("打开控制面板"))?;
            AppendMenuW(tray.menu, MF_STRING, EXIT_APP, w!("退出 Typeriary"))?;
            // The boxed state remains at this address until Drop detaches the callback.
            SetWindowSubclass(hwnd, Some(tray_proc), 1, (&*tray as *const Tray) as usize).ok()?;
            Shell_NotifyIconW(NIM_ADD, &tray.icon).ok()?;
            tray.registered.set(true);
            Ok(tray)
        }
    }

    fn set_icon(&mut self, palette: IconPalette) {
        let Ok(next_owned) = crate::app_icon::create_tray_icon_for(palette) else {
            return;
        };
        self.icon.hIcon = next_owned.raw();
        let updated = if self.registered.get() {
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.icon) }.as_bool()
        } else {
            false
        };
        if updated {
            self._owned_icon = Some(next_owned);
        } else if let Some(prev) = &self._owned_icon {
            self.icon.hIcon = prev.raw();
        }
    }

    fn popup(&self, hwnd: HWND) {
        unsafe {
            let mut point = POINT::default();
            if GetCursorPos(&mut point).is_err() {
                return;
            }
            let _ = SetForegroundWindow(hwnd);
            let command = TrackPopupMenu(
                self.menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                hwnd,
                None,
            )
            .0 as usize;
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            match command {
                OPEN_PANEL => {
                    let _ = self.proxy.send_event(TrayAction::Open);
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
        match lp.0 as u32 {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                let _ = tray.proxy.send_event(TrayAction::Open);
            }
            WM_RBUTTONUP => tray.popup(hwnd),
            _ => {}
        }
        return LRESULT(0);
    }
    if msg != 0 && msg == tray.taskbar_created {
        // If Explorer cannot restore the icon, keep the panel accessible.
        tray.registered
            .set(unsafe { Shell_NotifyIconW(NIM_ADD, &tray.icon) }.as_bool());
        if !tray.registered.get() {
            let _ = tray.proxy.send_event(TrayAction::Open);
        }
        return LRESULT(0);
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveWindowSubclass(self.icon.hWnd, Some(tray_proc), 1);
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.icon);
            if !self.menu.is_invalid() {
                let _ = DestroyMenu(self.menu);
            }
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
