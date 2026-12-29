use crate::{
    adapter::{Adapters, CONTEXT_QUERY_BUDGET, ContextResolver, TitleRequest, TitleRole},
    core::{
        Access, ContextSnapshot, FocusTextScope, InputSample, InputSensor, PrivacyGuard,
        SensorError, SensorEvent,
    },
    diff::is_meaningful,
    privacy::{
        LocalPrivacyGuard, is_sensitive_window_title, is_uia_excluded_process, process_basename,
        window_access,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    fmt, io,
    mem::{size_of, size_of_val},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CO_E_SERVER_EXEC_FAILURE, CloseHandle, E_ACCESSDENIED, E_FAIL, HANDLE, HWND, RECT,
            RPC_E_CALL_REJECTED, RPC_E_SERVERCALL_RETRYLATER,
        },
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize, SAFEARRAY,
            },
            Ole::{
                SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound,
                SafeArrayGetUBound, SafeArrayGetVartype,
            },
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
            Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_R8},
        },
        UI::{
            Accessibility::*,
            WindowsAndMessaging::{
                GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
            },
        },
    },
    core::{BOOL, BSTR, Error, Interface, PWSTR, Result as WinResult},
};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const POLL_IDLE_MEDIUM: Duration = Duration::from_millis(300);
const POLL_IDLE_LONG: Duration = Duration::from_millis(1000);
const POLL_MIN_SLEEP: Duration = Duration::from_millis(25);
const PID_IDENTITY_TTL: Duration = Duration::from_secs(2);
const PID_CACHE_MAX: usize = 64;
const HIGH_INTEGRITY: u32 = 0x3000;
const MAX_ANCESTORS: usize = 96;
const FOCUS_BECAME_PASSWORD: windows::core::HRESULT = windows::core::HRESULT(0x8004_F001u32 as i32);
const MAX_SCOPE_BYTES: usize = 4096;
const MAX_TEXT_UNITS: usize = 32_768;
const PLACEHOLDER_MAX_DEPTH: usize = 2;
const PLACEHOLDER_MAX_NODES: usize = 8;
const FOCUS_UIA_TIMEOUT_MS: u32 = 80;
const FOCUS_SAMPLE_BUDGET: Duration = Duration::from_millis(100);
const STALL_THRESHOLD: Duration = Duration::from_millis(60);
const HEAVY_SKIP_COOLDOWN: Duration = Duration::from_secs(30);
const WINDOW_BACKOFF_MS: &[u64] = &[400, 800, 1_500, 3_000];
const COMPOSING_PAUSE_MAX_TTL: Duration = Duration::from_secs(15);
const UIA_ERROR_TIMEOUT: windows::core::HRESULT = windows::core::HRESULT(0x8007_05B4u32 as i32);
const UIA_TIMEOUT_HR: windows::core::HRESULT = windows::core::HRESULT(UIA_E_TIMEOUT as i32);
const UIA_GONE_HR: windows::core::HRESULT =
    windows::core::HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32);

#[derive(Clone, Copy)]
struct PauseWindow {
    window: (u64, u32),
    until: Instant,
}

/// Shared gate that physically pauses cross-process UIA queries while Rime/Weasel
/// is actively composing in the foreground window, preventing TSF × UIA re-entrancy.
#[derive(Clone, Default)]
pub struct UiaPauseGate {
    inner: Arc<Mutex<Option<PauseWindow>>>,
}

impl UiaPauseGate {
    pub fn set_composing(&self, window: (u64, u32), active: bool) {
        self.set_composing_at(window, active, Instant::now());
    }

