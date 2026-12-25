use std::{
    collections::HashMap,
    mem::size_of,
    ptr,
    sync::{Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            ERROR_SUCCESS, GetLastError, GlobalFree, HANDLE, HGLOBAL, HWND, SetLastError,
        },
        Graphics::Gdi::{DeleteEnhMetaFile, DeleteObject, HENHMETAFILE, HGDIOBJ},
        System::{DataExchange::*, Memory::*, Ole::*},
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::GetForegroundWindow},
    },
    core::{Error, PCWSTR, w},
};

use crate::{
    inject::{ClipboardBackend, InjectError},
    win_anchor::FocusTarget,
};

/// Default delay before restoring the previous clipboard contents after sending `Ctrl+V`.
/// Gives Chromium/Electron/WeChat targets plenty of time to consume the staged paste.
pub const DEFAULT_RESTORE_DELAY: Duration = Duration::from_millis(500);

const PRIVACY_MARKERS: [PCWSTR; 3] = [
    w!("ExcludeClipboardContentFromMonitorProcessing"),
    w!("CanIncludeInClipboardHistory"),
    w!("CanUploadToCloudClipboard"),
];

pub(crate) struct PasteTarget {
    pub original: FocusTarget,
    pub panel: HWND,
}

pub(crate) struct Clipboard {
    owner: HWND,
    staged: bool,
    restoring: bool,
    paste_attempted: bool,
}

impl Clipboard {
    pub fn new(owner: HWND) -> Self {
        Self {
            owner,
            staged: false,
            restoring: false,
            paste_attempted: false,
        }
    }

    fn still_staged(&self) -> bool {
        // Windows may synthesize text formats on read. A new writer changes ownership,
        // while automatic format synthesis can change the sequence without a new owner.
        self.staged && is_clipboard_owner(self.owner)
    }
}

pub(crate) struct Snapshot {
    sequence: u32,
    formats: Vec<Data>,
}

impl ClipboardBackend for Clipboard {
    type Snapshot = Snapshot;
    type Target = PasteTarget;

    fn snapshot(&mut self) -> Result<Snapshot, InjectError> {
        self.paste_attempted = false;
        let pending = scheduler().take_pending(self.owner);
        let _clipboard = OpenClipboardGuard::open(self.owner, Duration::from_millis(80))?;
        let formats = match pending {
            Some(prev) if is_clipboard_owner(self.owner) => prev,
            _ => snapshot_open_clipboard()?,
        };
        // Reading a delayed format can advance the sequence number.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        Ok(Snapshot { sequence, formats })
    }

    fn stage(&mut self, snapshot: &Snapshot, text: &str) -> Result<(), InjectError> {
        let mut staged = prepare_staged_text(text)?;
        let _clipboard = OpenClipboardGuard::open(self.owner, Duration::from_millis(80))?;
        if unsafe { GetClipboardSequenceNumber() } != snapshot.sequence {
            return Err(InjectError("Clipboard changed before paste".into()));
        }
        unsafe { EmptyClipboard() }.map_err(|err| win_error("EmptyClipboard", err))?;
        // Track even a failed write after EmptyClipboard so the original data can be restored.
        self.staged = true;
        transfer_all(&mut staged)
    }

    fn focus(&mut self, target: &PasteTarget) -> Result<(), InjectError> {
        target
            .original
            .restore_from(target.panel)
            .then_some(())
            .ok_or_else(|| {
                InjectError(
                    "The original foreground window or focused control could not be restored"
                        .into(),
                )
            })
    }

