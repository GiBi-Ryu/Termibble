use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const ROLLOUT_SCAN_INTERVAL_MS: u64 = 250;
const ROLLOUT_START_TOLERANCE: Duration = Duration::from_secs(5);
const MAX_ROLLOUT_READ_BYTES: usize = 1024 * 1024;
const MAX_PENDING_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RolloutActivity {
    Working,
    Completed,
    Cancelled,
}

/// Privacy-safe, read-only tailer for Codex's local rollout JSONL files.
///
/// Only the envelope `type` and `payload.type` (plus `payload.cwd` once in
/// `session_meta`) are inspected. Prompt text, tool arguments/outputs, model
/// responses, and secrets are never retained or logged. This is a secondary
/// fallback used only when hooks have not delivered activity recently.
#[derive(Debug)]
pub struct CodexRolloutWatcher {
    sessions_dir: Option<PathBuf>,
    cwd: Option<PathBuf>,
    started_at: SystemTime,
    active_file: Option<PathBuf>,
    offset: u64,
    pending: Vec<u8>,
    last_scan_ms: Option<u64>,
}

impl CodexRolloutWatcher {
    pub fn disabled() -> Self {
        Self {
            sessions_dir: None,
            cwd: None,
            started_at: SystemTime::now(),
            active_file: None,
            offset: 0,
            pending: Vec::new(),
            last_scan_ms: None,
        }
    }

    pub fn new(cwd: Option<&Path>) -> Self {
        Self::with_sessions_dir(default_codex_sessions_dir(), cwd)
    }

    pub fn with_sessions_dir(sessions_dir: Option<PathBuf>, cwd: Option<&Path>) -> Self {
        Self {
            sessions_dir,
            cwd: cwd.map(normalize_path),
            started_at: SystemTime::now(),
            active_file: None,
            offset: 0,
            pending: Vec::new(),
            last_scan_ms: None,
        }
    }

    pub fn poll(&mut self, now_ms: u64) -> Vec<RolloutActivity> {
        if let Some(last) = self.last_scan_ms
            && now_ms < last.saturating_add(ROLLOUT_SCAN_INTERVAL_MS)
        {
            return Vec::new();
        }
        self.last_scan_ms = Some(now_ms);
        if self.sessions_dir.is_none() {
            return Vec::new();
        }

        if self.active_file.is_none() {
            self.discover_active_file();
        }
        let Some(path) = self.active_file.clone() else {
            return Vec::new();
        };

        let mut activities = Vec::new();
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(_) => {
                self.active_file = None;
                self.offset = 0;
                self.pending.clear();
                return activities;
            }
        };
        let length = match file.metadata() {
            Ok(metadata) => metadata.len(),
            Err(_) => return activities,
        };
        if length < self.offset {
            self.offset = 0;
            self.pending.clear();
        }
        if length == self.offset {
            return activities;
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return activities;
        }
        let remaining = usize::try_from(length.saturating_sub(self.offset))
            .unwrap_or(usize::MAX)
            .min(MAX_ROLLOUT_READ_BYTES);
        let mut chunk = vec![0_u8; remaining];
        let read = match file.read(&mut chunk) {
            Ok(read) => read,
            Err(_) => return activities,
        };
        chunk.truncate(read);
        self.offset = self.offset.saturating_add(read as u64);
        self.pending.extend_from_slice(&chunk);
        if self.pending.len() > MAX_PENDING_BYTES {
            let drain = self.pending.len() - MAX_PENDING_BYTES;
            self.pending.drain(..drain);
        }

