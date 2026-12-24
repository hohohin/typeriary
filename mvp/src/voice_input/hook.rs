use std::{
    cell::RefCell,
    sync::{Arc, atomic::Ordering, mpsc::SyncSender},
    time::Instant,
};

use anyhow::Result;
use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_LMENU, VK_LWIN, VK_MBUTTON,
            VK_RBUTTON, VK_RMENU, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetMessageW, GetWindowThreadProcessId, HHOOK,
            KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, PeekMessageW, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
            WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

use super::{
    AltHoldMachine, HoldAction, KeyDisposition, VK_RMENU_CODE,
    worker::{
        Shared, VOICE_INJECT_TAG, WM_VOICE_ARM_HOLD, WM_VOICE_CANCEL_HOLD, WM_VOICE_HOLD_FIRED,
        WM_VOICE_PRECHECK_RESULT, WM_VOICE_SESSION_ENDED, WM_VOICE_SYNC_HOOK, WorkerMsg,
    },
};
use crate::rime_pipe::foreground_window;
use windows::Win32::Foundation::HWND;

struct HookContext {
    shared: Arc<Shared>,
    machine: AltHoldMachine,
    pending_seq: u64,
    hook: Option<HHOOK>,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<*mut HookContext>> = const { RefCell::new(None) };
}

struct ClearHookTls;
impl Drop for ClearHookTls {
    fn drop(&mut self) {
        HOOK_CTX.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

fn sync_hook_install(ctx: &mut HookContext) {
    let should_install =
        ctx.shared.enabled.load(Ordering::Acquire) && !ctx.shared.stopped.load(Ordering::Acquire);
    if should_install && ctx.hook.is_none() {
        if let Ok(hook) =
            unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0) }
        {
            ctx.hook = Some(hook);
        }
    } else if !should_install
        && !ctx.machine.is_active()
        && let Some(hook) = ctx.hook.take()
    {
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
}

pub(super) fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 }
}

fn other_modifiers_down() -> bool {
    key_down(VK_CONTROL)
        || key_down(VK_SHIFT)
        || key_down(VK_LWIN)
        || key_down(VK_RWIN)
        || key_down(VK_LMENU)
}

fn any_mouse_button_down() -> bool {
    key_down(VK_LBUTTON) || key_down(VK_RBUTTON) || key_down(VK_MBUTTON)
}

