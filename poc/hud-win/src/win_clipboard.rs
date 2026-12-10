use std::{
    mem::size_of,
    ptr, thread,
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

use super::{ClipboardBackend, InjectError};
use crate::win_anchor::FocusTarget;

pub(crate) struct PasteTarget {
    pub original: FocusTarget,
    pub panel: HWND,
}

pub(crate) struct Clipboard {
    owner: HWND,
    staged: bool,
    restoring: bool,
}

impl Clipboard {
    pub fn new(owner: HWND) -> Self {
        Self {
            owner,
            staged: false,
            restoring: false,
        }
    }

    fn still_staged(&self) -> bool {
        // Windows may synthesize text formats on read. A new writer changes ownership,
        // while automatic format synthesis can change the sequence without a new owner.
        self.staged && unsafe { GetClipboardOwner() }.ok() == Some(self.owner)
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
        let _clipboard = OpenClipboardGuard::open(self.owner)?;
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
            formats.push(Data::snapshot(format)?);
        }
        // Reading a delayed format can advance the sequence number.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        Ok(Snapshot { sequence, formats })
    }

    fn stage(&mut self, snapshot: &Snapshot, text: &str) -> Result<(), InjectError> {
        let mut data = Data::unicode(text)?;
        let mut exclude_monitor = Data::zero_u32(w!("ExcludeClipboardContentFromMonitorProcessing"))?;
        let mut exclude_history = Data::zero_u32(w!("CanIncludeInClipboardHistory"))?;
        let _clipboard = OpenClipboardGuard::open(self.owner)?;
        if unsafe { GetClipboardSequenceNumber() } != snapshot.sequence {
            return Err(InjectError("Clipboard changed before paste".into()));
        }
        unsafe { EmptyClipboard() }.map_err(|err| win_error("EmptyClipboard", err))?;
        // Track even a failed write after EmptyClipboard so the original data can be restored.
        self.staged = true;
        data.transfer()?;
        exclude_monitor.transfer()?;
        exclude_history.transfer()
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
        // Ctrl+V has no acknowledgment across arbitrary target apps.
        thread::sleep(Duration::from_millis(180));
    }

    fn restore(&mut self, snapshot: &mut Snapshot) -> Result<(), InjectError> {
        if !self.staged {
            return Ok(());
        }
        let _clipboard = OpenClipboardGuard::open(self.owner)?;
        if !self.still_staged() {
            self.staged = false;
            self.restoring = false;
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
        Ok(())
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

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open(owner: HWND) -> Result<Self, InjectError> {
        let deadline = Instant::now() + Duration::from_millis(80);
        loop {
            match unsafe { OpenClipboard(Some(owner)) } {
                Ok(()) => return Ok(Self),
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

struct Data {
    format: u32,
    handle: HANDLE,
    kind: HandleKind,
}

#[derive(Clone, Copy)]
enum HandleKind {
    Global,
    Gdi,
    EnhancedMetafile,
}

impl Data {
    fn snapshot(format: u32) -> Result<Self, InjectError> {
        let id = u16::try_from(format).map_err(|_| unsupported(format))?;
        let (kind, duplicate_as) = match CLIPBOARD_FORMAT(id) {
            CF_BITMAP | CF_DSPBITMAP => (HandleKind::Gdi, CF_BITMAP),
            CF_PALETTE => (HandleKind::Gdi, CF_PALETTE),
            CF_ENHMETAFILE | CF_DSPENHMETAFILE => (HandleKind::EnhancedMetafile, CF_ENHMETAFILE),
            // Owner callbacks, private handles and nested legacy metafile handles cannot be replayed here.
            CF_OWNERDISPLAY | CF_METAFILEPICT | CF_DSPMETAFILEPICT => {
                return Err(unsupported(format));
            }
            _ if (CF_PRIVATEFIRST.0..=CF_GDIOBJLAST.0).contains(&id) => {
                return Err(unsupported(format));
            }
            _ => (HandleKind::Global, CLIPBOARD_FORMAT(id)),
        };
        if id >= 0xc000 {
            let mut name = [0u16; 256];
            let length = unsafe { GetClipboardFormatNameW(format, &mut name) } as usize;
            // These OLE formats can reference the original provider/ownership state.
            let name = String::from_utf16_lossy(&name[..length]);
            if name.is_empty()
                || ["DataObject", "Ole Private Data"]
                    .iter()
                    .any(|format| name.eq_ignore_ascii_case(format))
            {
                return Err(unsupported(format));
            }
        }
        let source = unsafe { GetClipboardData(format) }
            .map_err(|err| win_error("GetClipboardData", err))?;
        if matches!(kind, HandleKind::Global) && unsafe { GlobalSize(HGLOBAL(source.0)) } == 0 {
            return Err(unsupported(format));
        }
        let handle = unsafe { OleDuplicateData(source, duplicate_as, GMEM_MOVEABLE) };
        if handle.is_invalid() || handle == source {
            return Err(unsupported(format));
        }
        Ok(Self {
            format,
            handle,
            kind,
        })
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

fn unsupported(format: u32) -> InjectError {
    InjectError(format!(
        "Cannot safely snapshot clipboard format {format:#06x}"
    ))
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
        for name in [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("CanIncludeInClipboardHistory"),
        ] {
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
}