    fn set_composing_at(&self, window: (u64, u32), active: bool, now: Instant) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if active {
            *guard = Some(PauseWindow {
                window,
                until: now + COMPOSING_PAUSE_MAX_TTL,
            });
        } else if guard.is_some_and(|p| p.window == window) {
            *guard = None;
        }
    }

    pub fn clear_if_not(&self, window: (u64, u32)) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some_and(|p| p.window != window) {
            *guard = None;
        }
    }

    pub fn clear(&self) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn is_paused_for(&self, window: (u64, u32), now: Instant) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match *guard {
            Some(p) if p.window == window && now < p.until => true,
            Some(p) if now >= p.until => {
                *guard = None;
                false
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorMode {
    Live,
}

pub struct WindowsSensor {
    events: Receiver<SensorEvent>,
}

impl WindowsSensor {
    pub fn start(mode: SensorMode, adapters: Adapters) -> Result<Self, SensorError> {
        Self::start_with_pause(mode, adapters, UiaPauseGate::default())
    }

    pub fn start_with_pause(
        mode: SensorMode,
        adapters: Adapters,
        pause: UiaPauseGate,
    ) -> Result<Self, SensorError> {
        let SensorMode::Live = mode;
        let guard = LocalPrivacyGuard::new(adapters.blocked_processes.iter().cloned());
        let (resolver, title_requests) = ContextResolver::new(adapters);
        thread::Builder::new()
            .name("capture-win-title-uia".into())
            .spawn(move || {
                let mut state: Option<LazyTitleUia> = None;
                for request in title_requests {
                    if state.is_none() {
                        state = Apartment::enter().ok().and_then(|apartment| {
                            create_automation(CONTEXT_QUERY_BUDGET.as_millis() as u32)
                                .ok()
                                .map(|client| LazyTitleUia {
                                    client,
                                    _apartment: apartment,
                                })
                        });
                    }
                    let title = state
                        .as_ref()
                        .and_then(|lazy| find_window_title(&lazy.client, &request));
                    let _ = request.reply.send(title);
                }
            })?;

        let (ready, startup) = mpsc::sync_channel(1);
        let (deliver, events) = mpsc::sync_channel(4);
        thread::Builder::new()
            .name("capture-win-focus-uia".into())
            .spawn(move || {
                let start = Apartment::enter()
                    .map_err(|source| UiaInitError {
                        stage: "CoInitializeEx(COINIT_MULTITHREADED)",
                        source,
                    })
                    .and_then(|apartment| {
                        Worker::new(guard, resolver, pause).map(|worker| (apartment, worker))
                    });
                let (_apartment, mut worker) = match start {
                    Ok(worker) if ready.send(Ok(())).is_ok() => worker,
                    Ok(_) => return,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let mut last_hwnd = HWND::default();
                let mut last_input_tick = system_input_tick();
                loop {
                    let start = Instant::now();
                    if let Some(event) = worker.sample()
                        && deliver.send(event).is_err()
                    {
                        break;
                    }
                    let fg = unsafe { GetForegroundWindow() };
                    let tick = system_input_tick();
                    let changed = fg != last_hwnd || tick != last_input_tick;
                    last_hwnd = fg;
                    last_input_tick = tick;
                    let target_interval = if changed {
                        POLL_INTERVAL
                    } else {
                        match system_idle_ms() {
                            Some(ms) if ms >= 10_000 => POLL_IDLE_LONG,
                            Some(ms) if ms >= 2_000 => POLL_IDLE_MEDIUM,
                            _ => POLL_INTERVAL,
                        }
                    };
                    let elapsed = start.elapsed();
                    // Always yield at least POLL_MIN_SLEEP, and back off proportionally
                    // when a sample stalls so a slow window never enters a tight RPC flood.
                    let mut sleep = target_interval.saturating_sub(elapsed).max(POLL_MIN_SLEEP);
                    if elapsed >= STALL_THRESHOLD {
                        sleep = sleep.max(elapsed.min(Duration::from_millis(500)));
                    }
                    thread::sleep(sleep);
                }
            })?;
        startup.recv_timeout(Duration::from_secs(5))??;
        Ok(Self { events })
    }
}

struct LazyTitleUia {
    client: IUIAutomation,
    _apartment: Apartment,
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

pub struct Apartment;

impl Apartment {
    pub fn enter() -> WinResult<Self> {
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

#[derive(Debug)]
pub struct UiaInitError {
    stage: &'static str,
    source: Error,
}

impl UiaInitError {
    pub fn source_error(&self) -> &Error {
        &self.source
    }

    pub fn code(&self) -> windows::core::HRESULT {
        self.source.code()
    }
}

impl fmt::Display for UiaInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.stage, self.source)
    }
}

impl std::error::Error for UiaInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

static UIA_INIT_LOCK: Mutex<()> = Mutex::new(());
const UIA_INIT_RETRY_DELAYS_MS: &[u64] = &[100, 200, 400, 800];

pub fn is_retryable_uia_init_error(error: &Error) -> bool {
    let code = error.code();
    code == E_FAIL
        || code == RPC_E_CALL_REJECTED
        || code == RPC_E_SERVERCALL_RETRYLATER
        || code == CO_E_SERVER_EXEC_FAILURE
}

fn retry_uia_init<T>(mut init: impl FnMut() -> Result<T, UiaInitError>) -> Result<T, UiaInitError> {
    let mut attempt = 0;
    loop {
        let result = {
            let _guard = UIA_INIT_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            init()
        };
        match result {
            Ok(value) => return Ok(value),
            Err(error)
                if is_retryable_uia_init_error(&error.source)
                    && attempt < UIA_INIT_RETRY_DELAYS_MS.len() =>
            {
                let delay = Duration::from_millis(UIA_INIT_RETRY_DELAYS_MS[attempt]);
                attempt += 1;
                thread::sleep(delay);
            }
            Err(error) => return Err(error),
        }
    }
}

fn create_automation_inner(timeout_ms: u32) -> Result<IUIAutomation, UiaInitError> {
    unsafe {
        let client: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
            .map_err(|source| UiaInitError {
            stage: "CoCreateInstance(CUIAutomation8)",
            source,
        })?;
        let tuning: IUIAutomation2 = client.cast().map_err(|source| UiaInitError {
            stage: "cast::<IUIAutomation2>()",
            source,
        })?;
        tuning
            .SetConnectionTimeout(timeout_ms)
            .map_err(|source| UiaInitError {
                stage: "SetConnectionTimeout",
                source,
            })?;
        tuning
            .SetTransactionTimeout(timeout_ms)
            .map_err(|source| UiaInitError {
                stage: "SetTransactionTimeout",
                source,
            })?;
        Ok(client)
    }
}

pub fn create_automation(timeout_ms: u32) -> Result<IUIAutomation, UiaInitError> {
    retry_uia_init(|| create_automation_inner(timeout_ms))
}

fn create_automation_with_walker(
    timeout_ms: u32,
) -> Result<(IUIAutomation, IUIAutomationTreeWalker), UiaInitError> {
    retry_uia_init(|| {
        let client = create_automation_inner(timeout_ms)?;
        let walker = unsafe { client.RawViewWalker() }.map_err(|source| UiaInitError {
            stage: "RawViewWalker()",
            source,
        })?;
        Ok((client, walker))
    })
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
            text_scope: None,
            scope_control_id: None,
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub fn integrity_level(process: HANDLE) -> WinResult<u32> {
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

fn system_input_tick() -> u32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        info.dwTime
    } else {
        0
    }
}

fn system_idle_ms() -> Option<u32> {
    use windows::Win32::{
        System::SystemInformation::GetTickCount,
        UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    };
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        Some(unsafe { GetTickCount() }.wrapping_sub(info.dwTime))
    } else {
        None
    }
}

pub fn process_identity(pid: u32) -> WinResult<(String, u32)> {
    unsafe {
        let process = OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        // Fast stack buffer covers almost all Windows executable paths without a 64 KiB heap alloc.
        let mut stack = [0u16; 512];
        let mut length = stack.len() as u32;
        let path_str = if QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(stack.as_mut_ptr()),
            &mut length,
        )
        .is_ok()
        {
            String::from_utf16_lossy(&stack[..length as usize])
        } else {
            let mut heap = vec![0u16; 32_768];
            let mut heap_len = heap.len() as u32;
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                PWSTR(heap.as_mut_ptr()),
                &mut heap_len,
            )?;
            String::from_utf16_lossy(&heap[..heap_len as usize])
        };
        let process_name = process_basename(&path_str);
        Ok((process_name, integrity_level(process.0)?))
    }
}

fn error_access(error: &Error) -> Access {
    if error.code() == FOCUS_BECAME_PASSWORD {
        Access::BlockedPassword
    } else if error.code() == E_ACCESSDENIED {
        window_access(0, 0, true)
    } else {
        Access::Unavailable
    }
}

fn create_cache_request(
    client: &IUIAutomation,
    props: &[UIA_PROPERTY_ID],
) -> WinResult<IUIAutomationCacheRequest> {
    unsafe {
        let req = client.CreateCacheRequest()?;
        req.SetTreeScope(TreeScope_Element)?;
        for &prop in props {
            req.AddProperty(prop)?;
        }
        Ok(req)
    }
}

fn is_uia_stall_error(error: &Error) -> bool {
    let code = error.code();
    code == UIA_TIMEOUT_HR
        || code == RPC_E_CALL_REJECTED
        || code == RPC_E_SERVERCALL_RETRYLATER
        || code == UIA_ERROR_TIMEOUT
}

fn is_element_gone_error(error: &Error) -> bool {
    error.code() == UIA_GONE_HR
}

fn is_password_cached(element: &IUIAutomationElement) -> WinResult<bool> {
    let value = unsafe { element.GetCachedPropertyValue(UIA_IsPasswordPropertyId)? };
    strict_bool(&value).ok_or_else(|| Error::from(E_FAIL))
}

#[derive(Debug, Default)]
struct WindowUiaHealth {
    consecutive_stalls: u32,
    backoff_until: Option<Instant>,
    skip_heavy_until: Option<Instant>,
}

impl WindowUiaHealth {
    fn in_backoff(&self, now: Instant) -> bool {
        self.backoff_until.is_some_and(|until| now < until)
    }

    fn skip_heavy(&self, now: Instant) -> bool {
        self.skip_heavy_until.is_some_and(|until| now < until)
    }

    fn record_stall(&mut self, now: Instant) {
        let idx = (self.consecutive_stalls as usize).min(WINDOW_BACKOFF_MS.len() - 1);
        self.consecutive_stalls = self.consecutive_stalls.saturating_add(1);
        self.backoff_until = Some(now + Duration::from_millis(WINDOW_BACKOFF_MS[idx]));
        self.skip_heavy_until = Some(now + HEAVY_SKIP_COOLDOWN);
    }

    fn record_fast_success(&mut self) {
        self.consecutive_stalls = 0;
        self.backoff_until = None;
    }
}

struct Worker {
    client: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    ancestor_cache: IUIAutomationCacheRequest,
    pause: UiaPauseGate,
    guard: LocalPrivacyGuard,
    resolver: ContextResolver,
    window_health: HashMap<(u64, u32), WindowUiaHealth>,
    pid_cache: HashMap<u32, (Instant, String, u32)>,
    integrity: u32,
    focus: Option<TrackedFocus>,
    next_id: u64,
}

