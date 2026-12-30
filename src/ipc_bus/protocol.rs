use std::error::Error;
use std::fmt;
use std::io::{self, Read};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::core_state::{
    AgentSource, AlertKind, CURRENT_EVENT_VERSION, EventKind, NormalizedEvent,
};

pub const CURRENT_WIRE_VERSION: u8 = CURRENT_EVENT_VERSION;
/// Maximum bytes in one newline-delimited JSON frame (excluding the trailing newline).
///
/// The PRD specifies `< 4 KB` atomic JSONL appends; we enforce the exact byte
/// budget of 4096 bytes for each JSON payload so `4096` passes and `4097` fails.
pub const MAX_WIRE_MESSAGE_BYTES: usize = 4096;
pub const MAX_SESSION_ID_LEN: usize = 128;

const ALLOWED_SESSION_ID_EXTRA: &[u8] = b"-_.";
const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug)]
pub enum IpcError {
    Io {
        context: &'static str,
        source: io::Error,
    },
    Json(serde_json::Error),
    MessageTooLarge {
        len: usize,
        max: usize,
    },
    EmptyMessage,
    InvalidUtf8,
    IncompleteFrame,
    UnsupportedVersion {
        found: u8,
        expected: u8,
    },
    InvalidSessionId {
        reason: &'static str,
    },
    InvalidField {
        field: &'static str,
        reason: String,
    },
    InvalidEndpoint(String),
    Timeout(&'static str),
    SessionInUse {
        session_id: String,
        pid: u32,
    },
    NoActiveSession,
}

impl IpcError {
    pub fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }

    pub fn invalid_field(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidField {
            field,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for IpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            // Avoid echoing payload-derived serde diagnostics (which can include
            // unknown enum variant text) into stderr debug logs.
            Self::Json(_) => formatter.write_str("invalid IPC JSON"),
            Self::MessageTooLarge { len, max } => {
                write!(
                    formatter,
                    "IPC message is {len} bytes, exceeding limit of {max}"
                )
            }
            Self::EmptyMessage => formatter.write_str("IPC message is empty"),
            Self::InvalidUtf8 => formatter.write_str("IPC message is not valid UTF-8"),
            Self::IncompleteFrame => formatter.write_str("IPC frame ended before newline"),
            Self::UnsupportedVersion { found, expected } => write!(
                formatter,
                "unsupported IPC protocol version {found}, expected {expected}"
            ),
            Self::InvalidSessionId { reason } => {
                write!(formatter, "invalid session id: {reason}")
            }
            Self::InvalidField { field, reason } => {
                write!(formatter, "invalid IPC field '{field}': {reason}")
            }
            Self::InvalidEndpoint(endpoint) => {
                write!(formatter, "invalid local IPC endpoint: {endpoint}")
            }
            Self::Timeout(context) => write!(formatter, "IPC timeout while {context}"),
            Self::SessionInUse { session_id, pid } => write!(
                formatter,
                "session '{session_id}' is already owned by live process {pid}"
            ),
            Self::NoActiveSession => formatter.write_str("no active Termibble session"),
        }
    }
}

impl Error for IpcError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for IpcError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEvent {
    v: u8,
    session_id: String,
    seq: u64,
    agent: AgentSource,
    event: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alert_kind: Option<AlertKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent: Option<bool>,
}

impl WireEvent {
    fn from_event(event: &NormalizedEvent) -> Self {
        Self {
            v: event.v,
            session_id: event.session_id.clone(),
            seq: event.seq,
            agent: event.agent,
            event: event.event,
            alert_kind: event.alert_kind,
            subagent: event.subagent,
        }
    }

    fn into_event(self) -> NormalizedEvent {
        NormalizedEvent {
            v: self.v,
            session_id: self.session_id,
            seq: self.seq,
            agent: self.agent,
            event: self.event,
            alert_kind: self.alert_kind,
            subagent: self.subagent,
        }
    }
}

