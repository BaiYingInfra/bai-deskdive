//! Process-per-turn stdio. The monitor never blocks on stdin or waits for
//! descendants to close stdout. Only a contained leader can supply a reply.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{ops::Range, path::Path, process::ExitStatus, sync::mpsc::SyncSender};

pub(crate) struct ShellLimits;

impl ShellLimits {
    pub(crate) const SETUP: Duration = Duration::from_secs(30);
    pub(crate) const RECORD: usize = 1024 * 1024;
    pub(crate) const CONTROL: usize = 8 * 1024 * 1024;
    pub(crate) const REPLY: usize = 256 * 1024;
    const MEDIA: usize = 32 * 1024 * 1024;
    const TOTAL_MEDIA: usize = 128 * 1024 * 1024;
    const HISTORY: usize = 64 * 1024 * 1024;
    const QUEUE_BYTES: usize = 8 * 1024 * 1024;
    const DIAGNOSTIC: usize = 4096;
    const QUEUE: usize = 16;
}

pub(crate) async fn supervise_shell<T: Send + 'static>(
    cancel: CancellationToken,
    task: impl FnOnce(CancellationToken) -> T + Send + 'static,
) -> Result<T, HelperError> {
    let token = cancel.child_token();
    let _guard = token.clone().drop_guard();
    let (tx, rx) = oneshot::channel();
    start_supervisor(token.clone(), move || {
        let _ = tx.send(task(token));
    })?;
    rx.await.map_err(|_| HelperError::Exited)
}

pub(crate) enum ShellEvent {
    Idle {
        partial: bool,
        stderr_progress: bool,
    },
    Progress,
    Record(Vec<u8>),
    Exited(ExitStatus),
}

pub(crate) struct ShellPipes {
    input: Option<SyncSender<(Vec<u8>, bool)>>,
    process: platform::Process,
    stdout: PipeReader,
    stderr: PipeReader,
    diagnostic: Vec<u8>,
    block: [u8; 8192],
    unread: Range<usize>,
    queued: Arc<AtomicUsize>,
    record: Record,
    control: usize,
    media: usize,
    history: usize,
    pub(crate) loading: bool,
    pub(crate) json: bool,
    remaining: Option<usize>,
}

