use std::env;
use std::io::{self, Read};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use typeriary_poc_wechat_ocr::Result;
use typeriary_poc_wechat_ocr::window::{Window, eligible, find_window, window_pid};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, SetLastError, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};
use windows::Win32::System::Variant::{VARIANT, VT_DISPATCH, VariantClear};
use windows::Win32::UI::Accessibility::{
    AccessibleChildren, AccessibleObjectFromWindow, CUIAutomation8, IAccessible, IUIAutomation,
    IUIAutomation2, IUIAutomationElement, IUIAutomationTreeWalker, ObjectFromLresult,
    UIA_DocumentControlTypeId as UIA_DOCUMENT, UIA_EditControlTypeId as UIA_EDIT,
    UIA_TextControlTypeId as UIA_TEXT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, OBJID_CLIENT, SMTO_ABORTIFHUNG, SMTO_ERRORONEXIT, SendMessageTimeoutW,
    WM_GETOBJECT,
};
use windows::core::{BSTR, Error, Interface};

use crate::write_json_line;

pub const WORKER_FLAG: &str = "--internal-probe-worker";
const MSAA_TIMEOUT_MS: u32 = 2_000;
const UIA_TIMEOUT_MS: u32 = 3_000;
const REQUEST_TIMEOUT_MS: u32 = 500;
const NODE_LIMIT: usize = 50;
const MAX_REPLY_BYTES: usize = 128 * 1024;

#[derive(Serialize)]
struct ProbeReport {
    process_name: String,
    window: Option<ProbeWindow>,
}

#[derive(Serialize)]
struct ProbeWindow {
    window_id: usize,
    pid: u32,
    class_name: String,
    msaa: Stage<MsaaReport>,
    uia: Stage<UiaReport>,
}