struct TrackedFocus {
    window: Window,
    element: IUIAutomationElement,
    id: u64,
    control_type: UIA_CONTROLTYPE_ID,
    in_collection: bool,
    scope_pattern: Option<IUIAutomationTextPattern>,
    placeholders: Vec<String>,
    text_nonempty: bool,
    initial_name: String,
    name_mirrors_value: bool,
}

struct FocusPath {
    control_type: UIA_CONTROLTYPE_ID,
    ancestors: Vec<(IUIAutomationElement, UIA_CONTROLTYPE_ID)>,
    in_window: bool,
    in_collection: bool,
    is_password: bool,
}

fn should_refresh_peer(previous_nonempty: Option<bool>, current_nonempty: bool) -> bool {
    match previous_nonempty {
        None => true,
        Some(prev) => prev != current_nonempty,
    }
}

impl Worker {
    fn new(
        guard: LocalPrivacyGuard,
        resolver: ContextResolver,
        pause: UiaPauseGate,
    ) -> Result<Self, UiaInitError> {
        let (client, walker) = create_automation_with_walker(FOCUS_UIA_TIMEOUT_MS)?;
        let ancestor_cache = create_cache_request(
            &client,
            &[
                UIA_ProcessIdPropertyId,
                UIA_ControlTypePropertyId,
                UIA_IsPasswordPropertyId,
                UIA_NativeWindowHandlePropertyId,
            ],
        )
        .map_err(|source| UiaInitError {
            stage: "CreateCacheRequest(ancestor)",
            source,
        })?;
        let integrity =
            integrity_level(unsafe { GetCurrentProcess() }).map_err(|source| UiaInitError {
                stage: "integrity_level(GetCurrentProcess())",
                source,
            })?;
        Ok(Self {
            client,
            walker,
            ancestor_cache,
            pause,
            integrity,
            guard,
            resolver,
            window_health: HashMap::new(),
            pid_cache: HashMap::new(),
            focus: None,
            next_id: 1,
        })
    }

    fn is_allowed_element_pid(&mut self, window: Window, elem_pid: u32) -> WinResult<bool> {
        if elem_pid == window.pid {
            return Ok(true);
        }
        if elem_pid == 0 || elem_pid == std::process::id() {
            return Ok(false);
        }
        let (process, level) = self.cached_process_identity(elem_pid)?;
        Ok(self.guard.check(&process, false) == Access::Normal
            && window_access(self.integrity, level, level >= HIGH_INTEGRITY) == Access::Normal)
    }

    fn prune_window_maps(&mut self, now: Instant) {
        if self.window_health.len() > 32 {
            self.window_health
                .retain(|_, h| h.in_backoff(now) || h.skip_heavy(now));
        }
    }

    fn cached_process_identity(&mut self, pid: u32) -> WinResult<(String, u32)> {
        let now = Instant::now();
        if let Some((at, name, level)) = self.pid_cache.get(&pid)
            && now.saturating_duration_since(*at) < PID_IDENTITY_TTL
        {
            return Ok((name.clone(), *level));
        }
        let (name, level) = match process_identity(pid) {
            Ok(id) => id,
            Err(error) => {
                self.pid_cache.remove(&pid);
                return Err(error);
            }
        };
        if self.pid_cache.len() >= PID_CACHE_MAX {
            self.pid_cache
                .retain(|_, (at, _, _)| now.saturating_duration_since(*at) < PID_IDENTITY_TTL);
            if self.pid_cache.len() >= PID_CACHE_MAX {
                self.pid_cache.clear();
            }
        }
        self.pid_cache.insert(pid, (now, name.clone(), level));
        Ok((name, level))
    }

    fn clear_focus(&mut self) {
        self.focus = None;
    }

    fn clear_focus_for_access(&mut self, window: Window, access: Access) {
        if access != Access::Unavailable
            || self.focus.as_ref().is_some_and(|focus| {
                focus.window.hwnd != window.hwnd || focus.window.pid != window.pid
            })
        {
            self.clear_focus();
        }
    }

    fn sample(&mut self) -> Option<SensorEvent> {
        let window = Window::foreground();
        if window.pid == 0 {
            self.clear_focus();
            return Some(window.restricted(Access::Unavailable));
        }
        if window.pid == std::process::id() {
            self.clear_focus();
            return Some(window.restricted(Access::BlockedProcess));
        }
        let (process, integrity) = match self.cached_process_identity(window.pid) {
            Ok(identity) => identity,
            Err(error) => {
                self.clear_focus();
                return Some(window.restricted(error_access(&error)));
            }
        };
        let privacy = self.guard.check(&process, false);
        if privacy.blocked() {
            self.clear_focus();
            return Some(window.restricted(privacy));
        }
        let access = window_access(self.integrity, integrity, integrity >= HIGH_INTEGRITY);
        if access != Access::Normal {
            self.clear_focus();
            return Some(window.restricted(access));
        }

        // Zero-UIA mode for processes with fragile Qt/CEF accessibility bridges (e.g. DingTalk):
        // emit pure Win32 window/title context without ever invoking IUIAutomation.
        if is_uia_excluded_process(&process) {
            self.clear_focus();
            let title = window.title();
            if is_sensitive_window_title(&title) {
                return Some(window.restricted(Access::BlockedPassword));
            }
            let mut context = ContextSnapshot {
                window_id: window.id(),
                process_id: window.pid,
                process_name: process,
                window_title: title,
                access: Access::Normal,
                ..ContextSnapshot::default()
            };
            self.resolver.resolve(&mut context, false);
            return Some(SensorEvent {
                observed_at: Instant::now(),
                context,
                input: InputSample::Unavailable,
                text_scope: None,
                scope_control_id: None,
            });
        }

        let win_key = (window.id(), window.pid);
        let now = Instant::now();
        // Physically pause cross-process UIA queries while the user is composing in Rime/Weasel
        // on this exact window, preventing TSF × UIA re-entrancy inside host editors.
        if self.pause.is_paused_for(win_key, now) {
            return None;
        }
        self.prune_window_maps(now);
        if self
            .window_health
            .get(&win_key)
            .is_some_and(|h| h.in_backoff(now))
        {
            return Some(window.restricted(Access::Unavailable));
        }
        let skip_heavy = self
            .window_health
            .get(&win_key)
            .is_some_and(|h| h.skip_heavy(now));
        let started = Instant::now();
        match self.read_focus(window, process, skip_heavy, started + FOCUS_SAMPLE_BUDGET) {
            Ok(event) => {
                if started.elapsed() >= STALL_THRESHOLD {
                    self.window_health
                        .entry(win_key)
                        .or_default()
                        .record_stall(Instant::now());
                } else if let Some(health) = self.window_health.get_mut(&win_key) {
                    health.record_fast_success();
                }
                Some(event)
            }
            Err(error) => {
                let access = error_access(&error);
                if access == Access::Unavailable || started.elapsed() >= STALL_THRESHOLD {
                    self.window_health
                        .entry(win_key)
                        .or_default()
                        .record_stall(Instant::now());
                }
                self.clear_focus_for_access(window, access);
                Some(window.restricted(access))
            }
        }
    }