impl ShellPipes {
    pub(crate) fn spawn(
        program: PathBuf,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        cwd: &Path,
        cancel: CancellationToken,
    ) -> Result<Self, HelperError> {
        let mut config = HelperConfig::new(
            HelperKind::AgentShell,
            program,
            ShellLimits::RECORD,
            ShellLimits::CONTROL,
        );
        config.args = args;
        let mut command = config.command();
        command.current_dir(cwd).envs(env);
        let (stdin, mut writer) = io::pipe().map_err(|_| HelperError::Io)?;
        let (stdout, out) = io::pipe().map_err(|_| HelperError::Io)?;
        let (stderr, err) = io::pipe().map_err(|_| HelperError::Io)?;
        if cancel.is_cancelled() {
            return Err(HelperError::Cancelled);
        }
        let process = platform::spawn_with_stderr(command, stdin, out, Some(err))?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, bool)>(ShellLimits::QUEUE);
        let queued = Arc::new(AtomicUsize::new(0));
        let outstanding = queued.clone();
        thread::Builder::new()
            .name("deskdive-agent-input".into())
            .spawn(move || {
                while let Ok((bytes, during_teardown)) = rx.recv() {
                    outstanding.fetch_sub(bytes.len(), Ordering::Relaxed);
                    if (during_teardown || !cancel.is_cancelled())
                        && writer.write_all(&bytes).is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|_| HelperError::Io)?;
        Ok(Self {
            input: Some(tx),
            process,
            stdout,
            stderr,
            diagnostic: Vec::new(),
            block: [0; 8192],
            unread: 0..0,
            queued,
            record: Record::default(),
            control: 0,
            media: 0,
            history: 0,
            loading: false,
            json: false,
            remaining: None,
        })
    }

    pub(crate) fn write(&self, bytes: Vec<u8>, during_teardown: bool) -> Result<(), HelperError> {
        if bytes.len() > ShellLimits::RECORD + usize::from(bytes.last() == Some(&b'\n')) {
            return Err(HelperError::LimitExceeded);
        }
        let input = self.input.as_ref().ok_or(HelperError::Exited)?;
        let len = bytes.len();
        if self.queued.fetch_add(len, Ordering::Relaxed) + len > ShellLimits::QUEUE_BYTES {
            self.queued.fetch_sub(len, Ordering::Relaxed);
            return Err(HelperError::LimitExceeded);
        }
        input
            .try_send((bytes, during_teardown))
            .inspect_err(|_| {
                self.queued.fetch_sub(len, Ordering::Relaxed);
            })
            .map_err(|err| match err {
                std::sync::mpsc::TrySendError::Full(_) => HelperError::LimitExceeded,
                std::sync::mpsc::TrySendError::Disconnected(_) => HelperError::Exited,
            })
    }

    // Answering final RPC requests and waiting for EOF share one budget.
    pub(crate) fn teardown_deadline(&mut self) -> Instant {
        *self
            .process
            .eof_deadline
            .get_or_insert_with(|| Instant::now() + TEARDOWN_GRACE)
    }

    pub(crate) fn close_stdin(&mut self) {
        self.input.take();
    }

    // Discard overflow while keeping a short, ephemeral, single-line diagnostic
    // for authentication classification. Raw stderr never crosses the supervisor.
    fn drain_stderr(&mut self) -> io::Result<bool> {
        let size = platform::available(&self.stderr, false)?.min(self.block.len());
        if size != 0 {
            let n = self.stderr.read(&mut self.block[..size])?;
            let n = n.min(ShellLimits::DIAGNOSTIC - self.diagnostic.len());
            self.diagnostic.extend(self.block[..n].iter().map(|byte| {
                if byte.is_ascii_graphic() {
                    byte.to_ascii_lowercase()
                } else {
                    b' '
                }
            }));
        }
        Ok(size != 0)
    }

    pub(crate) fn diagnostic(&self) -> &str {
        std::str::from_utf8(&self.diagnostic).unwrap_or_default()
    }

    pub(crate) fn history_exceeded(&self) -> bool {
        self.history > ShellLimits::HISTORY
    }

    // Snapshot the bytes already in flight at callback loss. No exit grace timer.
    pub(crate) fn retire(&mut self) -> Result<(), HelperError> {
        if self.remaining.is_none() {
            self.remaining =
                Some(platform::available(&self.stdout, false).map_err(|_| HelperError::Io)?);
        }
        Ok(())
    }

    pub(crate) fn terminal_seen(&mut self) {
        self.remaining = None;
    }

    fn complete(&mut self) -> Result<ShellEvent, HelperError> {
        let record = std::mem::take(&mut self.record);
        let mut history = false;
        if record.skipped != 0 || self.loading {
            let json: serde_json::Value =
                serde_json::from_slice(&record.data).map_err(|_| HelperError::LimitExceeded)?;
            if record.skipped != 0 && media_count(&json) != Some(record.skipped) {
                return Err(HelperError::LimitExceeded);
            }
            history = self.loading && json["method"] == "session/update";
        }
        let control = record.data.len() - record.skipped;
        if history {
            self.history += control + record.media;
        } else {
            self.control += control;
            self.media += record.media;
        }
        if self.history_exceeded()
            || self.control > ShellLimits::CONTROL
            || self.media > ShellLimits::TOTAL_MEDIA
        {
            return Err(HelperError::LimitExceeded);
        }
        Ok(ShellEvent::Record(record.data))
    }

    pub(crate) fn read(&mut self) -> Result<ShellEvent, HelperError> {
        if self.unread.is_empty() {
            let status = self.process.exit_status().map_err(|_| HelperError::Io)?;
            // Observe exit first so the leader's final diagnostic is visible.
            let drained = self.drain_stderr().map_err(|_| HelperError::Io)?;
            if self.remaining == Some(0) {
                return Err(HelperError::Cancelled);
            }
            let size = platform::available(&self.stdout, status.is_some())
                .map_err(|_| HelperError::Exited)?
                .min(self.remaining.unwrap_or(usize::MAX))
                .min(self.block.len());
            if size == 0 {
                return Ok(match status {
                    Some(_) if !self.record.data.is_empty() => return self.complete(),
                    Some(exit) => ShellEvent::Exited(exit),
                    None => ShellEvent::Idle {
                        partial: !self.record.data.is_empty(),
                        stderr_progress: drained,
                    },
                });
            }
            let n = self
                .stdout
                .read(&mut self.block[..size])
                .map_err(|_| HelperError::Io)?;
            if let Some(left) = &mut self.remaining {
                *left -= n;
            }
            self.unread = 0..n;
        }
        let bytes = &self.block[self.unread.clone()];
        let end = bytes.iter().position(|b| *b == b'\n');
        let n = end.unwrap_or(bytes.len());
        let len = n + usize::from(end.is_some());
        if self.json {
            self.record.push(&bytes[..n])?;
        } else {
            self.record.data.extend_from_slice(&bytes[..n]);
        }
        if self.record.data.len() - self.record.skipped > ShellLimits::RECORD
            || self.record.media > ShellLimits::TOTAL_MEDIA
        {
            return Err(HelperError::LimitExceeded);
        }
        if self.loading && self.record.media > ShellLimits::HISTORY {
            self.history = ShellLimits::HISTORY + 1;
            return Err(HelperError::LimitExceeded);
        }
        self.unread.start += len;
        if end.is_some() {
            self.record.data.push(b'\n');
            self.complete()
        } else {
            Ok(ShellEvent::Progress)
        }
    }
}

impl Drop for ShellPipes {
    fn drop(&mut self) {
        self.close_stdin();
        self.teardown_deadline();
    }
}

// Skip encoded payloads while reading. Validate the enclosing object after the
// record closes so property order never changes the media allowance.
#[derive(Default)]
struct Record {
    data: Vec<u8>,
    string: Option<usize>,
    escape: bool,
    encoded: Option<usize>,
    skipped: usize,
    media: usize,
}

impl Record {
    fn push(&mut self, bytes: &[u8]) -> Result<(), HelperError> {
        for &byte in bytes {
            if let Some(size) = &mut self.encoded {
                if byte == b'"' {
                    self.encoded = None;
                    self.string = None;
                } else {
                    *size += 1;
                    self.media += 1;
                    if *size > ShellLimits::MEDIA || !base64_byte(byte) {
                        return Err(HelperError::LimitExceeded);
                    }
                    continue;
                }
            } else if self.escape {
                self.escape = false;
            } else if let Some(start) = self.string {
                match byte {
                    b'\\' => self.escape = true,
                    b'"' => self.string = None,
                    _ if self.data.len() - start == 128 => {
                        let value = &self.data[start..];
                        let key = self.data[..start - 1].trim_ascii_end();
                        if let Some(key) = key.strip_suffix(b":") {
                            let key = key.trim_ascii_end();
                            let payload = if key.ends_with(br#""data""#) {
                                Some(value)
                            } else if (key.ends_with(br#""url""#)
                                || key.ends_with(br#""image_url""#))
                                && value.starts_with(b"data:image/")
                            {
                                value
                                    .windows(8)
                                    .position(|v| v == b";base64,")
                                    .map(|i| &value[i + 8..])
                            } else {
                                None
                            };
                            if let Some(raw) = payload
                                && base64_byte(byte)
                                && raw.iter().copied().all(base64_byte)
                            {
                                self.encoded = Some(raw.len() + 1);
                                self.media += raw.len() + 1;
                                self.skipped += 1;
                                self.data.truncate(self.data.len() - raw.len());
                                self.data.push(b'*');
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
            } else if byte == b'"' {
                self.string = Some(self.data.len() + 1);
            }
            self.data.push(byte);
        }
        Ok(())
    }
}

fn base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn media_count(value: &serde_json::Value) -> Option<usize> {
    match value {
        serde_json::Value::Object(fields) => {
            let media = matches!(
                value["type"].as_str(),
                Some("image" | "audio" | "input_audio")
            ) || ["mimeType", "media_type"].iter().any(|key| {
                value[*key]
                    .as_str()
                    .is_some_and(|s| s.starts_with("image/") || s.starts_with("audio/"))
            });
            let mut count = 0;
            for (key, v) in fields {
                count += match (key.as_str(), v.as_str()) {
                    ("data", Some("*")) if media => 1,
                    ("data", Some("*")) => return None,
                    ("url" | "image_url", Some(url))
                        if url.starts_with("data:image/") && url.ends_with(";base64,*") =>
                    {
                        1
                    }
                    _ => media_count(v)?,
                };
            }
            Some(count)
        }
        serde_json::Value::Array(items) => items.iter().map(media_count).sum(),
        _ => Some(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_media_across_reads_and_reject_untyped_payloads() {
        for (key, valid) in [("image", true), ("text", false)] {
            let mut record = Record::default();
            record.push(br#"{"data":""#).unwrap();
            for _ in 0..512 {
                record.push(&[b'A'; 4096]).unwrap();
            }
            record
                .push(format!(r#"","type":"{key}"}}"#).as_bytes())
                .unwrap();
            assert_eq!(record.media, 2 * 1024 * 1024);
            assert!(record.data.len() < 64);
            let value = serde_json::from_slice(&record.data).unwrap();
            assert_eq!(media_count(&value) == Some(1), valid);
        }
    }

    #[test]
    fn consume_only_the_encoded_part_of_image_urls() {
        let mut record = Record::default();
        let uri = format!(
            r#"{{"image_url":"data:image/jpeg;base64,{}"}}"#,
            "a".repeat(4096)
        );
        for part in uri.as_bytes().chunks(5) {
            record.push(part).unwrap();
        }
        assert_eq!(record.media, 4096);
        let json = serde_json::from_slice(&record.data).unwrap();
        assert_eq!(media_count(&json), Some(1));
    }
}
