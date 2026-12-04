use crate::{
    adapter::{Adapters, CONTEXT_QUERY_BUDGET, ContextResolver, TitleRequest, TitleRole},
    core::{
        Access, ContextSnapshot, FocusInspection, FocusNode, InputSample, InputSensor,
        PrivacyGuard, SensorError, SensorEvent,
    },
    diff::is_meaningful,
    privacy::{LocalPrivacyGuard, process_basename, window_access},
};
use std::{
    io,
    mem::{size_of, size_of_val},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_ACCESSDENIED, E_FAIL, HANDLE, HWND},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
            Variant::{VARIANT, VT_BOOL},
        },
        UI::{
            Accessibility::*,
            WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId},
        },
    },
    core::{BSTR, Error, Interface, PWSTR, Result as WinResult},
};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_ANCESTORS: usize = 48;
const MAX_TEXT_UNITS: usize = 32_768;

#[derive(Clone, Copy)]
pub enum SensorMode {
    Live,
    Inspect,
}

pub struct WindowsSensor {
    events: Receiver<SensorEvent>,
}

impl WindowsSensor {
    pub fn start(mode: SensorMode, adapters: Adapters) -> Result<Self, SensorError> {
        let guard = LocalPrivacyGuard::new(adapters.blocked_processes.iter().cloned());
        let (resolver, title_requests) = ContextResolver::new(adapters);
        thread::Builder::new()
            .name("capture-win-title-uia".into())
            .spawn(move || {
                let Ok(_apartment) = Apartment::enter() else {
                    return;
                };
                let Ok(client) = automation(CONTEXT_QUERY_BUDGET.as_millis() as u32) else {
                    return;
                };
                for request in title_requests {
                    let title = find_window_title(&client, &request);
                    let _ = request.reply.send(title);
                }
            })?;

        let (ready, startup) = mpsc::sync_channel(1);
        let (deliver, events) = mpsc::sync_channel(4);
        thread::Builder::new()
            .name("capture-win-focus-uia".into())
            .spawn(move || {
                let start = Apartment::enter().and_then(|apartment| {
                    Worker::new(mode, guard, resolver).map(|worker| (apartment, worker))
                });
                let (_apartment, mut worker) = match start {
                    Ok(worker) if ready.send(Ok(())).is_ok() => worker,
                    Ok(_) => return,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                loop {
                    let start = Instant::now();
                    if deliver.send(worker.sample()).is_err() {
                        break;
                    }
                    thread::sleep(POLL_INTERVAL.saturating_sub(start.elapsed()));
                }
            })?;
        startup.recv_timeout(Duration::from_secs(3))??;
        Ok(Self { events })
    }
}

impl InputSensor for WindowsSensor {
    fn recv_timeout(&self, timeout: Duration) -> Result<Option<SensorEvent>, SensorError> {
        match self.events.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Windows UIA focus worker stopped",
            )
            .into()),
        }
    }
}

struct Apartment;

