#[derive(Debug, Eq, PartialEq)]
pub struct InjectError(pub String);

impl std::fmt::Display for InjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InjectError {}

pub trait TextInjector {
    type Target;

    fn inject(&mut self, target: Self::Target, text: &str) -> Result<(), InjectError>;
}

pub trait ClipboardBackend {
    type Snapshot;
    type Target;

    fn snapshot(&mut self) -> Result<Self::Snapshot, InjectError>;
    fn stage(&mut self, snapshot: &Self::Snapshot, text: &str) -> Result<(), InjectError>;
    fn focus(&mut self, target: &Self::Target) -> Result<(), InjectError>;
    fn send_paste(&mut self, target: &Self::Target) -> Result<(), InjectError>;
    fn wait_for_paste(&mut self);
    /// May be called after a partial write. Keep any undelivered data for a retry on error.
    fn restore(&mut self, snapshot: &mut Self::Snapshot) -> Result<(), InjectError>;
}

pub struct ClipboardInjector<B: ClipboardBackend> {
    backend: B,
    pending: Option<B::Snapshot>,
}

impl<B: ClipboardBackend> ClipboardInjector<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            pending: None,
        }
    }

    pub fn recover(&mut self) -> Result<(), InjectError> {
        if let Some(snapshot) = self.pending.as_mut() {
            self.backend.restore(snapshot)?;
            self.pending = None;
        }
        Ok(())
    }
}

impl<B: ClipboardBackend> TextInjector for ClipboardInjector<B> {
    type Target = B::Target;

    fn inject(&mut self, target: Self::Target, text: &str) -> Result<(), InjectError> {
        self.recover()?;
        self.pending = Some(self.backend.snapshot()?);
        let result = self
            .backend
            .stage(self.pending.as_ref().unwrap(), text)
            .and_then(|()| self.backend.focus(&target))
            .and_then(|()| {
                let paste = self.backend.send_paste(&target);
                // A partial input batch may already have delivered Ctrl+V.
                self.backend.wait_for_paste();
                paste
            });
        match (result, self.recover()) {
            (Err(operation), Err(restore)) => Err(InjectError(format!(
                "{operation}; clipboard recovery pending ({restore})"
            ))),
            (Ok(()), Err(restore)) => Err(InjectError(format!(
                "Clipboard recovery pending ({restore})"
            ))),
            (result, Ok(())) => result,
        }
    }
}

#[cfg(windows)]
#[path = "win_clipboard.rs"]
pub(crate) mod win;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockClipboard {
        current: Option<String>,
        calls: Vec<&'static str>,
        failure: Option<&'static str>,
        fail_restore_once: bool,
        concurrent_copy: bool,
        staged: bool,
    }

    impl MockClipboard {
        fn call(&mut self, label: &'static str) -> Result<(), InjectError> {
            self.calls.push(label);
            if self.failure == Some(label) {
                Err(InjectError(label.into()))
            } else {
                Ok(())
            }
        }
    }

    impl ClipboardBackend for MockClipboard {
        type Snapshot = Option<String>;
        type Target = u32;

        fn snapshot(&mut self) -> Result<Self::Snapshot, InjectError> {
            self.call("snapshot")?;
            Ok(self.current.clone())
        }

        fn stage(&mut self, _: &Self::Snapshot, text: &str) -> Result<(), InjectError> {
            self.current = Some(text.into());
            self.staged = true;
            self.call("stage")
        }

        fn focus(&mut self, target: &Self::Target) -> Result<(), InjectError> {
            assert_eq!(*target, 42);
            self.call("focus")
        }

        fn send_paste(&mut self, _: &Self::Target) -> Result<(), InjectError> {
            assert_eq!(self.current.as_deref(), Some("记忆 😀"));
            self.call("paste")
        }

        fn wait_for_paste(&mut self) {
            self.calls.push("wait");
            if self.concurrent_copy {
                self.current = Some("new copy".into());
                self.staged = false;
            }
        }

        fn restore(&mut self, snapshot: &mut Self::Snapshot) -> Result<(), InjectError> {
            self.call("restore")?;
            if std::mem::take(&mut self.fail_restore_once) {
                return Err(InjectError("clipboard busy".into()));
            }
            if std::mem::take(&mut self.staged) {
                self.current = snapshot.take();
            }
            Ok(())
        }
    }

    #[test]
    fn strict_sequence_restores_unicode_or_an_empty_clipboard() {
        for original in [None, Some("原文\r\n🦀".to_owned())] {
            let mut injector = ClipboardInjector::new(MockClipboard {
                current: original.clone(),
                ..Default::default()
            });
            injector.inject(42, "记忆 😀").unwrap();
            assert_eq!(
                injector.backend.calls,
                ["snapshot", "stage", "focus", "paste", "wait", "restore"]
            );
            assert_eq!(injector.backend.current, original);
        }
    }

    #[test]
    fn failed_snapshot_write_focus_or_paste_never_strands_temporary_text() {
        for (failure, calls) in [
            ("snapshot", &["snapshot"][..]),
            ("stage", &["snapshot", "stage", "restore"]),
            ("focus", &["snapshot", "stage", "focus", "restore"]),
            (
                "paste",
                &["snapshot", "stage", "focus", "paste", "wait", "restore"],
            ),
        ] {
            let mut injector = ClipboardInjector::new(MockClipboard {
                current: Some("original".into()),
                failure: Some(failure),
                ..Default::default()
            });
            assert_eq!(
                injector.inject(42, "记忆 😀"),
                Err(InjectError(failure.into()))
            );
            assert_eq!(injector.backend.calls, calls);
            assert_eq!(injector.backend.current.as_deref(), Some("original"));
        }
    }

    #[test]
    fn retains_original_snapshot_for_recovery_and_reports_both_errors() {
        let mut injector = ClipboardInjector::new(MockClipboard {
            current: Some("original".into()),
            failure: Some("paste"),
            fail_restore_once: true,
            ..Default::default()
        });
        let error = injector.inject(42, "记忆 😀").unwrap_err();
        assert!(error.0.contains("paste") && error.0.contains("clipboard busy"));
        injector.recover().unwrap();
        assert_eq!(injector.backend.current.as_deref(), Some("original"));
        assert_eq!(&injector.backend.calls[5..], ["restore", "restore"]);
    }

    #[test]
    fn a_concurrent_copy_is_preserved() {
        let mut injector = ClipboardInjector::new(MockClipboard {
            concurrent_copy: true,
            ..Default::default()
        });
        injector.inject(42, "记忆 😀").unwrap();
        assert_eq!(injector.backend.current.as_deref(), Some("new copy"));
    }
}