    fn send_paste(&mut self, target: &PasteTarget) -> Result<(), InjectError> {
        let deadline = Instant::now() + Duration::from_millis(300);
        while [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
            .into_iter()
            .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
        {
            if Instant::now() >= deadline {
                return Err(InjectError("A modifier key is still pressed".into()));
            }
            thread::sleep(Duration::from_millis(8));
        }
        if !self.still_staged() {
            return Err(InjectError("Clipboard changed before paste".into()));
        }
        if !target.original.has_focus()
            || unsafe { GetForegroundWindow() } != target.original.window
        {
            return Err(InjectError(
                "The original window lost focus before paste".into(),
            ));
        }
        let input = [
            key(VK_CONTROL, false),
            key(VK_V, false),
            key(VK_V, true),
            key(VK_CONTROL, true),
        ];
        self.paste_attempted = true;
        let sent = unsafe { SendInput(&input, size_of::<INPUT>() as i32) } as usize;
        if sent == input.len() {
            return Ok(());
        }
        if sent > 0 {
            // Release only keys the partial batch may have left down.
            let released = if sent == 2 { &input[2..] } else { &input[3..] };
            unsafe { SendInput(released, size_of::<INPUT>() as i32) };
        }
        Err(InjectError(format!(
            "SendInput delivered {sent}/{} events (the target may be elevated)",
            input.len()
        )))
    }

    fn wait_for_paste(&mut self) {
        // Restore is deferred asynchronously (DEFAULT_RESTORE_DELAY) so we do not block the UI thread.
    }

    fn restore(&mut self, snapshot: &mut Snapshot) -> Result<(), InjectError> {
        if !self.staged {
            self.paste_attempted = false;
            return Ok(());
        }
        if self.paste_attempted && !self.restoring {
            let formats = std::mem::take(&mut snapshot.formats);
            self.staged = false;
            self.paste_attempted = false;
            scheduler().schedule(self.owner, formats, DEFAULT_RESTORE_DELAY);
            return Ok(());
        }
        let _clipboard = OpenClipboardGuard::open(self.owner, Duration::from_millis(80))?;
        if !self.still_staged() {
            self.staged = false;
            self.restoring = false;
            self.paste_attempted = false;
            return Ok(());
        }
        if !self.restoring {
            unsafe { EmptyClipboard() }
                .map_err(|err| win_error("EmptyClipboard for restore", err))?;
            self.restoring = true;
        }
        for data in snapshot
            .formats
            .iter_mut()
            .filter(|data| !data.handle.is_invalid())
        {
            data.transfer()?;
        }
        self.staged = false;
        self.restoring = false;
        self.paste_attempted = false;
        Ok(())
    }
}

/// RAII guard for `OpenClipboard` / `CloseClipboard`.
pub struct OpenClipboardGuard {
    _private: (),
}

impl OpenClipboardGuard {
    pub fn open(owner: HWND, timeout: Duration) -> Result<Self, InjectError> {
        let hwnd = (!owner.is_invalid()).then_some(owner);
        let deadline = Instant::now() + timeout;
        loop {
            match unsafe { OpenClipboard(hwnd) } {
                Ok(()) => return Ok(Self { _private: () }),
                Err(err) if Instant::now() >= deadline => {
                    return Err(win_error("OpenClipboard", err));
                }
                Err(_) => thread::sleep(Duration::from_millis(8)),
            }
        }
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// Permanently writes UTF-16 text to the clipboard (e.g. an explicit user Copy action).
/// Cancels any pending delayed restore for `owner` so it cannot overwrite the copied text.
/// `before_commit` runs while the clipboard is open, right before `EmptyClipboard`.
pub fn copy_unicode_text(
    owner: HWND,
    text: &str,
    timeout: Duration,
    before_commit: impl FnOnce() -> Result<(), InjectError>,
) -> Result<(), InjectError> {
    let mut data = Data::unicode(text)?;
    scheduler().cancel(owner);
    let _open = OpenClipboardGuard::open(owner, timeout)?;
    before_commit()?;
    unsafe { EmptyClipboard() }.map_err(|err| win_error("EmptyClipboard", err))?;
    data.transfer()
}

/// Reusable temporary clipboard swap helper for `Ctrl+V` paste workflows.
///
/// Snapshots all replayable formats (gracefully skipping non-replayable OLE/private/0-byte
/// formats), stages UTF-16 text with Windows privacy markers
/// (`ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory`,
/// `CanUploadToCloudClipboard`), and supports immediate or delayed (`restore_delayed`)
/// owner-checked (`GetClipboardOwner()`) async restore.
pub struct ClipboardSwap {
    owner: HWND,
    saved: Vec<Data>,
    staged: bool,
    restore_started: bool,
}

impl ClipboardSwap {
    pub fn new(owner: HWND) -> Self {
        Self {
            owner,
            saved: Vec::new(),
            staged: false,
            restore_started: false,
        }
    }

    /// Returns true while temporary text is staged and `owner` still owns the clipboard.
    pub fn owns(&self) -> bool {
        self.staged && is_clipboard_owner(self.owner)
    }

    /// Atomically snapshots the clipboard (or inherits an un-restored snapshot from a
    /// recent delayed restore owned by the same `owner`) and stages `text` with privacy markers.
    pub fn stage(&mut self, text: &str) -> Result<(), InjectError> {
        let mut staged = prepare_staged_text(text)?;
        let pending = scheduler().take_pending(self.owner);
        let _open = OpenClipboardGuard::open(self.owner, Duration::from_millis(100))?;
        self.saved = match pending {
            Some(prev) if is_clipboard_owner(self.owner) => prev,
            _ => snapshot_open_clipboard()?,
        };
        self.restore_started = false;
        unsafe { EmptyClipboard() }.map_err(|err| win_error("EmptyClipboard", err))?;
        self.staged = true;
        transfer_all(&mut staged)
    }

    /// Synchronously restores the snapshot now (if still owned by `owner`).
    /// Use when paste did not happen (e.g. validation or focus failed).
    pub fn restore_now(&mut self) -> Result<(), InjectError> {
        if !self.staged {
            return Ok(());
        }
        let result = restore_if_owned(
            self.owner,
            &mut self.saved,
            &mut self.restore_started,
            Duration::from_secs(1),
        );
        if result.is_ok() {
            self.staged = false;
            self.restore_started = false;
        }
        result
    }

    /// Schedules an asynchronous delayed restore after `delay` (typically `DEFAULT_RESTORE_DELAY`).
    /// Before restoring, the background worker checks `GetClipboardOwner() == Some(owner)` so
    /// any concurrent copy by the user or another app is never clobbered.
    pub fn restore_delayed(mut self, delay: Duration) {
        if !self.staged {
            return;
        }
        let formats = std::mem::take(&mut self.saved);
        self.staged = false;
        self.restore_started = false;
        scheduler().schedule(self.owner, formats, delay);
    }
}

impl Drop for ClipboardSwap {
    fn drop(&mut self) {
        if self.staged {
            let _ = self.restore_now();
        }
    }
}

/// Immediately flushes any pending delayed clipboard restore for `owner`.
/// Call before destroying `owner` on shutdown so temporary staged text is not left behind.
pub fn flush_pending_restore(owner: HWND) {
    scheduler().flush(owner);
}

fn is_clipboard_owner(owner: HWND) -> bool {
    !owner.is_invalid() && unsafe { GetClipboardOwner() }.ok() == Some(owner)
}

fn prepare_staged_text(text: &str) -> Result<Vec<Data>, InjectError> {
    let mut items = Vec::with_capacity(1 + PRIVACY_MARKERS.len());
    items.push(Data::unicode(text)?);
    for marker in PRIVACY_MARKERS {
        items.push(Data::zero_u32(marker)?);
    }
    Ok(items)
}

fn transfer_all(items: &mut [Data]) -> Result<(), InjectError> {
    for item in items {
        item.transfer()?;
    }
    Ok(())
}

fn snapshot_open_clipboard() -> Result<Vec<Data>, InjectError> {
    let mut formats = Vec::new();
    let mut format = 0;
    loop {
        unsafe { SetLastError(ERROR_SUCCESS) };
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            if unsafe { GetLastError() } != ERROR_SUCCESS {
                return Err(win_error("EnumClipboardFormats", Error::from_thread()));
            }
            break;
        }
        if let Some(data) = Data::snapshot(format)? {
            formats.push(data);
        }
    }
    Ok(formats)
}

fn restore_if_owned(
    owner: HWND,
    formats: &mut Vec<Data>,
    restore_started: &mut bool,
    retry_budget: Duration,
) -> Result<(), InjectError> {
    let deadline = Instant::now() + retry_budget;
    loop {
        if !is_clipboard_owner(owner) {
            formats.clear();
            return Ok(());
        }
        match OpenClipboardGuard::open(owner, Duration::from_millis(80)) {
            Ok(_guard) => {
                if !is_clipboard_owner(owner) {
                    formats.clear();
                    return Ok(());
                }
                if !*restore_started {
                    if let Err(err) = unsafe { EmptyClipboard() } {
                        if Instant::now() >= deadline {
                            return Err(win_error("EmptyClipboard for restore", err));
                        }
                        drop(_guard);
                        thread::sleep(Duration::from_millis(12));
                        continue;
                    }
                    *restore_started = true;
                }
                let mut last_err = None;
                for data in formats.iter_mut().filter(|d| !d.handle.is_invalid()) {
                    if let Err(err) = data.transfer() {
                        last_err = Some(err);
                    }
                }
                if let Some(err) = last_err {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                    drop(_guard);
                    thread::sleep(Duration::from_millis(12));
                    continue;
                }
                formats.clear();
                return Ok(());
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
                thread::sleep(Duration::from_millis(12));
            }
        }
    }
}

struct PendingRestore {
    snapshot: Vec<Data>,
    due: Instant,
}

#[derive(Default)]
struct SchedulerState {
    pending: HashMap<usize, PendingRestore>,
    restoring_owner: Option<usize>,
}

struct RestoreScheduler {
    state: Mutex<SchedulerState>,
    wake: Condvar,
    worker_active: bool,
}

static SCHEDULER: OnceLock<RestoreScheduler> = OnceLock::new();

fn scheduler() -> &'static RestoreScheduler {
    SCHEDULER.get_or_init(|| {
        let worker_active = thread::Builder::new()
            .name("clipboard-restore".into())
            .spawn(restore_worker)
            .is_ok();
        RestoreScheduler {
            state: Mutex::new(SchedulerState::default()),
            wake: Condvar::new(),
            worker_active,
        }
    })
}

impl RestoreScheduler {
    fn take_pending(&self, owner: HWND) -> Option<Vec<Data>> {
        let key = owner.0 as usize;
        let mut state = self.state.lock().unwrap();
        while state.restoring_owner == Some(key) {
            state = self.wake.wait(state).unwrap();
        }
        state.pending.remove(&key).map(|entry| entry.snapshot)
    }