impl Apartment {
    fn enter() -> WinResult<Self> {
        // This worker owns the COM apartment and has no windows or message pump.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn automation(timeout_ms: u32) -> WinResult<IUIAutomation> {
    unsafe {
        let client: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        let tuning: IUIAutomation2 = client.cast()?;
        tuning.SetConnectionTimeout(timeout_ms)?;
        tuning.SetTransactionTimeout(timeout_ms)?;
        Ok(client)
    }
}

#[derive(Clone, Copy)]
struct Window {
    hwnd: HWND,
    pid: u32,
}

impl Window {
    fn foreground() -> Self {
        unsafe {
            let hwnd = GetForegroundWindow();
            let mut pid = 0;
            if !hwnd.is_invalid() {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            Self { hwnd, pid }
        }
    }

    fn id(self) -> u64 {
        self.hwnd.0 as usize as u64
    }

    fn is_foreground(self) -> bool {
        let current = Self::foreground();
        self.hwnd == current.hwnd && self.pid == current.pid
    }

    fn title(self) -> String {
        let mut title = [0u16; 1024];
        let length = unsafe { GetWindowTextW(self.hwnd, &mut title) };
        String::from_utf16_lossy(&title[..length.max(0) as usize])
    }

    fn restricted(self, access: Access) -> SensorEvent {
        SensorEvent {
            observed_at: Instant::now(),
            context: ContextSnapshot::restricted(self.id(), self.pid, access),
            input: InputSample::Unavailable,
            inspection: None,
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn integrity_level(process: HANDLE) -> WinResult<u32> {
    // The token API fills the aligned buffer and returns a SID pointer into it.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = OwnedHandle(token);
        let mut bytes = 0;
        let _ = GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut bytes);
        if (bytes as usize) < size_of::<TOKEN_MANDATORY_LABEL>() || bytes > 4096 {
            return Err(Error::from(E_FAIL));
        }
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(buffer.as_slice()) as u32,
            &mut bytes,
        )?;
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        if !IsValidSid(label.Label.Sid).as_bool() {
            return Err(Error::from(E_FAIL));
        }
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        if count == 0 {
            return Err(Error::from(E_FAIL));
        }
        Ok(*GetSidSubAuthority(label.Label.Sid, u32::from(count - 1)))
    }
}

fn process_identity(pid: u32) -> WinResult<(String, u32)> {
    unsafe {
        let process = OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut path = vec![0u16; 32_768];
        let mut length = path.len() as u32;
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )?;
        let process_name = process_basename(&String::from_utf16_lossy(&path[..length as usize]));
        Ok((process_name, integrity_level(process.0)?))
    }
}

fn error_access(error: &Error) -> Access {
    if error.code() == E_ACCESSDENIED {
        window_access(0, 0, true)
    } else {
        Access::Unavailable
    }
}

struct Worker {
    mode: SensorMode,
    client: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    guard: LocalPrivacyGuard,
    resolver: ContextResolver,
    integrity: u32,
    focus: Option<TrackedFocus>,
    next_id: u64,
}

struct TrackedFocus {
    window: Window,
    element: IUIAutomationElement,
    id: u64,
    text_nonempty: bool,
}

struct FocusPath {
    control_type: UIA_CONTROLTYPE_ID,
    ancestors: Vec<(IUIAutomationElement, UIA_CONTROLTYPE_ID)>,
    in_window: bool,
    in_collection: bool,
    is_password: bool,
}

impl Worker {
    fn new(
        mode: SensorMode,
        guard: LocalPrivacyGuard,
        resolver: ContextResolver,
    ) -> WinResult<Self> {
        let client = automation(150)?;
        let walker = unsafe { client.RawViewWalker()? };
        let integrity = integrity_level(unsafe { GetCurrentProcess() })?;
        Ok(Self {
            mode,
            client,
            walker,
            integrity,
            guard,
            resolver,
            focus: None,
            next_id: 1,
        })
    }

    fn sample(&mut self) -> SensorEvent {
        let window = Window::foreground();
        if window.pid == 0 {
            return window.restricted(Access::Unavailable);
        }
        let (process, integrity) = match process_identity(window.pid) {
            Ok(identity) => identity,
            Err(error) => return window.restricted(error_access(&error)),
        };
        let privacy = self.guard.check(&process, false);
        if privacy.blocked() {
            self.focus = None;
            return window.restricted(privacy);
        }
        let access = window_access(self.integrity, integrity, false);
        if access != Access::Normal {
            self.focus = None;
            return window.restricted(access);
        }

        match self.read_focus(window, process) {
            Ok(event) => event,
            Err(error) => window.restricted(error_access(&error)),
        }
    }

