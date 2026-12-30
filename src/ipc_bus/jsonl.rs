use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use notify::Watcher;

use crate::core_state::NormalizedEvent;
use crate::ipc_bus::EventSink;
use crate::ipc_bus::protocol::{
    IpcError, MAX_WIRE_MESSAGE_BYTES, decode_event_line, encode_event_line,
};

#[derive(Debug)]
pub struct JsonlTailer {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
    discarding: bool,
    discard_len: usize,
}

impl JsonlTailer {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            pending: Vec::new(),
            discarding: false,
            discard_len: 0,
        }
    }

    pub const fn offset(&self) -> u64 {
        self.offset
    }

    pub fn poll(&mut self) -> Vec<Result<NormalizedEvent, IpcError>> {
        let mut results = Vec::new();
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return results,
            Err(source) => {
                results.push(Err(IpcError::io("opening events.jsonl", source)));
                return results;
            }
        };
        let len = match file.metadata() {
            Ok(metadata) => metadata.len(),
            Err(source) => {
                results.push(Err(IpcError::io("reading events.jsonl metadata", source)));
                return results;
            }
        };
        if len < self.offset {
            self.offset = 0;
            self.pending.clear();
            self.discarding = false;
            self.discard_len = 0;
        }
        if len == self.offset {
            return results;
        }
        if let Err(source) = file.seek(SeekFrom::Start(self.offset)) {
            results.push(Err(IpcError::io("seeking events.jsonl", source)));
            return results;
        }

        let mut buffer = [0_u8; 4096];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    self.offset = self.offset.saturating_add(read as u64);
                    self.feed(&buffer[..read], &mut results);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    results.push(Err(IpcError::io("reading events.jsonl", source)));
                    break;
                }
            }
        }
        results
    }

    fn feed(&mut self, data: &[u8], results: &mut Vec<Result<NormalizedEvent, IpcError>>) {
        let max_pending = MAX_WIRE_MESSAGE_BYTES.saturating_add(1);
        for &byte in data {
            if byte == b'\n' {
                if self.discarding {
                    results.push(Err(IpcError::MessageTooLarge {
                        len: self.discard_len,
                        max: MAX_WIRE_MESSAGE_BYTES,
                    }));
                    self.discarding = false;
                    self.discard_len = 0;
                    self.pending.clear();
                    continue;
                }
                if self.pending.last() == Some(&b'\r') {
                    self.pending.pop();
                }
                if self.pending.is_empty() {
                    continue;
                }
                let line = std::mem::take(&mut self.pending);
                results.push(decode_event_line(&line));
                continue;
            }

            if self.discarding {
                self.discard_len = self.discard_len.saturating_add(1);
                continue;
            }
            if self.pending.len() >= max_pending {
                self.discarding = true;
                self.discard_len = self.pending.len().saturating_add(1);
                self.pending.clear();
                continue;
            }
            self.pending.push(byte);
        }
    }
}

/// Appends one validated wire event as a single newline-terminated JSONL record.
pub fn append_event_line(path: &Path, event: &NormalizedEvent) -> Result<(), IpcError> {
    let line = encode_event_line(event)?;
    append_encoded_line(path, &line)
}

/// Appends one already-encoded newline-terminated frame in a single write call.
pub fn append_encoded_line(path: &Path, line: &[u8]) -> Result<(), IpcError> {
    if line.is_empty() {
        return Err(IpcError::EmptyMessage);
    }
    if line.last() != Some(&b'\n') {
        return Err(IpcError::invalid_field(
            "frame",
            "JSONL lines must end with a newline",
        ));
    }
    let mut payload = &line[..line.len().saturating_sub(1)];
    if payload.last() == Some(&b'\r') {
        payload = &payload[..payload.len().saturating_sub(1)];
    }
    if payload.len() > MAX_WIRE_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge {
            len: payload.len(),
            max: MAX_WIRE_MESSAGE_BYTES,
        });
    }

    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|source| IpcError::io("opening events.jsonl for append", source))?;
    file.write_all(line)
        .map_err(|source| IpcError::io("appending event to events.jsonl", source))?;
    file.flush()
        .map_err(|source| IpcError::io("flushing events.jsonl append", source))?;
    Ok(())
}

enum TailerSignal {
    Fs,
    Shutdown,
}

#[derive(Debug)]
pub struct JsonlWatcherHandle {
    shutdown_tx: Option<mpsc::Sender<TailerSignal>>,
    thread: Option<JoinHandle<()>>,
}