    fn read_focus(
        &mut self,
        window: Window,
        process: String,
        skip_heavy: bool,
        deadline: Instant,
    ) -> WinResult<SensorEvent> {
        let element = unsafe {
            self.client
                .GetFocusedElementBuildCache(&self.ancestor_cache)?
        };
        let privacy = self.guard.check(&process, is_password_cached(&element)?);
        if privacy.blocked() {
            self.clear_focus();
            return Ok(window.restricted(privacy));
        }
        let elem_pid = unsafe { element.CachedProcessId()? } as u32;
        if !self.is_allowed_element_pid(window, elem_pid)? || !window.is_foreground() {
            self.clear_focus_for_access(window, Access::Unavailable);
            return Ok(window.restricted(Access::Unavailable));
        }
        // Check same-focus identity BEFORE walking UIA ancestors or running placeholder BFS.
        // Propagate transient COM errors instead of minting a bogus new control_id.
        let same_focus = if let Some(focus) = self
            .focus
            .as_ref()
            .filter(|focus| focus.window.hwnd == window.hwnd && focus.window.pid == window.pid)
        {
            match unsafe { self.client.CompareElements(&focus.element, &element) } {
                Ok(equal) => equal.as_bool(),
                Err(err) if is_element_gone_error(&err) => false,
                Err(err) => return Err(err),
            }
        } else {
            false
        };
        let (control_type, in_collection, full_path) = if same_focus {
            let focus = self.focus.as_ref().unwrap();
            (focus.control_type, focus.in_collection, None)
        } else {
            let path = self.focus_path(window, &element, deadline)?;
            if path.is_password {
                self.clear_focus();
                return Ok(window.restricted(Access::BlockedPassword));
            }
            if !path.in_window {
                self.clear_focus_for_access(window, Access::Unavailable);
                return Ok(window.restricted(Access::Unavailable));
            }
            (path.control_type, path.in_collection, Some(path))
        };
        let source = if in_collection {
            None
        } else {
            writable_source(&element, control_type)?
        };
        if Instant::now() >= deadline {
            return Err(Error::from(UIA_TIMEOUT_HR));
        }
        if let Err(access) = still_focused(&self.client, window, &element)? {
            self.clear_focus_for_access(window, access);
            return Ok(window.restricted(access));
        }
        let mut context = ContextSnapshot {
            window_id: window.id(),
            process_id: window.pid,
            process_name: process,
            window_title: window.title(),
            ..ContextSnapshot::default()
        };

        let editable = source.is_some();
        let mut text = source.map(TextSource::read).transpose()?.flatten();
        if Instant::now() >= deadline {
            return Err(Error::from(UIA_TIMEOUT_HR));
        }
        let empty_value = text
            .as_ref()
            .is_some_and(|text| !text.chars().any(is_meaningful));
        let pattern = if let Some(path) = full_path.as_ref() {
            self.scope_pattern(window, &element, path, editable, deadline)?
        } else {
            self.focus.as_ref().unwrap().scope_pattern.clone()
        };
        let mut text_scope = if let Some(ref pattern) = pattern {
            let mut scope = self.read_text_scope(window, &element, pattern, editable, deadline)?;
            scope.multiline = editable
                && text.as_ref().is_none_or(|full| {
                    full.contains(['\n', '\r'])
                        || scope
                            .current_line
                            .as_ref()
                            .is_some_and(|line| line.len() < full.len())
                });
            Some(scope)
        } else {
            text.as_ref().map(|text| FocusTextScope {
                editable: true,
                multiline: text.contains(['\n', '\r']),
                current_line: extract_logical_fallback_line(text),
                ..FocusTextScope::default()
            })
        };

        let previous = same_focus.then(|| self.focus.as_ref().unwrap());
        let current_name = if editable
            && !same_focus
            && Instant::now() < deadline
            && (control_type == UIA_EditControlTypeId || control_type == UIA_DocumentControlTypeId)
        {
            self.read_placeholder_data(deadline, || unsafe { element.CurrentName() })?
                .map(|name| name.to_string())
        } else {
            None
        };
        let (initial_name, name_mirrors_value, name_candidate) = if same_focus {
            let focus = self.focus.as_ref().unwrap();
            let candidate = (!focus.name_mirrors_value && !focus.initial_name.trim().is_empty())
                .then(|| focus.initial_name.clone());
            (
                focus.initial_name.clone(),
                focus.name_mirrors_value,
                candidate,
            )
        } else {
            track_focus_name(None, current_name)
        };
        let cached_placeholders = if editable {
            let placeholders = if same_focus {
                self.focus.as_ref().unwrap().placeholders.clone()
            } else {
                let mut candidates = if skip_heavy || Instant::now() >= deadline {
                    Vec::new()
                } else {
                    self.placeholder_candidates(window, &element, deadline)?
                };
                candidates.extend(name_candidate);
                candidates
            };
            clear_placeholder_text(&mut text, text_scope.as_mut(), empty_value, &placeholders);
            placeholders
        } else {
            Vec::new()
        };
        if editable
            && text.is_none()
            && !text_scope
                .as_ref()
                .is_some_and(|scope| scope.selection.is_some() || scope.current_line.is_some())
        {
            self.clear_focus_for_access(window, Access::Unavailable);
            return Ok(window.restricted(Access::Unavailable));
        }

        let text_nonempty = text
            .as_ref()
            .is_some_and(|text| text.chars().any(is_meaningful));
        let refresh_peer =
            should_refresh_peer(previous.map(|focus| focus.text_nonempty), text_nonempty);
        let id = previous.map(|focus| focus.id).unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            id
        });
        self.resolver.resolve(&mut context, refresh_peer);
        self.check_focus(window, &element)?;
        self.focus = Some(TrackedFocus {
            window,
            element,
            id,
            control_type,
            in_collection,
            scope_pattern: pattern,
            placeholders: cached_placeholders,
            text_nonempty,
            initial_name,
            name_mirrors_value,
        });
        Ok(SensorEvent {
            observed_at: Instant::now(),
            context,
            input: text.map_or(InputSample::OtherFocus, |text| InputSample::Editable {
                control_id: id,
                text,
            }),
            scope_control_id: Some(id),
            text_scope,
        })
    }

    fn check_focus(&self, window: Window, element: &IUIAutomationElement) -> WinResult<()> {
        match still_focused(&self.client, window, element)? {
            Ok(()) => Ok(()),
            Err(Access::BlockedPassword) => Err(Error::from(FOCUS_BECAME_PASSWORD)),
            Err(_) => Err(Error::from(E_FAIL)),
        }
    }

    fn read_placeholder_data<T>(
        &self,
        deadline: Instant,
        read: impl FnOnce() -> WinResult<T>,
    ) -> WinResult<Option<T>> {
        optional_pattern_call_budget(read(), deadline)
    }

    fn placeholder_candidates(
        &self,
        window: Window,
        element: &IUIAutomationElement,
        deadline: Instant,
    ) -> WinResult<Vec<String>> {
        // Verify focus stability once at entry and once at exit rather than twice per property RPC.
        self.check_focus(window, element)?;
        let property = |id| {
            self.read_placeholder_data(deadline, || unsafe { element.GetCurrentPropertyValue(id) })
        };
        let mut candidates = property(UIA_AriaPropertiesPropertyId)?
            .as_ref()
            .and_then(variant_string)
            .map_or_else(Vec::new, |aria| parse_aria_placeholders(&aria));
        let help = self
            .read_placeholder_data(deadline, || unsafe { element.CurrentHelpText() })?
            .map(|help| help.to_string());
        candidates.extend(help.filter(|help| !help.trim().is_empty()));
        let description = property(UIA_FullDescriptionPropertyId)?
            .as_ref()
            .and_then(variant_string);
        candidates.extend(description.filter(|description| !description.trim().is_empty()));

        let mut parents = VecDeque::from([(element.clone(), 0)]);
        let mut visited = 0;
        while let Some((parent, depth)) = parents.pop_front() {
            if Instant::now() >= deadline {
                return Err(Error::from(UIA_TIMEOUT_HR));
            }
            let mut next = self.read_placeholder_data(deadline, || unsafe {
                self.walker.GetFirstChildElement(&parent)
            })?;
            while let Some(node) = next {
                if Instant::now() >= deadline {
                    return Err(Error::from(UIA_TIMEOUT_HR));
                }
                visited += 1;
                if self.read_placeholder_child(window, &node, deadline, &mut candidates)?
                    && depth + 1 < PLACEHOLDER_MAX_DEPTH
                {
                    parents.push_back((node.clone(), depth + 1));
                }
                if visited == PLACEHOLDER_MAX_NODES {
                    self.check_focus(window, element)?;
                    return Ok(candidates);
                }
                next = self.read_placeholder_data(deadline, || unsafe {
                    self.walker.GetNextSiblingElement(&node)
                })?;
            }
        }
        self.check_focus(window, element)?;
        Ok(candidates)
    }

    // Only approved nodes can contribute text or be traversed for grandchildren.
    fn read_placeholder_child(
        &self,
        window: Window,
        node: &IUIAutomationElement,
        deadline: Instant,
        candidates: &mut Vec<String>,
    ) -> WinResult<bool> {
        let pid = self.read_placeholder_data(deadline, || unsafe { node.CurrentProcessId() })?;
        if pid != Some(window.pid as i32)
            || self.read_placeholder_data(deadline, || is_password(node))? != Some(false)
        {
            return Ok(false);
        }
        let id = self
            .read_placeholder_data(deadline, || unsafe { node.CurrentAutomationId() })?
            .map_or_else(String::new, |id| id.to_string());
        let class = self
            .read_placeholder_data(deadline, || unsafe { node.CurrentClassName() })?
            .map_or_else(String::new, |class| class.to_string());
        if is_placeholder_identifier(&id, &class) {
            let name = self.read_placeholder_data(deadline, || unsafe { node.CurrentName() })?;
            let pattern = self.read_placeholder_data(deadline, || unsafe {
                node.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            })?;
            let value = if let Some(pattern) = pattern {
                self.read_placeholder_data(deadline, || unsafe { pattern.CurrentValue() })?
            } else {
                None
            };
            candidates.extend(
                name.into_iter()
                    .chain(value)
                    .map(|text| text.to_string())
                    .filter(|text| !text.trim().is_empty()),
            );
        }
        Ok(true)
    }

    fn scope_pattern(
        &self,
        window: Window,
        element: &IUIAutomationElement,
        path: &FocusPath,
        editable: bool,
        deadline: Instant,
    ) -> WinResult<Option<IUIAutomationTextPattern>> {
        if let Some(pattern) = text_pattern(element, deadline)? {
            return Ok(Some(pattern));
        }
        if !editable {
            // The window root is the final node in an approved path.
            // Bounded by MAX_ANCESTORS, `deadline`, and the Document/RootWebArea break below.
            for (ancestor, role) in path
                .ancestors
                .iter()
                .take(path.ancestors.len().saturating_sub(1))
            {
                if Instant::now() >= deadline {
                    return Err(Error::from(UIA_TIMEOUT_HR));
                }
                if unsafe { ancestor.CachedProcessId()? } as u32 != window.pid
                    || is_password_cached(ancestor)?
                {
                    break;
                }
                if let Some(pattern) = text_pattern(ancestor, deadline)? {
                    return Ok(Some(pattern));
                }
                if *role == UIA_DocumentControlTypeId
                    || unsafe { ancestor.CurrentAutomationId()? } == "RootWebArea"
                {
                    break;
                }
            }
        }
        Ok(None)
    }

    fn read_text_scope(
        &self,
        window: Window,
        element: &IUIAutomationElement,
        pattern: &IUIAutomationTextPattern,
        editable: bool,
        deadline: Instant,
    ) -> WinResult<FocusTextScope> {
        let mut scope = FocusTextScope {
            editable,
            ..FocusTextScope::default()
        };
        unsafe {
            if Instant::now() >= deadline {
                return Err(Error::from(UIA_TIMEOUT_HR));
            }
            let ranges = optional_pattern_call_budget(pattern.GetSelection(), deadline)?;
            let mut endpoint = None;
            if let Some(ranges) = ranges {
                for index in 0..ranges.Length()? {
                    if Instant::now() >= deadline {
                        return Err(Error::from(UIA_TIMEOUT_HR));
                    }
                    let range = ranges.GetElement(index)?;
                    let data = optional_pattern_call_budget(
                        range.GetText((MAX_SCOPE_BYTES + 1) as i32),
                        deadline,
                    )?;
                    let Some(data) = data else { continue };
                    if endpoint.is_none() || !data.is_empty() {
                        endpoint = Some(range.clone());
                    }
                    let normalized = normalize_logical_text(&data.to_string());
                    if !normalized.trim().is_empty() {
                        if data.len() <= MAX_SCOPE_BYTES && normalized.len() <= MAX_SCOPE_BYTES {
                            scope.selection = Some(normalized);
                            scope.anchor = selection_bounds(&range, window, deadline)?;
                        }
                        break;
                    }
                }
            }
            if editable && Instant::now() < deadline {
                // TextPattern2 reports the actual caret, including backward selections.
                let mut active = BOOL::default();
                let caret = optional_pattern_call_budget(
                    element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id),
                    deadline,
                )?
                .map(|pattern| {
                    optional_pattern_call_budget(pattern.GetCaretRange(&mut active), deadline)
                })
                .transpose()?
                .flatten();
                if let Some(range) = caret.filter(|_| active.as_bool()).or(endpoint) {
                    scope.current_line = self.read_logical_line(&range, deadline)?;
                }
            }
        }
        Ok(scope)
    }

    fn read_logical_line(
        &self,
        range: &IUIAutomationTextRange,
        deadline: Instant,
    ) -> WinResult<Option<String>> {
        unsafe {
            if Instant::now() >= deadline {
                return Err(Error::from(UIA_TIMEOUT_HR));
            }
            let paragraph = optional_pattern_call_budget(
                (|| {
                    let paragraph = range.Clone()?;
                    paragraph.MoveEndpointByRange(
                        TextPatternRangeEndpoint_Start,
                        range,
                        TextPatternRangeEndpoint_End,
                    )?;
                    paragraph.ExpandToEnclosingUnit(TextUnit_Paragraph)?;
                    Ok(paragraph)
                })(),
                deadline,
            )?;
            let Some(paragraph) = paragraph else {
                return Ok(None);
            };
            let data = optional_pattern_call_budget(
                paragraph.GetText((MAX_SCOPE_BYTES + 1) as i32),
                deadline,
            )?;
            let Some(data) = data else { return Ok(None) };
            let Some(text) = bounded_logical_line(&data.to_string(), data.len()) else {
                return Ok(None);
            };
            if !text.contains('\n') {
                return Ok(Some(text));
            }
            // A provider may expose a paragraph that spans several hard lines.
            paragraph.MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                range,
                TextPatternRangeEndpoint_End,
            )?;
            let prefix = optional_pattern_call_budget(
                paragraph.GetText((MAX_SCOPE_BYTES + 1) as i32),
                deadline,
            )?;
            Ok(prefix
                .filter(|data| data.len() <= MAX_SCOPE_BYTES)
                .and_then(|data| {
                    logical_line_at(&text, &normalize_logical_text(&data.to_string()))
                }))
        }
    }

    fn focus_path(
        &self,
        window: Window,
        element: &IUIAutomationElement,
        deadline: Instant,
    ) -> WinResult<FocusPath> {
        focus_path_with(
            &self.client,
            &self.walker,
            &self.ancestor_cache,
            window,
            element,
            deadline,
            MAX_ANCESTORS,
        )
    }
}