    fn read_focus(&mut self, window: Window, process: String) -> WinResult<SensorEvent> {
        let element = unsafe { self.client.GetFocusedElement()? };
        let privacy = self.guard.check(&process, is_password(&element)?);
        if privacy.blocked() {
            self.focus = None;
            return Ok(window.restricted(privacy));
        }
        if unsafe { element.CurrentProcessId()? } as u32 != window.pid || !window.is_foreground() {
            return Ok(window.restricted(Access::Unavailable));
        }
        let path = self.focus_path(window, &element)?;
        if path.is_password {
            self.focus = None;
            return Ok(window.restricted(Access::BlockedPassword));
        }
        if !path.in_window {
            return Ok(window.restricted(Access::Unavailable));
        }
        let source = if path.in_collection {
            None
        } else {
            writable_source(&element, path.control_type)?
        };
        if let Err(access) = still_focused(window, &element)? {
            return Ok(window.restricted(access));
        }
        let mut context = ContextSnapshot {
            window_id: window.id(),
            process_id: window.pid,
            process_name: process,
            window_title: window.title(),
            ..ContextSnapshot::default()
        };

        let mut inspection = None;
        let input = match (self.mode, source) {
            (SensorMode::Inspect, source) => {
                inspection = Some(inspect(
                    &context.window_title,
                    &element,
                    &path,
                    source.as_ref(),
                ));
                InputSample::Inspection
            }
            (SensorMode::Live, Some(source)) => {
                let Some(text) = source.read()? else {
                    return Ok(window.restricted(Access::Unavailable));
                };
                if let Err(access) = still_focused(window, &element)? {
                    return Ok(window.restricted(access));
                }
                let previous = self.focus.as_ref().filter(|focus| {
                    focus.window.hwnd == window.hwnd
                        && focus.window.pid == window.pid
                        && unsafe { self.client.CompareElements(&focus.element, &element) }
                            .is_ok_and(|equal| equal.as_bool())
                });
                let text_nonempty = text.chars().any(is_meaningful);
                let verify_clear =
                    previous.is_some_and(|focus| focus.text_nonempty && !text_nonempty);
                let id = previous.map(|focus| focus.id).unwrap_or_else(|| {
                    let id = self.next_id;
                    self.next_id += 1;
                    id
                });
                self.resolver.resolve(&mut context, verify_clear);
                if let Err(access) = still_focused(window, &element)? {
                    return Ok(window.restricted(access));
                }
                self.focus = Some(TrackedFocus {
                    window,
                    element,
                    id,
                    text_nonempty,
                });
                return Ok(SensorEvent {
                    observed_at: Instant::now(),
                    context,
                    input: InputSample::Editable {
                        control_id: id,
                        text,
                        origin_hint: None,
                    },
                    inspection,
                });
            }
            (SensorMode::Live, None) => {
                self.focus = None;
                InputSample::OtherFocus
            }
        };
        self.resolver.resolve(&mut context, false);
        if let Err(access) = still_focused(window, &element)? {
            return Ok(window.restricted(access));
        }
        Ok(SensorEvent {
            observed_at: Instant::now(),
            context,
            input,
            inspection,
        })
    }