impl JsonlWatcherHandle {
    pub(crate) fn spawn(
        events_path: PathBuf,
        watch_dir: PathBuf,
        sink: EventSink,
        poll_interval: Duration,
    ) -> Result<Self, IpcError> {
        let (shutdown_tx, receiver) = mpsc::channel::<TailerSignal>();
        let watcher_tx = shutdown_tx.clone();
        let thread = thread::Builder::new()
            .name("termibble-ipc-jsonl".to_owned())
            .spawn(move || {
                let mut watcher =
                    notify::recommended_watcher(move |_result: notify::Result<notify::Event>| {
                        let _ = watcher_tx.send(TailerSignal::Fs);
                    })
                    .ok();
                if let Some(active_watcher) = watcher.as_mut() {
                    let _ = active_watcher.watch(&watch_dir, notify::RecursiveMode::NonRecursive);
                }

                let mut tailer = JsonlTailer::new(events_path);
                let poll_interval = poll_interval.max(Duration::from_millis(1));
                loop {
                    match receiver.recv_timeout(poll_interval) {
                        Ok(TailerSignal::Shutdown) => {
                            deliver_results(tailer.poll(), &sink);
                            break;
                        }
                        Ok(TailerSignal::Fs) | Err(mpsc::RecvTimeoutError::Timeout) => {
                            deliver_results(tailer.poll(), &sink);
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            deliver_results(tailer.poll(), &sink);
                            break;
                        }
                    }
                }
                drop(watcher);
            })
            .map_err(|source| IpcError::io("spawning events.jsonl watcher", source))?;

        Ok(Self {
            shutdown_tx: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    pub fn shutdown(&mut self) {
        if let Some(sender) = self.shutdown_tx.take() {
            let _ = sender.send(TailerSignal::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for JsonlWatcherHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn deliver_results(results: Vec<Result<NormalizedEvent, IpcError>>, sink: &EventSink) {
    for result in results {
        match result {
            Ok(event) => sink.deliver(event),
            Err(_) => sink.reject(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::core_state::{AgentSource, EventKind};
    use crate::ipc_bus::protocol::MAX_WIRE_MESSAGE_BYTES;

    use super::*;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(label: &str) -> PathBuf {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "termibble-jsonl-unit-{label}-{}-{counter}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join("events.jsonl")
    }

    fn event(seq: u64) -> NormalizedEvent {
        NormalizedEvent::new(
            "session-1",
            seq,
            AgentSource::Gemini,
            EventKind::TaskStarted,
        )
    }

    #[test]
    fn tailer_reads_batches_and_retains_partial_lines() {
        let path = temp_path("partial");
        let mut tailer = JsonlTailer::new(&path);
        let full = encode_event_line(&event(1)).expect("encodes");
        let split_at = full.len() / 2;
        append_encoded_line(&path, &full[..split_at]).expect_err("requires newline");
        std::fs::write(&path, &full[..split_at]).expect("partial write");
        assert!(tailer.poll().is_empty());
        let mut remainder = full[split_at..].to_vec();
        let mut append = OpenOptions::new().append(true).open(&path).expect("open");
        append.write_all(&remainder).expect("append remainder");
        let processed = tailer.poll();
        assert_eq!(processed.len(), 1);
        assert_eq!(processed[0].as_ref().expect("valid"), &event(1));

        let second = encode_event_line(&event(2)).expect("encodes");
        remainder.clear();
        remainder.extend_from_slice(&second);
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(&remainder).expect("append");
        let processed = tailer.poll();
        assert_eq!(processed.len(), 1);
        assert_eq!(processed[0].as_ref().expect("valid"), &event(2));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn tailer_reports_malformed_and_oversized_lines_but_continues() {
        let path = temp_path("malformed");
        let mut content = Vec::new();
        content.extend_from_slice(b"not-json\n");
        content.extend_from_slice(&vec![b'x'; MAX_WIRE_MESSAGE_BYTES + 10]);
        content.push(b'\n');
        content.extend_from_slice(&encode_event_line(&event(3)).expect("encodes"));
        std::fs::write(&path, content).expect("write");

        let mut tailer = JsonlTailer::new(&path);
        let processed = tailer.poll();
        assert_eq!(processed.len(), 3);
        assert!(matches!(processed[0], Err(IpcError::Json(_))));
        assert!(matches!(
            processed[1],
            Err(IpcError::MessageTooLarge { .. })
        ));
        assert_eq!(processed[2].as_ref().expect("valid"), &event(3));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn concurrent_appends_remain_line_delimited() {
        let path = temp_path("concurrent");
        std::fs::write(&path, b"").expect("create");
        let mut handles = Vec::new();
        for thread_index in 0..4_u64 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for offset in 0..10_u64 {
                    let seq = thread_index * 100 + offset;
                    append_event_line(&path, &event(seq)).expect("append");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("writer thread");
        }
        let mut tailer = JsonlTailer::new(&path);
        let processed = tailer.poll();
        assert_eq!(processed.len(), 40);
        assert!(processed.iter().all(Result::is_ok));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