#[derive(Serialize)]
struct Stage<T> {
    timeout_ms: u32,
    elapsed_ms: u128,
    #[serde(flatten)]
    result: StageResult<T>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum StageResult<T> {
    Ok { report: T },
    TimedOut,
    Error { error: String },
}

#[derive(Default, Deserialize, Serialize)]
struct MsaaReport {
    wm_getobject: MessageResult,
    wm_getobject_error: Option<u32>,
    accessible_object: bool,
    accessible_object_hresult: Option<i32>,
    root_name: Option<String>,
    child_count: Option<i32>,
    children_sampled: Option<usize>,
    child_objects_sampled: Option<usize>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MessageResult {
    #[default]
    Failed,
    Zero,
    Nonzero,
}

#[derive(Deserialize, Serialize)]
struct UiaReport {
    node_count: usize,
    node_limit_reached: bool,
    edit_nodes: usize,
    document_nodes: usize,
    text_nodes: usize,
    walk_error_hresult: Option<i32>,
    nodes: Vec<Node>,
}

#[derive(Deserialize, Serialize)]
struct Node {
    control_type: Option<i32>,
    class_name: Option<String>,
    automation_id: Option<String>,
}

pub fn run(process: &str) -> Result<()> {
    let window = find_window(process, false)?;
    let process_name = window
        .as_ref()
        .map_or_else(|| process.to_owned(), |window| window.process_name.clone());
    let window = window.map(|window| ProbeWindow {
        window_id: window.hwnd.0 as usize,
        pid: window.pid,
        class_name: window.class_name.clone(),
        msaa: run_stage("msaa", &window, MSAA_TIMEOUT_MS),
        uia: run_stage("uia", &window, UIA_TIMEOUT_MS),
    });
    write_json_line(
        &mut io::stdout().lock(),
        &ProbeReport {
            process_name,
            window,
        },
    )
}

fn run_stage<T: DeserializeOwned>(kind: &str, window: &Window, timeout_ms: u32) -> Stage<T> {
    let started = Instant::now();
    let result = (|| -> Result<StageResult<T>> {
        let mut command = Command::new(env::current_exe()?);
        command
            .arg(WORKER_FLAG)
            .arg(kind)
            .arg((window.hwnd.0 as usize).to_string())
            .arg(window.pid.to_string())
            .creation_flags(CREATE_NO_WINDOW.0);
        let Some(reply) = worker_reply(command, started, timeout_ms)? else {
            return Ok(StageResult::TimedOut);
        };
        match serde_json::from_slice::<std::result::Result<T, String>>(&reply)? {
            Ok(report) => Ok(StageResult::Ok { report }),
            Err(error) => Ok(StageResult::Error { error }),
        }
    })();
    Stage {
        timeout_ms,
        elapsed_ms: started.elapsed().as_millis(),
        result: result.unwrap_or_else(|error| StageResult::Error {
            error: error.to_string(),
        }),
    }
}

fn worker_reply(
    mut command: Command,
    started: Instant,
    timeout_ms: u32,
) -> Result<Option<Vec<u8>>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("worker stdout is piped");
    let (sender, receiver) = mpsc::sync_channel(1);
    // Drain the pipe while the worker runs so a full pipe cannot block completion.
    if let Err(error) = thread::Builder::new().spawn(move || {
        let mut reply = Vec::new();
        let result = stdout
            .take(MAX_REPLY_BYTES as u64 + 1)
            .read_to_end(&mut reply)
            .map(|_| reply);
        let _ = sender.send(result);
    }) {
        let _ = child.kill();
        return Err(error.into());
    }
    let budget = Duration::from_millis(u64::from(timeout_ms));
    let remaining_ms = budget.saturating_sub(started.elapsed()).as_millis() as u32;
    let handle = HANDLE(child.as_raw_handle());
    match unsafe { WaitForSingleObject(handle, remaining_ms) } {
        WAIT_OBJECT_0 => {
            let status = child.wait()?;
            if !status.success() {
                return Err(format!("Probe worker exited with {status}").into());
            }
            match receiver.recv_timeout(budget.saturating_sub(started.elapsed())) {
                Ok(reply) => {
                    let reply = reply?;
                    if reply.len() > MAX_REPLY_BYTES {
                        return Err("Probe worker exceeded its report size limit".into());
                    }
                    Ok(Some(reply))
                }
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
        WAIT_TIMEOUT => {
            // Terminate just our client. A blocked provider call cannot hold the reporting process.
            child.kill()?;
            Ok(None)
        }
        _ => {
            let error = Error::from_win32();
            let _ = child.kill();
            Err(error.into())
        }
    }
}

struct Mta;

impl Drop for Mta {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub fn worker(kind: &str, window_id: usize, pid: u32) -> Result<()> {
    let out = &mut io::stdout().lock();
    let hwnd = HWND(window_id as *mut _);
    if pid == 0 || window_pid(hwnd) != pid || !eligible(hwnd) {
        return write_json_line(
            out,
            &Err::<(), _>("Target window changed before the probe started"),
        );
    }
    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() } {
        return write_json_line(
            out,
            &Err::<(), _>(format!("CoInitializeEx failed with {error}")),
        );
    }
    let _mta = Mta;
    match kind {
        "msaa" => write_json_line(out, &Ok::<_, String>(probe_msaa(hwnd))),
        "uia" => write_json_line(
            out,
            &probe_uia(hwnd)
                .map_err(|error| format!("UI Automation HRESULT {:#010x}", error.code().0 as u32)),
        ),
        _ => Err("Unknown probe worker type".into()),
    }
}

fn limited_string(value: BSTR) -> String {
    String::from_utf16_lossy(&value[..value.len().min(128)])
}

fn probe_msaa(hwnd: HWND) -> MsaaReport {
    let mut report = MsaaReport::default();
    let mut response = 0usize;
    unsafe {
        // The direct message is measured separately from the Oleacc proxy lookup below.
        SetLastError(ERROR_SUCCESS);
        let sent = SendMessageTimeoutW(
            hwnd,
            WM_GETOBJECT,
            WPARAM(0),
            LPARAM(OBJID_CLIENT.0 as isize),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            REQUEST_TIMEOUT_MS,
            Some(&mut response),
        );
        if sent.0 == 0 {
            report.wm_getobject_error = Some(GetLastError().0);
        } else if response == 0 {
            report.wm_getobject = MessageResult::Zero;
        } else {
            report.wm_getobject = MessageResult::Nonzero;
            if response as isize > 0 {
                // Consume any marshalled reference returned by the explicit message.
                let mut raw = ptr::null_mut();
                if ObjectFromLresult(
                    LRESULT(response as isize),
                    &IAccessible::IID,
                    WPARAM(0),
                    &mut raw,
                )
                .is_ok()
                    && !raw.is_null()
                {
                    drop(IAccessible::from_raw(raw));
                }
            }
        }

        let mut raw = ptr::null_mut();
        if let Err(error) =
            AccessibleObjectFromWindow(hwnd, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut raw)
        {
            report.accessible_object_hresult = Some(error.code().0);
            return report;
        }
        if raw.is_null() {
            return report;
        }
        report.accessible_object = true;
        let root = IAccessible::from_raw(raw);
        let child_self = VARIANT::from(CHILDID_SELF as i32);
        report.root_name = root.get_accName(&child_self).ok().map(limited_string);
        report.child_count = root.accChildCount().ok();
        if let Some(total) = report.child_count {
            let count = total.clamp(0, NODE_LIMIT as i32) as usize;
            let mut children: Vec<VARIANT> = (0..count).map(|_| VARIANT::default()).collect();
            let mut obtained = 0;
            if count == 0 || AccessibleChildren(&root, 0, &mut children, &mut obtained).is_ok() {
                let obtained = (obtained.max(0) as usize).min(count);
                report.children_sampled = Some(obtained);
                report.child_objects_sampled = Some(
                    children[..obtained]
                        .iter()
                        .filter(|child| child.Anonymous.Anonymous.vt == VT_DISPATCH)
                        .count(),
                );
            }
            for child in &mut children {
                let _ = VariantClear(child);
            }
        }
    }
    report
}

fn optional_element(
    result: windows::core::Result<IUIAutomationElement>,
) -> windows::core::Result<Option<IUIAutomationElement>> {
    match result {
        Ok(element) => Ok(Some(element)),
        // The generated bindings map a successful null interface to Error::empty().
        Err(error) if error.code() == Error::empty().code() => Ok(None),
        Err(error) => Err(error),
    }
}

fn next_element(
    walker: &IUIAutomationTreeWalker,
    element: IUIAutomationElement,
    ancestors: &mut Vec<IUIAutomationElement>,
) -> windows::core::Result<Option<IUIAutomationElement>> {
    if let Some(child) = optional_element(unsafe { walker.GetFirstChildElement(&element) })? {
        ancestors.push(element);
        return Ok(Some(child));
    }
    let mut element = element;
    while !ancestors.is_empty() {
        if let Some(sibling) = optional_element(unsafe { walker.GetNextSiblingElement(&element) })?
        {
            return Ok(Some(sibling));
        }
        element = ancestors.pop().expect("a parent was present");
    }
    Ok(None)
}

fn probe_uia(hwnd: HWND) -> windows::core::Result<UiaReport> {
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        let timeouts: IUIAutomation2 = automation.cast()?;
        timeouts.SetTransactionTimeout(REQUEST_TIMEOUT_MS)?;
        timeouts.SetConnectionTimeout(REQUEST_TIMEOUT_MS)?;
        let mut element = automation.ElementFromHandle(hwnd)?;
        let walker = automation.RawViewWalker()?;
        let mut ancestors = Vec::new();
        let mut nodes = Vec::new();
        let mut edit_nodes = 0;
        let mut document_nodes = 0;
        let mut text_nodes = 0;
        let mut walk_error_hresult = None;
        loop {
            let control_type = element.CurrentControlType().ok();
            match control_type {
                Some(UIA_EDIT) => edit_nodes += 1,
                Some(UIA_DOCUMENT) => document_nodes += 1,
                Some(UIA_TEXT) => text_nodes += 1,
                _ => {}
            }
            nodes.push(Node {
                control_type: control_type.map(|id| id.0),
                class_name: element.CurrentClassName().ok().map(limited_string),
                automation_id: element.CurrentAutomationId().ok().map(limited_string),
            });
            if nodes.len() == NODE_LIMIT {
                break;
            }
            match next_element(&walker, element, &mut ancestors) {
                Ok(Some(next)) => element = next,
                Ok(None) => break,
                Err(error) => {
                    walk_error_hresult = Some(error.code().0);
                    break;
                }
            }
        }
        Ok(UiaReport {
            node_count: nodes.len(),
            node_limit_reached: nodes.len() == NODE_LIMIT,
            edit_nodes,
            document_nodes,
            text_nodes,
            walk_error_hresult,
            nodes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_has_hard_timeout() {
        const CHILD_MARKER: &str = "TYPERIARY_TEST_STALLED_PROBE";
        if env::var_os(CHILD_MARKER).is_some() {
            thread::sleep(Duration::from_secs(10));
            return;
        }
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args(["--exact", "probe::tests::worker_has_hard_timeout"])
            .env(CHILD_MARKER, "1")
            .creation_flags(CREATE_NO_WINDOW.0);
        let started = Instant::now();
        assert!(worker_reply(command, started, 200).unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