    fn focus_path(&self, window: Window, element: &IUIAutomationElement) -> WinResult<FocusPath> {
        unsafe {
            let root = self.client.ElementFromHandle(window.hwnd)?;
            let control_type = element.CurrentControlType()?;
            let mut path = FocusPath {
                control_type,
                ancestors: Vec::new(),
                in_window: self.client.CompareElements(element, &root)?.as_bool(),
                in_collection: collection_role(control_type),
                is_password: false,
            };
            let mut current = element.clone();
            while !path.in_window && path.ancestors.len() < MAX_ANCESTORS {
                let parent = self.walker.GetParentElement(&current)?;
                let role = parent.CurrentControlType()?;
                path.in_collection |= collection_role(role);
                if is_password(&parent)? {
                    path.is_password = true;
                    return Ok(path);
                }
                path.in_window = self.client.CompareElements(&parent, &root)?.as_bool();
                path.ancestors.push((parent.clone(), role));
                current = parent;
            }
            Ok(path)
        }
    }
}

fn is_password(element: &IUIAutomationElement) -> WinResult<bool> {
    let value = unsafe { element.GetCurrentPropertyValue(UIA_IsPasswordPropertyId)? };
    strict_bool(&value).ok_or_else(|| Error::from(E_FAIL))
}

fn strict_bool(value: &VARIANT) -> Option<bool> {
    // UIA can return special VARIANTs for unsupported or mixed text attributes.
    let value = unsafe { &value.Anonymous.Anonymous };
    (value.vt == VT_BOOL).then(|| unsafe { value.Anonymous.boolVal.as_bool() })
}

fn still_focused(window: Window, element: &IUIAutomationElement) -> WinResult<Result<(), Access>> {
    if !window.is_foreground() || !unsafe { element.CurrentHasKeyboardFocus()? }.as_bool() {
        return Ok(Err(Access::Unavailable));
    }
    if is_password(element)? {
        return Ok(Err(Access::BlockedPassword));
    }
    Ok(Ok(()))
}

#[allow(non_upper_case_globals)] // Windows SDK constant names.
fn collection_role(role: UIA_CONTROLTYPE_ID) -> bool {
    matches!(
        role,
        UIA_ListControlTypeId
            | UIA_ListItemControlTypeId
            | UIA_TreeControlTypeId
            | UIA_TreeItemControlTypeId
            | UIA_DataGridControlTypeId
            | UIA_DataItemControlTypeId
            | UIA_TableControlTypeId
            | UIA_MenuItemControlTypeId
    )
}

#[allow(non_upper_case_globals)] // Windows SDK constant names.
fn eligible_role(role: UIA_CONTROLTYPE_ID, automation_id: &str) -> bool {
    match role {
        UIA_EditControlTypeId | UIA_ComboBoxControlTypeId => true,
        UIA_DocumentControlTypeId => automation_id != "RootWebArea",
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ValueDecision {
    UseValue,
    CheckText,
    Reject,
}

fn value_decision(role: UIA_CONTROLTYPE_ID, read_only: bool) -> ValueDecision {
    if !read_only {
        ValueDecision::UseValue
    } else if role == UIA_DocumentControlTypeId {
        ValueDecision::CheckText
    } else {
        ValueDecision::Reject
    }
}

fn text_is_writable(role: UIA_CONTROLTYPE_ID, read_only: Option<bool>) -> bool {
    match read_only {
        Some(read_only) => !read_only,
        None => role != UIA_DocumentControlTypeId,
    }
}

enum TextSource {
    Value(IUIAutomationValuePattern),
    Range(IUIAutomationTextRange),
}

impl TextSource {
    fn pattern_name(&self) -> &'static str {
        match self {
            Self::Value(_) => "value",
            Self::Range(_) => "text",
        }
    }

    fn read(self) -> WinResult<Option<String>> {
        let data = unsafe {
            match self {
                Self::Value(pattern) => pattern.CurrentValue()?,
                Self::Range(range) => range.GetText((MAX_TEXT_UNITS + 1) as i32)?,
            }
        };
        Ok((data.len() <= MAX_TEXT_UNITS).then(|| data.to_string()))
    }
}

fn writable_source(
    element: &IUIAutomationElement,
    role: UIA_CONTROLTYPE_ID,
) -> WinResult<Option<TextSource>> {
    unsafe {
        let automation_id = if role == UIA_DocumentControlTypeId {
            element.CurrentAutomationId()?.to_string()
        } else {
            String::new()
        };
        if !eligible_role(role, &automation_id) || !element.CurrentIsEnabled()?.as_bool() {
            return Ok(None);
        }

        match element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            Ok(value) => match value_decision(role, value.CurrentIsReadOnly()?.as_bool()) {
                ValueDecision::UseValue => return Ok(Some(TextSource::Value(value))),
                ValueDecision::Reject => return Ok(None),
                ValueDecision::CheckText => {}
            },
            Err(error) if error.code() == E_ACCESSDENIED => return Err(error),
            Err(error) => {
                // Confirm absence before falling back from a failed pattern query.
                let available =
                    element.GetCurrentPropertyValue(UIA_IsValuePatternAvailablePropertyId)?;
                if strict_bool(&available) != Some(false) {
                    return Err(error);
                }
            }
        }
        let pattern =
            match element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                Ok(pattern) => pattern,
                Err(error) if error.code() == E_ACCESSDENIED => return Err(error),
                Err(_) => return Ok(None),
            };
        let range = pattern.DocumentRange()?;
        let read_only = range.GetAttributeValue(UIA_IsReadOnlyAttributeId)?;
        Ok(text_is_writable(role, strict_bool(&read_only)).then_some(TextSource::Range(range)))
    }
}