fn focus_path_with(
    client: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    ancestor_cache: &IUIAutomationCacheRequest,
    window: Window,
    element: &IUIAutomationElement,
    deadline: Instant,
    max_ancestors: usize,
) -> WinResult<FocusPath> {
    unsafe {
        let root = client.ElementFromHandle(window.hwnd)?;
        let control_type = element.CachedControlType()?;
        let initial_in_window = element
            .CachedNativeWindowHandle()
            .is_ok_and(|h| h == window.hwnd)
            && client.CompareElements(element, &root)?.as_bool();
        let mut path = FocusPath {
            control_type,
            ancestors: Vec::new(),
            in_window: initial_in_window,
            in_collection: collection_role(control_type),
            is_password: false,
        };
        let mut current = element.clone();
        while !path.in_window && path.ancestors.len() < max_ancestors {
            if Instant::now() >= deadline {
                return Err(Error::from(UIA_TIMEOUT_HR));
            }
            let parent = walker.GetParentElementBuildCache(&current, ancestor_cache)?;
            let role = parent.CachedControlType()?;
            path.in_collection |= collection_role(role);
            if is_password_cached(&parent)? {
                path.is_password = true;
                return Ok(path);
            }
            path.in_window = parent
                .CachedNativeWindowHandle()
                .is_ok_and(|h| h == window.hwnd)
                && client.CompareElements(&parent, &root)?.as_bool();
            path.ancestors.push((parent.clone(), role));
            current = parent;
        }
        Ok(path)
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

fn still_focused(
    client: &IUIAutomation,
    window: Window,
    element: &IUIAutomationElement,
) -> WinResult<Result<(), Access>> {
    if !window.is_foreground() {
        return Ok(Err(Access::Unavailable));
    }
    let has_focus = unsafe { element.CurrentHasKeyboardFocus()? }.as_bool();
    let still_active = has_focus
        || optional_pattern_call(unsafe { client.GetFocusedElement() })?
            .and_then(|current| {
                optional_pattern_call(unsafe { client.CompareElements(&current, element) })
                    .ok()
                    .flatten()
            })
            .is_some_and(|same| same.as_bool());
    if !still_active {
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

fn optional_pattern_call_budget<T>(
    result: WinResult<T>,
    deadline: Instant,
) -> WinResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.code() == E_ACCESSDENIED || is_uia_stall_error(&error) => Err(error),
        Err(_) if Instant::now() >= deadline => Err(Error::from(UIA_TIMEOUT_HR)),
        Err(_) => Ok(None),
    }
}

fn optional_pattern_call<T>(result: WinResult<T>) -> WinResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.code() == E_ACCESSDENIED => Err(error),
        Err(_) => Ok(None),
    }
}