        let mut line_start = 0;
        while let Some(relative_newline) = self.pending[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let line_end = line_start + relative_newline;
            if let Some(activity) = parse_rollout_line(&self.pending[line_start..line_end]) {
                activities.push(activity);
            }
            line_start = line_end + 1;
        }
        if line_start > 0 {
            self.pending.drain(..line_start);
        }
        activities
    }

    fn discover_active_file(&mut self) {
        let Some(root) = self.sessions_dir.clone() else {
            return;
        };
        let cutoff = self
            .started_at
            .checked_sub(ROLLOUT_START_TOLERANCE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
        collect_rollout_files(&root, cutoff, &mut candidates);
        candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));

        for (_, path) in candidates {
            if self.session_matches(&path) {
                self.active_file = Some(path);
                self.offset = 0;
                self.pending.clear();
                return;
            }
        }
    }

    fn session_matches(&self, path: &Path) -> bool {
        let Some(expected_cwd) = &self.cwd else {
            return true;
        };
        let Ok(file) = File::open(path) else {
            return false;
        };
        let mut reader = BufReader::new(file);
        let mut first_line = String::new();
        if reader.read_line(&mut first_line).is_err() {
            return false;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(first_line.trim()) else {
            return false;
        };
        if value.get("type").and_then(serde_json::Value::as_str) != Some("session_meta") {
            return false;
        }
        let Some(cwd) = value
            .get("payload")
            .and_then(|payload| payload.get("cwd"))
            .and_then(serde_json::Value::as_str)
        else {
            return true;
        };
        paths_match(Path::new(cwd), expected_cwd)
    }
}

fn default_codex_sessions_dir() -> Option<PathBuf> {
    if let Some(codex_home) = std::env::var_os("CODEX_HOME")
        && !codex_home.is_empty()
    {
        return Some(PathBuf::from(codex_home).join("sessions"));
    }
    for key in ["USERPROFILE", "HOME"] {
        if let Some(home) = std::env::var_os(key)
            && !home.is_empty()
        {
            return Some(PathBuf::from(home).join(".codex").join("sessions"));
        }
    }
    None
}

fn collect_rollout_files(
    directory: &Path,
    cutoff: SystemTime,
    output: &mut Vec<(SystemTime, PathBuf)>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_rollout_files(&path, cutoff, output);
        } else if file_type.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl"))
        {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            if modified >= cutoff {
                output.push((modified, path));
            }
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn paths_match(left: &Path, right: &Path) -> bool {
    let left = normalize_path(left);
    let right = normalize_path(right);
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

pub fn parse_rollout_line(line: &[u8]) -> Option<RolloutActivity> {
    if !line
        .windows(b"task_started".len())
        .any(|w| w == b"task_started")
        && !line
            .windows(b"task_complete".len())
            .any(|w| w == b"task_complete")
        && !line
            .windows(b"turn_aborted".len())
            .any(|w| w == b"turn_aborted")
        && !line
            .windows(b"function_call".len())
            .any(|w| w == b"function_call")
        && !line
            .windows(b"custom_tool_call".len())
            .any(|w| w == b"custom_tool_call")
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    let envelope_type = value.get("type")?.as_str()?;
    let payload_type = value.get("payload")?.get("type")?.as_str()?;
    match (envelope_type, payload_type) {
        ("event_msg", "task_started") => Some(RolloutActivity::Working),
        ("event_msg", "task_complete") => Some(RolloutActivity::Completed),
        ("event_msg", "turn_aborted") => Some(RolloutActivity::Cancelled),
        ("response_item", "function_call" | "custom_tool_call") => Some(RolloutActivity::Working),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollout_line_parser_recognizes_only_activity_envelopes() {
        assert_eq!(
            parse_rollout_line(
                br#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#
            ),
            Some(RolloutActivity::Working)
        );
        assert_eq!(
            parse_rollout_line(
                br#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"named a task_started"}}"#
            ),
            Some(RolloutActivity::Completed)
        );
        assert_eq!(
            parse_rollout_line(br#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#),
            Some(RolloutActivity::Cancelled)
        );
        assert_eq!(
            parse_rollout_line(
                br#"{"type":"response_item","payload":{"type":"function_call","name":"shell"}}"#
            ),
            Some(RolloutActivity::Working)
        );
        assert_eq!(
            parse_rollout_line(
                br#"{"type":"response_item","payload":{"type":"function_call_output","output":"task_complete"}}"#
            ),
            None
        );
        assert_eq!(
            parse_rollout_line(
                br#"{"type":"response_item","payload":{"type":"message","role":"user","content":"task_started"}}"#
            ),
            None
        );
        assert_eq!(parse_rollout_line(b"not-json task_started"), None);
    }
}