fn inspect(
    window_title: &str,
    element: &IUIAutomationElement,
    path: &FocusPath,
    source: Option<&TextSource>,
) -> FocusInspection {
    let mut focus = describe(
        element,
        path.control_type,
        source.is_some() && path.control_type == UIA_EditControlTypeId,
        !path.in_collection,
    );
    focus.writable_pattern = source.map(|source| source.pattern_name().to_owned());
    let mut ancestors: Vec<_> = path
        .ancestors
        .iter()
        .map(|(element, role)| describe(element, *role, false, !path.in_collection))
        .collect();
    ancestors.last_mut().unwrap_or(&mut focus).name = Some(window_title.to_owned());
    FocusInspection { focus, ancestors }
}

#[allow(non_upper_case_globals)] // Windows SDK constant names.
fn describe(
    element: &IUIAutomationElement,
    role: UIA_CONTROLTYPE_ID,
    name: bool,
    metadata: bool,
) -> FocusNode {
    let control_type = match role {
        UIA_ButtonControlTypeId => "Button",
        UIA_ComboBoxControlTypeId => "ComboBox",
        UIA_CustomControlTypeId => "Custom",
        UIA_DataGridControlTypeId => "DataGrid",
        UIA_DataItemControlTypeId => "DataItem",
        UIA_DocumentControlTypeId => "Document",
        UIA_EditControlTypeId => "Edit",
        UIA_GroupControlTypeId => "Group",
        UIA_HeaderControlTypeId => "Header",
        UIA_ListControlTypeId => "List",
        UIA_ListItemControlTypeId => "ListItem",
        UIA_PaneControlTypeId => "Pane",
        UIA_TabControlTypeId => "Tab",
        UIA_TabItemControlTypeId => "TabItem",
        UIA_TextControlTypeId => "Text",
        UIA_TitleBarControlTypeId => "TitleBar",
        UIA_ToolBarControlTypeId => "ToolBar",
        UIA_TreeControlTypeId => "Tree",
        UIA_TreeItemControlTypeId => "TreeItem",
        UIA_WindowControlTypeId => "Window",
        _ => "Other",
    };
    FocusNode {
        control_type: control_type.into(),
        control_type_id: role.0,
        name: name
            .then(|| unsafe { element.CurrentName() }.ok().map(|s| s.to_string()))
            .flatten(),
        automation_id: metadata
            .then(|| {
                unsafe { element.CurrentAutomationId() }
                    .ok()
                    .map(|s| s.to_string())
            })
            .flatten(),
        class_name: metadata
            .then(|| {
                unsafe { element.CurrentClassName() }
                    .ok()
                    .map(|s| s.to_string())
            })
            .flatten(),
        writable_pattern: None,
        is_password: false,
    }
}