fn text_pattern(
    element: &IUIAutomationElement,
    deadline: Instant,
) -> WinResult<Option<IUIAutomationTextPattern>> {
    optional_pattern_call_budget(
        unsafe { element.GetCurrentPatternAs(UIA_TextPatternId) },
        deadline,
    )
}

fn normalize_logical_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn variant_string(value: &VARIANT) -> Option<String> {
    let value = unsafe { &value.Anonymous.Anonymous };
    (value.vt == VT_BSTR).then(|| unsafe { value.Anonymous.bstrVal.to_string() })
}

fn parse_aria_placeholders(aria_properties: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut collect = |property: &str| {
        if let Some((key, value)) = property.split_once('=')
            && matches!(key.trim(), "placeholder" | "aria-placeholder")
            && !value.trim().is_empty()
        {
            candidates.push(value.to_owned());
        }
    };
    let mut property = String::new();
    let mut chars = aria_properties.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ';' => {
                collect(&property);
                property.clear();
            }
            '\\' => property.push(
                chars
                    .next_if(|next| matches!(next, ';' | '\\'))
                    .unwrap_or(ch),
            ),
            _ => property.push(ch),
        }
    }
    collect(&property);
    candidates
}

fn is_placeholder_text(text: &str, candidates: &[String]) -> bool {
    if candidates.is_empty() || text.trim().is_empty() {
        return false;
    }
    let normalized = normalize_logical_text(text);
    candidates
        .iter()
        .any(|candidate| normalize_logical_text(candidate).trim() == normalized.trim())
}

fn is_placeholder_identifier(automation_id: &str, class_name: &str) -> bool {
    [automation_id, class_name].into_iter().any(|identifier| {
        let identifier = identifier.to_ascii_lowercase();
        ["placeholder", "watermark", "cue"]
            .iter()
            .any(|marker| identifier.contains(marker))
    })
}

fn track_focus_name(
    previous: Option<(&str, bool)>,
    current_name: Option<String>,
) -> (String, bool, Option<String>) {
    let (initial_name, name_mirrors_value) = match previous {
        Some((initial, mirrors)) => (
            initial.to_owned(),
            mirrors || current_name.as_deref().is_some_and(|name| name != initial),
        ),
        None => (current_name.clone().unwrap_or_default(), false),
    };
    let candidate = current_name.filter(|name| !name_mirrors_value && !name.trim().is_empty());
    (initial_name, name_mirrors_value, candidate)
}

fn clear_placeholder_text(
    text: &mut Option<String>,
    scope: Option<&mut FocusTextScope>,
    empty_value: bool,
    candidates: &[String],
) {
    let matches = |text: &str| is_placeholder_text(text, candidates);
    let full_placeholder = text.as_deref().is_some_and(matches);
    if full_placeholder {
        *text = Some(String::new());
    }
    let Some(scope) = scope else { return };
    // TextPattern can expose overlays even when the writable ValuePattern is empty.
    if empty_value || full_placeholder {
        *scope = FocusTextScope {
            editable: scope.editable,
            ..FocusTextScope::default()
        };
    } else {
        if scope.current_line.as_deref().is_some_and(matches) {
            scope.current_line = None;
        }
        if scope.selection.as_deref().is_some_and(matches) {
            scope.selection = None;
            scope.anchor = None;
        }
    }
}

fn bounded_logical_line(text: &str, units: usize) -> Option<String> {
    if units > MAX_SCOPE_BYTES && !text.ends_with(['\n', '\r']) {
        return None;
    }
    let normalized = normalize_logical_text(text);
    let line = normalized.trim_end_matches('\n');
    (line.len() <= MAX_SCOPE_BYTES).then(|| line.to_owned())
}

fn logical_line_at(text: &str, prefix: &str) -> Option<String> {
    let line_index = prefix.bytes().filter(|&byte| byte == b'\n').count();
    text.split('\n').nth(line_index).map(str::to_owned)
}

fn extract_logical_fallback_line(text: &str) -> Option<String> {
    let normalized = normalize_logical_text(text);
    let line = if normalized.contains('\n') {
        normalized
            .rsplit('\n')
            .find(|line| !line.trim().is_empty())?
    } else {
        &normalized
    };
    (line.len() <= MAX_SCOPE_BYTES).then(|| line.to_owned())
}

struct SelectionBounds(*mut SAFEARRAY);

impl Drop for SelectionBounds {
    fn drop(&mut self) {
        let _ = unsafe { SafeArrayDestroy(self.0) };
    }
}