pub fn validate_session_id(session_id: &str) -> Result<(), IpcError> {
    if session_id.is_empty() {
        return Err(IpcError::InvalidSessionId {
            reason: "session id must not be empty",
        });
    }
    if session_id.len() > MAX_SESSION_ID_LEN {
        return Err(IpcError::InvalidSessionId {
            reason: "session id is too long",
        });
    }
    if !session_id.is_ascii() {
        return Err(IpcError::InvalidSessionId {
            reason: "session id must be ASCII",
        });
    }
    let bytes = session_id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(IpcError::InvalidSessionId {
            reason: "session id must start with a letter or digit",
        });
    }
    for byte in bytes {
        if !byte.is_ascii_alphanumeric() && !ALLOWED_SESSION_ID_EXTRA.contains(byte) {
            return Err(IpcError::InvalidSessionId {
                reason: "session id contains characters illegal for a local path component",
            });
        }
    }
    if session_id.contains("..") {
        return Err(IpcError::InvalidSessionId {
            reason: "session id must not contain '..'",
        });
    }
    if session_id.ends_with('.') {
        return Err(IpcError::InvalidSessionId {
            reason: "session id must not end with '.'",
        });
    }
    let stem = session_id
        .split('.')
        .next()
        .unwrap_or(session_id)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(IpcError::InvalidSessionId {
            reason: "session id is a reserved Windows device name",
        });
    }
    Ok(())
}

pub fn validate_event(event: &NormalizedEvent) -> Result<(), IpcError> {
    if event.v != CURRENT_WIRE_VERSION {
        return Err(IpcError::UnsupportedVersion {
            found: event.v,
            expected: CURRENT_WIRE_VERSION,
        });
    }
    validate_session_id(&event.session_id)
}

pub fn encode_event_json(event: &NormalizedEvent) -> Result<String, IpcError> {
    validate_event(event)?;
    let json = serde_json::to_string(&WireEvent::from_event(event))?;
    if json.len() > MAX_WIRE_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge {
            len: json.len(),
            max: MAX_WIRE_MESSAGE_BYTES,
        });
    }
    Ok(json)
}

/// Encodes one wire event as a newline-terminated JSON frame.
pub fn encode_event_line(event: &NormalizedEvent) -> Result<Vec<u8>, IpcError> {
    let json = encode_event_json(event)?;
    let mut line = Vec::with_capacity(json.len().saturating_add(1));
    line.extend_from_slice(json.as_bytes());
    line.push(b'\n');
    Ok(line)
}

/// Decodes one newline-delimited JSON frame, trimming an optional trailing newline/CR.
pub fn decode_event_line(mut bytes: &[u8]) -> Result<NormalizedEvent, IpcError> {
    if bytes.last() == Some(&b'\n') {
        bytes = &bytes[..bytes.len().saturating_sub(1)];
    }
    if bytes.last() == Some(&b'\r') {
        bytes = &bytes[..bytes.len().saturating_sub(1)];
    }
    decode_event_payload(bytes, MAX_WIRE_MESSAGE_BYTES)
}