fn find_window_title(client: &IUIAutomation, request: &TitleRequest) -> Option<String> {
    let window = Window {
        hwnd: HWND(request.window_id as usize as *mut _),
        pid: request.process_id,
    };
    if !window.is_foreground() {
        return None;
    }
    let deadline = request.deadline;
    let root = within(deadline, || unsafe {
        client.ElementFromHandle(window.hwnd)
    })?;
    if within(deadline, || unsafe { root.CurrentProcessId() })? as u32 != window.pid {
        return None;
    }
    request.paths.iter().find_map(|path| {
        let mut element = root.clone();
        for node in path {
            let role = match node.role {
                TitleRole::TitleBar => UIA_TitleBarControlTypeId,
                TitleRole::Group => UIA_GroupControlTypeId,
                TitleRole::Pane => UIA_PaneControlTypeId,
                TitleRole::ToolBar => UIA_ToolBarControlTypeId,
                TitleRole::Text => UIA_TextControlTypeId,
                TitleRole::Header => UIA_HeaderControlTypeId,
            };
            let mut condition = within(deadline, || unsafe {
                client.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(role.0))
            })?;
            if let Some(id) = node.automation_id.as_deref() {
                let id = within(deadline, || unsafe {
                    client.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
                })?;
                condition = within(deadline, || unsafe {
                    client.CreateAndCondition(&condition, &id)
                })?;
            }
            let matches = within(deadline, || unsafe {
                element.FindAll(TreeScope_Children, &condition)
            })?;
            if within(deadline, || unsafe { matches.Length() })? != 1 {
                return None;
            }
            element = within(deadline, || unsafe { matches.GetElement(0) })?;
            if within(deadline, || is_password(&element))?
                || within(deadline, || unsafe { element.CurrentProcessId() })? as u32 != window.pid
            {
                return None;
            }
        }
        if !window.is_foreground() {
            return None;
        }
        let name: BSTR = within(deadline, || unsafe { element.CurrentName() })?;
        (name.len() <= 512 && window.is_foreground()).then(|| name.to_string())
    })
}

fn within<T>(deadline: Instant, operation: impl FnOnce() -> WinResult<T>) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    let result = operation().ok()?;
    (Instant::now() < deadline).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligible_roles_include_edit_combo_box_and_non_root_document() {
        for (role, automation_id, eligible) in [
            (UIA_EditControlTypeId, "editor", true),
            (UIA_ComboBoxControlTypeId, "search", true),
            (UIA_DocumentControlTypeId, "editor", true),
            (UIA_DocumentControlTypeId, "", true),
            (UIA_DocumentControlTypeId, "RootWebArea", false),
            (UIA_TextControlTypeId, "transcript", false),
            (UIA_ListControlTypeId, "messages", false),
        ] {
            assert_eq!(
                eligible_role(role, automation_id),
                eligible,
                "{role:?} {automation_id}"
            );
        }
    }

    #[test]
    fn value_pattern_writability_and_text_fallback_matrix() {
        for (role, read_only_result) in [
            (UIA_EditControlTypeId, ValueDecision::Reject),
            (UIA_ComboBoxControlTypeId, ValueDecision::Reject),
            (UIA_DocumentControlTypeId, ValueDecision::CheckText),
        ] {
            assert_eq!(
                value_decision(role, false),
                ValueDecision::UseValue,
                "{role:?}"
            );
            assert_eq!(value_decision(role, true), read_only_result, "{role:?}");
        }
    }

    #[test]
    fn text_pattern_requires_explicit_writability_for_documents() {
        for (role, accepts_missing_attribute) in [
            (UIA_EditControlTypeId, true),
            (UIA_ComboBoxControlTypeId, true),
            (UIA_DocumentControlTypeId, false),
        ] {
            assert!(text_is_writable(role, Some(false)), "{role:?}");
            assert!(!text_is_writable(role, Some(true)), "{role:?}");
            assert_eq!(
                text_is_writable(role, None),
                accepts_missing_attribute,
                "{role:?}"
            );
        }
    }

    #[test]
    fn uia_access_denied_maps_to_elevated_placeholder() {
        let window = Window {
            hwnd: HWND::default(),
            pid: 7,
        };
        let event = window.restricted(error_access(&Error::from(E_ACCESSDENIED)));
        assert_eq!(event.context.access, Access::Elevated);
        assert_eq!(event.context.window_title, "[Elevated-App]");
        assert!(matches!(event.input, InputSample::Unavailable));
        assert!(event.inspection.is_none());
    }
}
