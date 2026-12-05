use std::{path::Path, thread, time::Duration};

use anyhow::{Context, Result, bail};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    platform::run_return::EventLoopExtRunReturn,
    window::WindowBuilder,
};
use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{PCWSTR, w},
};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

use crate::{daemon::ConsoleStop, gui_server::GuiServer};

pub fn run(data_dir: &Path, no_daemon: bool, browser: bool) -> Result<()> {
    let server = GuiServer::start(data_dir, !no_daemon)?;
    let url = server.url();
    if !browser {
        match native_window(data_dir, &url) {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("typeriary: {error:#}. Opening the default browser."),
        }
    }
    browser_window(&url)
}

fn native_window(data_dir: &Path, url: &str) -> Result<()> {
    let mut event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Typeriary · 本地记忆控制台")
        .with_inner_size(LogicalSize::new(1180, 800))
        .with_min_inner_size(LogicalSize::new(900, 620))
        .with_visible(false)
        .build(&event_loop)
        .context("create desktop window")?;
    let mut context = WebContext::new(Some(std::path::absolute(data_dir)?.join("webview2")));
    let allowed = url.to_owned();
    let _view = WebViewBuilder::new_with_web_context(&mut context)
        .with_url(url)
        .with_background_color((17, 18, 20, 255))
        .with_devtools(false)
        .with_navigation_handler(move |target| target == allowed)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .build(&window)
        .context("create WebView2 control")?;
    window.set_visible(true);
    event_loop.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            window_id,
            event: WindowEvent::CloseRequested,
            ..
        } = event
            && window_id == window.id()
        {
            *flow = ControlFlow::Exit;
        }
    });
    Ok(())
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