fn selection_bounds(
    range: &IUIAutomationTextRange,
    window: Window,
    deadline: Instant,
) -> WinResult<Option<[i32; 4]>> {
    unsafe {
        let mut bounds = RECT::default();
        if GetWindowRect(window.hwnd, &mut bounds).is_err() {
            return Ok(None);
        }
        let Some(raw) = optional_pattern_call_budget(range.GetBoundingRectangles(), deadline)?
        else {
            return Ok(None);
        };
        if raw.is_null() {
            return Ok(None);
        }
        let array = SelectionBounds(raw);
        if SafeArrayGetDim(array.0) != 1 || SafeArrayGetVartype(array.0)? != VT_R8 {
            return Ok(None);
        }
        let low = SafeArrayGetLBound(array.0, 1)?;
        let Some(high) = SafeArrayGetUBound(array.0, 1)?.checked_sub(3) else {
            return Ok(None);
        };
        for index in (low..=high).step_by(4) {
            let mut values = [0.0_f64; 4];
            for (index, value) in (index..=index + 3).zip(&mut values) {
                SafeArrayGetElement(array.0, &index, (value as *mut f64).cast())?;
            }
            let [x, y, w, h] = values;
            let corners = [x.floor(), y.floor(), (x + w).ceil(), (y + h).ceil()];
            if w > 0.0
                && h > 0.0
                && corners
                    .iter()
                    .all(|v| (i32::MIN as f64..=i32::MAX as f64).contains(v))
            {
                let [l, t, r, b] = corners.map(|v| v as i32);
                if l.max(bounds.left) < r.min(bounds.right)
                    && t.max(bounds.top) < b.min(bounds.bottom)
                {
                    return Ok(Some([l, t, r, b]));
                }
            }
        }
        Ok(None)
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
    fn aria_placeholders_support_escaped_separators_and_ignore_unrelated_values() {
        assert_eq!(
            parse_aria_placeholders(
                r"placeholder=Type a message;multiline=true;aria-placeholder=Insert\; or edit=here;placeholder= ;aria-placeholder=;label=Ignore;invalid"
            ),
            ["Type a message", "Insert; or edit=here"]
        );
        assert_eq!(
            parse_aria_placeholders(r"placeholder=Path C:\\;aria-placeholder=Use \; here"),
            [r"Path C:\", "Use ; here"]
        );
    }

    #[test]
    fn placeholder_text_requires_a_complete_case_sensitive_match() {
        let candidates = vec![
            " \tType a message\r\n or insert a block\r with a shortcut ".into(),
            " ".into(),
        ];
        assert!(is_placeholder_text(
            "\nType a message\n or insert a block\n with a shortcut \t",
            &candidates
        ));
        assert!(!is_placeholder_text(
            "I saw: Type a message\n or insert a block\n with a shortcut today",
            &candidates
        ));
        assert!(!is_placeholder_text(
            "type a message\n or insert a block\n with a shortcut",
            &candidates
        ));
        assert!(!is_placeholder_text("\r\n\t", &candidates));
    }

    #[test]
    fn placeholder_identifiers_match_automation_ids_and_classes() {
        assert!(is_placeholder_identifier(
            "",
            "PlaceholderTextContentPresenter"
        ));
        assert!(is_placeholder_identifier("editor-placeholder", ""));
        assert!(is_placeholder_identifier("", "WatermarkText"));
        assert!(is_placeholder_identifier("input-CUE-banner", ""));
        assert!(!is_placeholder_identifier("chat-editor", "TextBox"));
    }

    #[test]
    fn stable_name_is_a_candidate_until_it_changes_for_the_focused_control() {
        let (initial, mirrors, candidate) = track_focus_name(None, Some("Type here".into()));
        assert_eq!(candidate.as_deref(), Some("Type here"));
        let (_, mirrors, candidate) =
            track_focus_name(Some((&initial, mirrors)), Some("Type here".into()));
        assert_eq!(candidate.as_deref(), Some("Type here"));
        let (_, mirrors, candidate) =
            track_focus_name(Some((&initial, mirrors)), Some("Real input".into()));
        assert!(mirrors);
        assert_eq!(candidate, None);
        let (_, mirrors, candidate) =
            track_focus_name(Some((&initial, mirrors)), Some("Type here".into()));
        assert!(mirrors);
        assert_eq!(candidate, None);
        let (_, mirrors, candidate) = track_focus_name(Some(("", false)), Some("Input".into()));
        assert!(mirrors);
        assert_eq!(candidate, None);
    }

    #[test]
    fn clearing_a_full_placeholder_preserves_an_empty_editable_sample() {
        let mut text = Some("\r\nType here".into());
        let mut scope = FocusTextScope {
            editable: true,
            multiline: true,
            selection: Some("Type".into()),
            current_line: Some("Type here".into()),
            anchor: Some([1, 2, 3, 4]),
        };
        clear_placeholder_text(&mut text, Some(&mut scope), false, &["Type here".into()]);
        assert_eq!(text.as_deref(), Some(""));
        assert_eq!(
            scope,
            FocusTextScope {
                editable: true,
                ..FocusTextScope::default()
            }
        );
    }

    #[test]
    fn empty_value_discards_text_pattern_overlays_without_a_candidate() {
        let mut text = Some(" \r\n".into());
        let mut scope = FocusTextScope {
            editable: true,
            multiline: true,
            selection: Some("Overlay".into()),
            current_line: Some("Overlay".into()),
            anchor: Some([1, 2, 3, 4]),
        };
        clear_placeholder_text(&mut text, Some(&mut scope), true, &[]);
        assert_eq!(text.as_deref(), Some(" \r\n"));
        assert_eq!(
            scope,
            FocusTextScope {
                editable: true,
                ..FocusTextScope::default()
            }
        );
    }

    #[test]
    fn clearing_a_block_placeholder_keeps_the_document_and_real_selection() {
        let mut text = Some("First paragraph\nSecond paragraph".into());
        let mut scope = FocusTextScope {
            editable: true,
            multiline: true,
            selection: Some("First paragraph".into()),
            current_line: Some("Insert a block".into()),
            anchor: Some([1, 2, 3, 4]),
        };
        let candidates = ["Insert a block".into()];
        clear_placeholder_text(&mut text, Some(&mut scope), false, &candidates);
        assert_eq!(text.as_deref(), Some("First paragraph\nSecond paragraph"));
        assert!(scope.multiline);
        assert_eq!(scope.current_line, None);
        assert_eq!(scope.selection.as_deref(), Some("First paragraph"));
        assert_eq!(scope.anchor, Some([1, 2, 3, 4]));

        scope.current_line = Some("Second paragraph".into());
        scope.selection = Some("Insert a block".into());
        clear_placeholder_text(&mut text, Some(&mut scope), false, &candidates);
        assert_eq!(scope.current_line.as_deref(), Some("Second paragraph"));
        assert_eq!(scope.selection, None);
        assert_eq!(scope.anchor, None);
    }

    #[test]
    fn logical_paragraph_normalizes_hard_breaks_and_uses_the_caret_line() {
        let original = "first\r\nsecond\rthird\n";
        assert_eq!(normalize_logical_text(original), "first\nsecond\nthird\n");
        let paragraph = bounded_logical_line(original, original.len()).unwrap();
        assert_eq!(
            logical_line_at(&paragraph, "first\nsec").as_deref(),
            Some("second")
        );
        assert_eq!(
            logical_line_at(&paragraph, "first\nsecond\n").as_deref(),
            Some("third")
        );
        assert_eq!(
            bounded_logical_line("  spaced  \r\n", 12).as_deref(),
            Some("  spaced  ")
        );
    }

    #[test]
    fn value_pattern_fallback_uses_the_last_nonblank_hard_line() {
        assert_eq!(
            extract_logical_fallback_line("single").as_deref(),
            Some("single")
        );
        assert_eq!(
            extract_logical_fallback_line("first\r\nsecond\rthird\n \r\n").as_deref(),
            Some("third")
        );
        assert_eq!(extract_logical_fallback_line("\r\n \n"), None);
        assert_eq!(
            extract_logical_fallback_line("first\n  kept  \n").as_deref(),
            Some("  kept  ")
        );
    }

    #[test]
    fn scope_byte_limit_rejects_truncated_or_oversized_lines() {
        let at_limit = format!("{}a", "界".repeat(1365));
        let too_large = format!("{at_limit}a");
        assert_eq!(at_limit.len(), 4096);
        assert_eq!(
            extract_logical_fallback_line(&at_limit).as_deref(),
            Some(at_limit.as_str())
        );
        assert_eq!(
            extract_logical_fallback_line(&format!("first\n{too_large}\r\n")),
            None
        );
        assert_eq!(
            bounded_logical_line(&at_limit, at_limit.encode_utf16().count()),
            Some(at_limit)
        );
        assert_eq!(
            bounded_logical_line(&too_large, too_large.encode_utf16().count()),
            None
        );
        assert_eq!(bounded_logical_line(&"a".repeat(4097), 4097), None);
        assert_eq!(
            bounded_logical_line(&format!("{}\n", "a".repeat(4096)), 4097),
            Some("a".repeat(4096))
        );
    }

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
    }

    #[test]
    fn peer_cache_refreshes_on_focus_change_draft_start_and_clear() {
        assert!(should_refresh_peer(None, false));
        assert!(should_refresh_peer(None, true));
        assert!(should_refresh_peer(Some(false), true));
        assert!(should_refresh_peer(Some(true), false));
        assert!(!should_refresh_peer(Some(false), false));
        assert!(!should_refresh_peer(Some(true), true));
    }

    #[test]
    fn zero_width_empty_value_discards_scope_overlays() {
        let mut text = Some("\u{200b}\u{feff} \r\n".to_owned());
        let empty_value = text
            .as_ref()
            .is_some_and(|text| !text.chars().any(is_meaningful));
        assert!(empty_value);
        let mut scope = FocusTextScope {
            editable: true,
            multiline: true,
            selection: Some("Overlay".into()),
            current_line: Some("Overlay".into()),
            anchor: Some([1, 2, 3, 4]),
        };
        clear_placeholder_text(&mut text, Some(&mut scope), empty_value, &[]);
        assert_eq!(
            scope,
            FocusTextScope {
                editable: true,
                ..FocusTextScope::default()
            }
        );
    }

    #[test]
    fn uia_init_error_formats_stage_and_retry_classification() {
        let err = UiaInitError {
            stage: "CoCreateInstance(CUIAutomation8)",
            source: Error::from(E_FAIL),
        };
        let rendered = err.to_string();
        assert!(rendered.contains("CoCreateInstance(CUIAutomation8)"));
        assert!(rendered.contains("0x80004005"));
        assert!(is_retryable_uia_init_error(err.source_error()));
        assert!(is_retryable_uia_init_error(&Error::from(
            RPC_E_CALL_REJECTED
        )));
        assert!(is_retryable_uia_init_error(&Error::from(
            RPC_E_SERVERCALL_RETRYLATER
        )));
        assert!(is_retryable_uia_init_error(&Error::from(
            CO_E_SERVER_EXEC_FAILURE
        )));
        assert!(!is_retryable_uia_init_error(&Error::from(E_ACCESSDENIED)));
    }

    #[test]
    fn concurrent_uia_automation_init_succeeds() {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                thread::spawn(move || {
                    let apartment = Apartment::enter().expect("enter MTA");
                    barrier.wait();
                    let (client, walker) =
                        create_automation_with_walker(150).expect("init UIA and walker");
                    drop(walker);
                    drop(client);
                    drop(apartment);
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("UIA init thread panicked");
        }
    }

    #[test]
    fn windows_sensor_starts_and_drops_cleanly() {
        let adapters = Adapters::built_in().expect("load built-in adapters");
        let sensor =
            WindowsSensor::start(SensorMode::Live, adapters).expect("start WindowsSensor cleanly");
        drop(sensor);
    }

    #[test]
    fn window_uia_health_backs_off_skips_heavy_and_resets_on_fast_success() {
        let t0 = Instant::now();
        let mut health = WindowUiaHealth::default();
        assert!(!health.in_backoff(t0));
        assert!(!health.skip_heavy(t0));

        health.record_stall(t0);
        assert!(health.in_backoff(t0 + Duration::from_millis(200)));
        assert!(!health.in_backoff(t0 + Duration::from_millis(450)));
        assert!(health.skip_heavy(t0 + Duration::from_secs(10)));

        health.record_stall(t0 + Duration::from_secs(1));
        assert!(health.in_backoff(t0 + Duration::from_millis(1_500)));

        health.record_fast_success();
        assert!(!health.in_backoff(t0 + Duration::from_millis(1_500)));
        // Heavy skip stays active until cooldown expires so stalling apps stay fast.
        assert!(health.skip_heavy(t0 + Duration::from_secs(10)));
        assert!(!health.skip_heavy(t0 + Duration::from_secs(35)));
    }

    #[test]
    fn uia_pause_gate_scopes_by_window_expires_and_clears() {
        let gate = UiaPauseGate::default();
        let t0 = Instant::now();
        assert!(!gate.is_paused_for((1, 2), t0));

        gate.set_composing_at((1, 2), true, t0);
        assert!(gate.is_paused_for((1, 2), t0 + Duration::from_secs(1)));
        // Different foreground window is never paused so switching to sensitive apps stays guarded.
        assert!(!gate.is_paused_for((9, 9), t0 + Duration::from_secs(1)));

        // Clearing a non-matching window leaves the active pause intact.
        gate.set_composing_at((9, 9), false, t0 + Duration::from_secs(2));
        assert!(gate.is_paused_for((1, 2), t0 + Duration::from_secs(2)));

        // Safety TTL prevents a dropped composing=0 event from wedging UIA forever.
        assert!(!gate.is_paused_for((1, 2), t0 + COMPOSING_PAUSE_MAX_TTL));

        // Explicit clear_if_not releases pause on window switch.
        gate.set_composing_at((1, 2), true, t0);
        gate.clear_if_not((1, 2));
        assert!(gate.is_paused_for((1, 2), t0 + Duration::from_secs(1)));
        gate.clear_if_not((3, 4));
        assert!(!gate.is_paused_for((1, 2), t0 + Duration::from_secs(1)));
    }

    #[test]
    fn uia_error_classifiers_distinguish_stall_and_gone_errors() {
        assert!(is_uia_stall_error(&Error::from(UIA_TIMEOUT_HR)));
        assert!(is_uia_stall_error(&Error::from(UIA_ERROR_TIMEOUT)));
        assert!(is_uia_stall_error(&Error::from(RPC_E_CALL_REJECTED)));
        assert!(is_uia_stall_error(&Error::from(
            RPC_E_SERVERCALL_RETRYLATER
        )));
        assert!(!is_uia_stall_error(&Error::from(E_ACCESSDENIED)));
        assert!(!is_uia_stall_error(&Error::from(UIA_GONE_HR)));

        assert!(is_element_gone_error(&Error::from(UIA_GONE_HR)));
        assert!(!is_element_gone_error(&Error::from(UIA_TIMEOUT_HR)));
        assert!(!is_element_gone_error(&Error::from(E_FAIL)));
    }
}