    fn cancel(&self, owner: HWND) {
        let _ = self.take_pending(owner);
    }

    fn schedule(&self, owner: HWND, mut snapshot: Vec<Data>, delay: Duration) {
        if !self.worker_active {
            thread::sleep(delay);
            let mut started = false;
            let _ = restore_if_owned(
                owner,
                &mut snapshot,
                &mut started,
                Duration::from_millis(500),
            );
            return;
        }
        let key = owner.0 as usize;
        let mut state = self.state.lock().unwrap();
        state.pending.insert(
            key,
            PendingRestore {
                snapshot,
                due: Instant::now() + delay,
            },
        );
        self.wake.notify_all();
    }

    fn flush(&self, owner: HWND) {
        let key = owner.0 as usize;
        let mut entry = {
            let mut state = self.state.lock().unwrap();
            while state.restoring_owner == Some(key) {
                state = self.wake.wait(state).unwrap();
            }
            let Some(entry) = state.pending.remove(&key) else {
                return;
            };
            state.restoring_owner = Some(key);
            entry
        };
        let mut started = false;
        let _ = restore_if_owned(
            owner,
            &mut entry.snapshot,
            &mut started,
            Duration::from_secs(1),
        );
        let mut state = self.state.lock().unwrap();
        state.restoring_owner = None;
        self.wake.notify_all();
    }
}

fn restore_worker() {
    let sched = scheduler();
    loop {
        let (owner, mut entry) = {
            let mut state = sched.state.lock().unwrap();
            loop {
                let now = Instant::now();
                let next = state
                    .pending
                    .iter()
                    .map(|(&owner, entry)| (owner, entry.due))
                    .min_by_key(|&(_, due)| due);
                match next {
                    None => {
                        state = sched.wake.wait(state).unwrap();
                    }
                    Some((owner, due)) if due <= now => {
                        let entry = state.pending.remove(&owner).unwrap();
                        state.restoring_owner = Some(owner);
                        break (HWND(owner as *mut _), entry);
                    }
                    Some((_, due)) => {
                        let wait = due.saturating_duration_since(now);
                        let (guard, _) = sched.wake.wait_timeout(state, wait).unwrap();
                        state = guard;
                    }
                }
            }
        };
        let mut started = false;
        let _ = restore_if_owned(
            owner,
            &mut entry.snapshot,
            &mut started,
            Duration::from_millis(500),
        );
        let mut state = sched.state.lock().unwrap();
        state.restoring_owner = None;
        sched.wake.notify_all();
    }
}

fn key(key: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                ..Default::default()
            },
        },
    }
}