fn dispatch_hold_action(ctx: &mut HookContext, action: HoldAction) {
    ctx.shared
        .hook_active
        .store(ctx.machine.is_active(), Ordering::Release);
    match action {
        HoldAction::None => {}
        HoldAction::Precheck {
            seq,
            vk: _,
            fg_hwnd,
        } => {
            let mut pid = 0u32;
            if fg_hwnd != 0 {
                unsafe {
                    GetWindowThreadProcessId(HWND(fg_hwnd as usize as _), Some(&mut pid));
                }
            }
            ctx.shared.send_worker(WorkerMsg::Precheck {
                seq,
                fg_window: (fg_hwnd, pid),
            });
        }
        HoldAction::ArmTimer { seq, delay_ms } => {
            ctx.pending_seq = seq;
            ctx.shared
                .post_hud(WM_VOICE_ARM_HOLD, seq as usize, delay_ms.max(1) as isize);
        }
        HoldAction::CancelTimer => {
            ctx.shared.post_hud(WM_VOICE_CANCEL_HOLD, 0, 0);
        }
        HoldAction::ActivateVoice { seq, vk, fg_hwnd } => {
            ctx.shared.post_hud(WM_VOICE_CANCEL_HOLD, 0, 0);
            let mut pid = 0u32;
            if fg_hwnd != 0 {
                unsafe {
                    GetWindowThreadProcessId(HWND(fg_hwnd as usize as _), Some(&mut pid));
                }
            }
            ctx.shared.send_worker(WorkerMsg::Activate {
                seq,
                vk,
                fg_window: (fg_hwnd, pid),
            });
        }
        HoldAction::StopVoice { seq, cancel } => {
            ctx.shared.post_hud(WM_VOICE_CANCEL_HOLD, 0, 0);
            ctx.shared.stop_requested_seq.store(seq, Ordering::Release);
            ctx.shared.send_worker(WorkerMsg::Stop { seq, cancel });
            sync_hook_install(ctx);
        }
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let kbd = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if (kbd.flags.0 & LLKHF_INJECTED.0) == 0 && kbd.dwExtraInfo != VOICE_INJECT_TAG {
            let vk = kbd.vkCode as u16;
            let msg = wparam.0 as u32;
            let is_down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let is_up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
            let is_alt = vk == VK_RMENU_CODE;
            let swallow = HOOK_CTX.with(|slot| {
                let Some(ptr) = *slot.borrow() else {
                    return false;
                };
                let ctx = unsafe { &mut *ptr };
                if !is_alt && !ctx.shared.hook_active.load(Ordering::Relaxed) {
                    // Fast path: skip all state work on normal typing keys when idle.
                    if is_down {
                        let (_, action) = ctx.machine.on_other_key_down(vk);
                        dispatch_hold_action(ctx, action);
                    }
                    return false;
                }
                if !ctx.shared.enabled.load(Ordering::Acquire) {
                    if ctx.machine.is_active() && is_alt && is_up {
                        let (disp, action) = ctx.machine.on_alt_up(vk);
                        dispatch_hold_action(ctx, action);
                        return disp == KeyDisposition::Swallow;
                    }
                    return false;
                }
                let (disp, action) = if is_alt {
                    if is_down {
                        let fg = foreground_window().0;
                        ctx.machine.on_alt_down(
                            vk,
                            fg,
                            other_modifiers_down(),
                            any_mouse_button_down(),
                            Instant::now(),
                        )
                    } else if is_up {
                        ctx.machine.on_alt_up(vk)
                    } else {
                        (KeyDisposition::PassThrough, HoldAction::None)
                    }
                } else if is_down {
                    ctx.machine.on_other_key_down(vk)
                } else {
                    (KeyDisposition::PassThrough, HoldAction::None)
                };
                dispatch_hold_action(ctx, action);
                disp == KeyDisposition::Swallow
            });
            if swallow {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub(super) fn key_hook_loop(shared: Arc<Shared>, ready: SyncSender<Result<u32>>) {
    // Force creation of the thread message queue before reporting readiness.
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let tid = unsafe { GetCurrentThreadId() };
    let mut ctx = Box::new(HookContext {
        shared: Arc::clone(&shared),
        machine: AltHoldMachine::new(),
        pending_seq: 0,
        hook: None,
    });
    HOOK_CTX.with(|slot| {
        *slot.borrow_mut() = Some(&mut *ctx as *mut HookContext);
    });
    let _clear_tls = ClearHookTls;
    sync_hook_install(&mut ctx);

    if ready.send(Ok(tid)).is_ok() {
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                match msg.message {
                    WM_VOICE_SYNC_HOOK => {
                        sync_hook_install(&mut ctx);
                    }
                    WM_VOICE_PRECHECK_RESULT => {
                        let seq = msg.wParam.0 as u64;
                        let allowed = msg.lParam.0 != 0;
                        let hold_ms = ctx.shared.hold_ms();
                        let action = ctx.machine.on_precheck_result(
                            seq,
                            allowed,
                            hold_ms,
                            Instant::now(),
                        );
                        dispatch_hold_action(&mut ctx, action);
                    }
                    WM_VOICE_HOLD_FIRED => {
                        let seq = msg.wParam.0 as u64;
                        if seq == ctx.pending_seq {
                            let cur_fg = foreground_window().0;
                            let alt_down = key_down(VK_RMENU);
                            let action = ctx.machine.on_hold_timer(
                                seq,
                                cur_fg,
                                alt_down,
                                any_mouse_button_down() || other_modifiers_down(),
                                Instant::now(),
                            );
                            dispatch_hold_action(&mut ctx, action);
                        }
                    }
                    WM_VOICE_SESSION_ENDED => {
                        let seq = msg.wParam.0 as u64;
                        let action = ctx.machine.on_session_ended(seq);
                        dispatch_hold_action(&mut ctx, action);
                        sync_hook_install(&mut ctx);
                    }
                    _ => {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
    }
    if let Some(hook) = ctx.hook.take() {
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
    ctx.shared.hook_active.store(false, Ordering::Release);
}