fn decode_event_payload(bytes: &[u8], max_bytes: usize) -> Result<NormalizedEvent, IpcError> {
    if bytes.is_empty() {
        return Err(IpcError::EmptyMessage);
    }
    if bytes.len() > max_bytes {
        return Err(IpcError::MessageTooLarge {
            len: bytes.len(),
            max: max_bytes,
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|_| IpcError::InvalidUtf8)?;
    let wire: WireEvent = serde_json::from_str(text)?;
    let event = wire.into_event();
    validate_event(&event)?;
    Ok(event)
}

/// Reads one newline-terminated frame while enforcing `max_bytes` before buffering
/// unbounded input. Returns `Ok(None)` for a clean EOF with no buffered bytes.
pub fn read_bounded_line<R: Read>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, IpcError> {
    read_bounded_line_until(reader, max_bytes, None)
}

/// Same as [`read_bounded_line`], with an optional overall deadline so a trickling
/// client cannot keep a listener worker alive indefinitely.
pub fn read_bounded_line_until<R: Read>(
    reader: &mut R,
    max_bytes: usize,
    deadline: Option<Instant>,
) -> Result<Option<Vec<u8>>, IpcError> {
    let mut line = Vec::new();
    let mut chunk = [0_u8; 512];
    let mut saw_any = false;
    let max_buffered = max_bytes.saturating_add(1);

    loop {
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return Err(IpcError::Timeout("waiting for IPC frame deadline"));
        }

        match reader.read(&mut chunk) {
            Ok(0) => {
                if !saw_any {
                    return Ok(None);
                }
                return Err(IpcError::IncompleteFrame);
            }
            Ok(read) => {
                saw_any = true;
                let data = &chunk[..read];
                if let Some(newline_index) = data.iter().position(|byte| *byte == b'\n') {
                    let mut candidate =
                        Vec::with_capacity(line.len().saturating_add(newline_index));
                    candidate.extend_from_slice(&line);
                    candidate.extend_from_slice(&data[..newline_index]);
                    if candidate.last() == Some(&b'\r') {
                        candidate.pop();
                    }
                    if candidate.len() > max_bytes {
                        return Err(IpcError::MessageTooLarge {
                            len: candidate.len(),
                            max: max_bytes,
                        });
                    }
                    return Ok(Some(candidate));
                }
                if line.len().saturating_add(read) > max_buffered {
                    return Err(IpcError::MessageTooLarge {
                        len: line.len().saturating_add(read),
                        max: max_bytes,
                    });
                }
                line.extend_from_slice(data);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(IpcError::Timeout("reading IPC frame"));
            }
            Err(source) => {
                return Err(IpcError::Io {
                    context: "reading IPC frame",
                    source,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> NormalizedEvent {
        NormalizedEvent::new(
            "gem-9a2f",
            1_798_530_425_120,
            AgentSource::Gemini,
            EventKind::TaskStarted,
        )
    }

    #[test]
    fn round_trips_every_event_kind_and_optional_field() {
        let kinds = [
            EventKind::SessionStarted,
            EventKind::TaskStarted,
            EventKind::ActivityHeartbeat,
            EventKind::SubagentStarted,
            EventKind::SubagentStopped,
            EventKind::AttentionNeeded,
            EventKind::AttentionResolved,
            EventKind::TaskCompleted,
            EventKind::TaskCancelled,
            EventKind::TaskFailed,
            EventKind::SessionEnded,
        ];

        for agent in [AgentSource::Codex, AgentSource::Gemini] {
            for kind in kinds {
                let mut event = NormalizedEvent::new("session-01", 7, agent, kind);
                event.alert_kind = Some(AlertKind::Input);
                event.subagent = Some(true);
                let line = encode_event_line(&event).expect("encodes");
                assert!(line.ends_with(b"\n"));
                let decoded = decode_event_line(&line).expect("decodes");
                assert_eq!(decoded, event);
            }
        }
    }

    #[test]
    fn serialization_omits_none_optional_fields() {
        let json = encode_event_json(&sample_event()).expect("encodes");
        assert!(!json.contains("alert_kind"));
        assert!(!json.contains("subagent"));
        assert!(json.starts_with("{\"v\":1,\"session_id\":\"gem-9a2f\""));
    }

    #[test]
    fn rejects_malformed_utf8_missing_and_unknown_fields() {
        assert!(matches!(
            decode_event_line(b""),
            Err(IpcError::EmptyMessage)
        ));
        assert!(matches!(
            decode_event_line(b"not json"),
            Err(IpcError::Json(_))
        ));
        assert!(matches!(
            decode_event_line(&[0xff, 0xfe, 0xfd]),
            Err(IpcError::InvalidUtf8)
        ));
        assert!(matches!(
            decode_event_line(br#"{"v":1,"session_id":"s","seq":1,"agent":"codex"}"#),
            Err(IpcError::Json(_))
        ));
        assert!(matches!(
            decode_event_line(
                br#"{"v":1,"session_id":"s","seq":1,"agent":"codex","event":"task_started","extra":true}"#
            ),
            Err(IpcError::Json(_))
        ));
        assert!(matches!(
            decode_event_line(
                br#"{"v":1,"session_id":"s","seq":1,"agent":"codex","event":"bogus"}"#
            ),
            Err(IpcError::Json(_))
        ));
    }

    #[test]
    fn rejects_unknown_protocol_version() {
        assert!(matches!(
            decode_event_line(
                br#"{"v":2,"session_id":"s","seq":1,"agent":"codex","event":"task_started"}"#
            ),
            Err(IpcError::UnsupportedVersion {
                found: 2,
                expected: 1
            })
        ));
        let mut event = sample_event();
        event.v = 3;
        assert!(matches!(
            encode_event_line(&event),
            Err(IpcError::UnsupportedVersion { found: 3, .. })
        ));
    }

    #[test]
    fn validates_session_ids_against_traversal_and_windows_rules() {
        for valid in ["termibble-20261229-132200-4812", "gem-9a2f", "A_b.c-1"] {
            assert!(
                validate_session_id(valid).is_ok(),
                "{valid} should be valid"
            );
        }
        for invalid in [
            "",
            "../evil",
            "a/b",
            "a\\b",
            "CON",
            "con.txt",
            "trail.",
            "with space",
            "nul",
            ".hidden",
            "..",
            &"a".repeat(MAX_SESSION_ID_LEN + 1),
        ] {
            assert!(
                validate_session_id(invalid).is_err(),
                "{invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn enforces_exact_payload_boundary_and_line_reader_cap() {
        let base = encode_event_json(&sample_event()).expect("encodes");
        let padded = format!(
            "{}{}",
            " ".repeat(MAX_WIRE_MESSAGE_BYTES - base.len()),
            base
        );
        assert_eq!(padded.len(), MAX_WIRE_MESSAGE_BYTES);
        assert!(decode_event_payload(padded.as_bytes(), MAX_WIRE_MESSAGE_BYTES).is_ok());

        let oversized = format!(" {padded}");
        assert_eq!(oversized.len(), MAX_WIRE_MESSAGE_BYTES + 1);
        assert!(matches!(
            decode_event_payload(oversized.as_bytes(), MAX_WIRE_MESSAGE_BYTES),
            Err(IpcError::MessageTooLarge { .. })
        ));

        let mut reader = std::io::Cursor::new(padded.clone().into_bytes());
        assert!(read_bounded_line(&mut reader, MAX_WIRE_MESSAGE_BYTES).is_err());

        let mut exact_line = padded.into_bytes();
        exact_line.push(b'\n');
        let mut reader = std::io::Cursor::new(exact_line);
        let line = read_bounded_line(&mut reader, MAX_WIRE_MESSAGE_BYTES)
            .expect("reads")
            .expect("frame");
        assert_eq!(line.len(), MAX_WIRE_MESSAGE_BYTES);

        let mut too_long = oversized.into_bytes();
        too_long.push(b'\n');
        let mut reader = std::io::Cursor::new(too_long);
        assert!(matches!(
            read_bounded_line(&mut reader, MAX_WIRE_MESSAGE_BYTES),
            Err(IpcError::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn read_bounded_line_handles_crlf_partial_and_eof() {
        let mut crlf = std::io::Cursor::new(b"{\"a\":1}\r\n".to_vec());
        let line = read_bounded_line(&mut crlf, 64)
            .expect("reads")
            .expect("line");
        assert_eq!(line, b"{\"a\":1}");

        let mut empty = std::io::Cursor::new(Vec::<u8>::new());
        assert!(read_bounded_line(&mut empty, 64).expect("eof").is_none());

        let mut partial = std::io::Cursor::new(b"{\"a\":".to_vec());
        assert!(matches!(
            read_bounded_line(&mut partial, 64),
            Err(IpcError::IncompleteFrame)
        ));
    }
}
