use serde::Serialize;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use typeriary_poc_capture_win::core::{
    CapturedCommit, ContextSnapshot, FocusInspection, SensorError,
};

#[derive(Serialize)]
pub(crate) struct Output<'a> {
    timestamp_ms: u64,
    #[serde(flatten)]
    event: OutputEvent<'a>,
}

impl<'a> Output<'a> {
    pub(crate) fn new(event: OutputEvent<'a>, received_at: SystemTime) -> Self {
        let timestamp_ms = received_at
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        Self {
            timestamp_ms,
            event,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub(crate) enum OutputEvent<'a> {
    Context(&'a ContextSnapshot),
    Commit(&'a CapturedCommit),
    Focus {
        context: &'a ContextSnapshot,
        inspection: Option<&'a FocusInspection>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_password: Option<bool>,
    },
}

pub(crate) struct NdjsonWriter<W> {
    file: Option<File>,
    stdout: Option<W>,
}

impl<W: Write> NdjsonWriter<W> {
    pub(crate) fn open(path: Option<&Path>, stdout: Option<W>) -> io::Result<Self> {
        let file = path.map(open_shared_append).transpose()?;
        Ok(Self { file, stdout })
    }

    pub(crate) fn write(&mut self, output: Output<'_>) -> Result<(), SensorError> {
        let mut line = serde_json::to_vec(&output)?;
        line.push(b'\n');
        if let Some(file) = &mut self.file {
            file.write_all(&line)?;
            file.flush()?;
        }
        if let Some(stdout) = &mut self.stdout {
            stdout.write_all(&line)?;
            stdout.flush()?;
        }
        Ok(())
    }
}

fn open_shared_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true).write(true);
    #[cfg(windows)]
    options.share_mode(0x7); // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader},
        path::PathBuf,
        sync::mpsc,
        thread,
        time::Duration,
    };
    use typeriary_poc_capture_win::core::{Access, FlushReason, InputOrigin};

    struct TestFile(PathBuf);

    impl TestFile {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = format!("ndjson-{name}-{}-{unique}", std::process::id());
            Self(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target")
                    .join(dir)
                    .join("events.ndjson"),
            )
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_dir(self.0.parent().unwrap());
        }
    }

    #[test]
    fn creates_parent_and_appends_utf8_records() {
        let file = TestFile::new("append");
        assert!(!file.0.parent().unwrap().exists());

        let first = ContextSnapshot {
            session_label: "采集日志".into(),
            ..ContextSnapshot::default()
        };
        let mut stdout = Vec::new();
        {
            let mut writer = NdjsonWriter::open(Some(&file.0), Some(&mut stdout)).unwrap();
            writer
                .write(Output::new(OutputEvent::Context(&first), SystemTime::now()))
                .unwrap();
        }
        let mut writer = NdjsonWriter::<io::Sink>::open(Some(&file.0), None).unwrap();
        let second = ContextSnapshot {
            session_label: "追加记录".into(),
            ..ContextSnapshot::default()
        };
        writer
            .write(Output::new(
                OutputEvent::Context(&second),
                SystemTime::now(),
            ))
            .unwrap();

        let contents = fs::read_to_string(&file.0).unwrap();
        let lines: Vec<_> = contents.split_inclusive('\n').collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(stdout, lines[0].as_bytes());
        for (line, snapshot) in lines.into_iter().zip([first, second]) {
            assert!(line.ends_with('\n'));
            assert!(line.contains(&snapshot.session_label));
            let record: Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["data"]["session_label"], snapshot.session_label);
        }
    }

    #[test]
    fn reader_sees_each_flushed_record_while_writer_stays_open() {
        let file = TestFile::new("concurrent");
        let path = file.0.as_path();
        let mut writer = NdjsonWriter::<io::Sink>::open(Some(path), None).unwrap();

        thread::scope(|scope| {
            let (flushed, wait_for_flush) = mpsc::channel();
            let (read, wait_for_read) = mpsc::channel();
            let reader = scope.spawn(move || {
                let mut file = BufReader::new(File::open(path).unwrap());
                for () in wait_for_flush {
                    let mut line = String::new();
                    file.read_line(&mut line).unwrap();
                    read.send(line).unwrap();
                }
            });
            for window_id in 1..=3 {
                let context = ContextSnapshot {
                    window_id,
                    ..ContextSnapshot::default()
                };
                writer
                    .write(Output::new(
                        OutputEvent::Context(&context),
                        SystemTime::now(),
                    ))
                    .unwrap();
                flushed.send(()).unwrap();
                let line = wait_for_read.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(line.ends_with('\n'));
                let record: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(record["data"]["window_id"], window_id);
            }
            drop(flushed);
            reader.join().unwrap();
        });
    }

    #[test]
    fn all_output_types_include_a_unix_millisecond_timestamp() {
        let context = ContextSnapshot::default();
        let commit = CapturedCommit {
            text: "example".into(),
            origin: InputOrigin::Typing,
            deleted_chars: 0,
            backspace_like_chars: 0,
            reason: FlushReason::SendClear,
            session_id: 1,
            context: context.clone(),
        };
        let restricted = ContextSnapshot::restricted(1, 2, Access::BlockedPassword);
        let now = SystemTime::now();
        let expected_ms = now.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        for (event, kind, data) in [
            (OutputEvent::Context(&context), "context", json!(context)),
            (OutputEvent::Commit(&commit), "commit", json!(commit)),
            (
                OutputEvent::Focus {
                    context: &restricted,
                    inspection: None,
                    is_password: Some(true),
                },
                "focus",
                json!({"context": restricted, "inspection": null, "is_password": true}),
            ),
        ] {
            let line = serde_json::to_vec(&Output::new(event, now)).unwrap();
            let record: Value = serde_json::from_slice(&line).unwrap();
            let timestamp_ms = record["timestamp_ms"].as_u64().unwrap();
            assert!(timestamp_ms > 0);
            assert_eq!(timestamp_ms, expected_ms);
            assert_eq!(record["type"], kind);
            assert_eq!(record["data"], data);
        }
    }
}