struct Data {
    format: u32,
    handle: HANDLE,
    kind: HandleKind,
}

// SAFETY: HGLOBAL, HBITMAP/HPALETTE, and HENHMETAFILE are process-wide Win32 handles (not
// thread-affine) and `Data` owns the duplicated handle exclusively until transferred to
// `SetClipboardData` or freed in `Drop`.
unsafe impl Send for Data {}

#[derive(Clone, Copy)]
enum HandleKind {
    Global,
    Gdi,
    EnhancedMetafile,
}

impl Data {
    fn snapshot(format: u32) -> Result<Option<Self>, InjectError> {
        Self::snapshot_with(format, |fmt| unsafe { GetClipboardData(fmt) }.ok())
    }

    fn snapshot_with(
        format: u32,
        read_handle: impl FnOnce(u32) -> Option<HANDLE>,
    ) -> Result<Option<Self>, InjectError> {
        let Ok(id) = u16::try_from(format) else {
            return Ok(None);
        };
        let (kind, duplicate_as) = match CLIPBOARD_FORMAT(id) {
            CF_BITMAP | CF_DSPBITMAP => (HandleKind::Gdi, CF_BITMAP),
            CF_PALETTE => (HandleKind::Gdi, CF_PALETTE),
            CF_ENHMETAFILE | CF_DSPENHMETAFILE => (HandleKind::EnhancedMetafile, CF_ENHMETAFILE),
            // Owner callbacks, private handles, and nested legacy metafile handles cannot be replayed safely.
            CF_OWNERDISPLAY | CF_METAFILEPICT | CF_DSPMETAFILEPICT => return Ok(None),
            _ if (CF_PRIVATEFIRST.0..=CF_GDIOBJLAST.0).contains(&id) => return Ok(None),
            _ => (HandleKind::Global, CLIPBOARD_FORMAT(id)),
        };
        if id >= 0xc000 {
            let mut name = [0u16; 256];
            let length = unsafe { GetClipboardFormatNameW(format, &mut name) } as usize;
            let name = String::from_utf16_lossy(&name[..length]);
            // Provider-owned OLE formats reference original provider state and cannot be replayed.
            if name.is_empty()
                || [
                    "DataObject",
                    "Ole Private Data",
                    "OleClipboardPersistOnFlush",
                ]
                .iter()
                .any(|skipped| name.eq_ignore_ascii_case(skipped))
            {
                return Ok(None);
            }
        }
        let Some(source) = read_handle(format) else {
            return Ok(None);
        };
        if source.is_invalid() {
            return Ok(None);
        }
        if matches!(kind, HandleKind::Global) && unsafe { GlobalSize(HGLOBAL(source.0)) } == 0 {
            return Ok(None);
        }
        let handle = unsafe { OleDuplicateData(source, duplicate_as, GMEM_MOVEABLE) };
        if handle.is_invalid() || handle == source {
            return Ok(None);
        }
        Ok(Some(Self {
            format,
            handle,
            kind,
        }))
    }

    fn unicode(text: &str) -> Result<Self, InjectError> {
        if text.contains('\0') {
            return Err(InjectError("Paste text contains an embedded NUL".into()));
        }
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, text.len() * size_of::<u16>()) }
            .map_err(|err| win_error("GlobalAlloc", err))?;
        let data = Self {
            format: u32::from(CF_UNICODETEXT.0),
            handle: HANDLE(memory.0),
            kind: HandleKind::Global,
        };
        let dest = unsafe { GlobalLock(memory) }.cast::<u16>();
        if dest.is_null() {
            return Err(win_error("GlobalLock", Error::from_thread()));
        }
        unsafe { ptr::copy_nonoverlapping(text.as_ptr(), dest, text.len()) };
        let _ = unsafe { GlobalUnlock(memory) };
        Ok(data)
    }

    fn zero_u32(format_name: PCWSTR) -> Result<Self, InjectError> {
        let format = unsafe { RegisterClipboardFormatW(format_name) };
        if format == 0 {
            return Err(win_error("RegisterClipboardFormatW", Error::from_thread()));
        }
        let bytes = 0u32.to_ne_bytes();
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
            .map_err(|err| win_error("GlobalAlloc", err))?;
        let data = Self {
            format,
            handle: HANDLE(memory.0),
            kind: HandleKind::Global,
        };
        let dest = unsafe { GlobalLock(memory) }.cast::<u8>();
        if dest.is_null() {
            return Err(win_error("GlobalLock", Error::from_thread()));
        }
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len()) };
        let _ = unsafe { GlobalUnlock(memory) };
        Ok(data)
    }

    fn transfer(&mut self) -> Result<(), InjectError> {
        unsafe { SetClipboardData(self.format, Some(self.handle)) }.map_err(|err| {
            win_error(
                &format!("SetClipboardData format {:#06x}", self.format),
                err,
            )
        })?;
        self.handle = HANDLE::default();
        Ok(())
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        if self.handle.is_invalid() {
            return;
        }
        unsafe {
            match self.kind {
                HandleKind::Global => {
                    let _ = GlobalFree(Some(HGLOBAL(self.handle.0)));
                }
                HandleKind::Gdi => {
                    let _ = DeleteObject(HGDIOBJ(self.handle.0));
                }
                HandleKind::EnhancedMetafile => {
                    let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(self.handle.0)));
                }
            }
        }
    }
}

fn win_error(operation: &str, err: Error) -> InjectError {
    InjectError(format!("{operation}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_unicode_buffer_contains_the_full_utf16_text_and_terminator() {
        let text = "原文\r\n🦀";
        let expected: Vec<_> = text.encode_utf16().chain([0]).collect();
        let data = Data::unicode(text).unwrap();
        let memory = HGLOBAL(data.handle.0);
        let pointer = unsafe { GlobalLock(memory) }.cast::<u16>();
        assert!(!pointer.is_null());
        let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len()) }.to_vec();
        let _ = unsafe { GlobalUnlock(memory) };
        assert_eq!(actual, expected);
        assert!(Data::unicode("truncated\0text").is_err());
    }

    #[test]
    fn privacy_marker_formats_register_and_hold_four_zero_bytes() {
        for name in PRIVACY_MARKERS {
            let data = Data::zero_u32(name).unwrap();
            assert_ne!(data.format, 0);
            let memory = HGLOBAL(data.handle.0);
            let pointer = unsafe { GlobalLock(memory) }.cast::<u8>();
            assert!(!pointer.is_null());
            let bytes = unsafe { std::slice::from_raw_parts(pointer, 4) }.to_vec();
            let _ = unsafe { GlobalUnlock(memory) };
            assert_eq!(bytes, [0, 0, 0, 0]);
        }
    }

    #[test]
    fn snapshot_skips_ole_and_non_replayable_formats_while_preserving_unicode_text() {
        let data_object = unsafe { RegisterClipboardFormatW(w!("DataObject")) };
        let ole_private = unsafe { RegisterClipboardFormatW(w!("Ole Private Data")) };
        assert_ne!(data_object, 0);
        assert_ne!(ole_private, 0);

        let unicode_src = Data::unicode("原文 🦀").unwrap();
        let unicode_fmt = u32::from(CF_UNICODETEXT.0);

        let formats = [
            data_object,
            ole_private,
            u32::from(CF_METAFILEPICT.0),
            u32::from(CF_OWNERDISPLAY.0),
            u32::from(CF_PRIVATEFIRST.0),
            unicode_fmt,
        ];
        let mut kept = Vec::new();
        for format in formats {
            let item = Data::snapshot_with(format, |fmt| {
                assert_eq!(
                    fmt, unicode_fmt,
                    "non-replayable format {fmt:#06x} should be skipped before reading"
                );
                Some(unicode_src.handle)
            })
            .unwrap();
            if let Some(data) = item {
                kept.push(data);
            }
        }

        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].format, unicode_fmt);
        assert_ne!(kept[0].handle, unicode_src.handle);
        let expected: Vec<u16> = "原文 🦀".encode_utf16().chain([0]).collect();
        let memory = HGLOBAL(kept[0].handle.0);
        let pointer = unsafe { GlobalLock(memory) }.cast::<u16>();
        assert!(!pointer.is_null());
        let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len()) }.to_vec();
        let _ = unsafe { GlobalUnlock(memory) };
        assert_eq!(actual, expected);

        // Missing/0-byte global data is also skipped gracefully without error.
        assert!(
            Data::snapshot_with(unicode_fmt, |_| None)
                .unwrap()
                .is_none()
        );
    }
}
