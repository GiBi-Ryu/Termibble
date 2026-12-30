use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::core_state::{AgentSource, AlertKind, EventKind, NormalizedEvent};
use crate::ipc_bus::protocol::{
    CURRENT_WIRE_VERSION, IpcError, decode_event_line, encode_event_line, validate_event,
    validate_session_id,
};
use crate::ipc_bus::{DEFAULT_CLIENT_TIMEOUT, EmitOutcome, IpcClient, TransportMode};

pub const MAX_HOOK_STDIN_BYTES: usize = 256 * 1024;
pub const DEBUG_ENV: &str = "TERMIBBLE_DEBUG";

#[derive(Debug, Clone)]
pub struct EmitOptions {
    pub agent: AgentSource,
    pub transport: TransportMode,
    pub session_override: Option<String>,
    pub sessions_root: Option<PathBuf>,
    pub tcp_timeout: Duration,
}

impl EmitOptions {
    pub fn new(agent: AgentSource, transport: TransportMode) -> Self {
        Self {
            agent,
            transport,
            session_override: None,
            sessions_root: None,
            tcp_timeout: DEFAULT_CLIENT_TIMEOUT,
        }
    }

    pub fn with_session_override(mut self, session_override: Option<String>) -> Self {
        self.session_override = session_override;
        self
    }

    pub fn with_sessions_root(mut self, sessions_root: Option<PathBuf>) -> Self {
        self.sessions_root = sessions_root;
        self
    }
}

pub fn read_stdin_bounded<R: Read>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, IpcError> {
    let mut buffer = Vec::new();
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut buffer)
        .map_err(|source| IpcError::io("reading hook stdin", source))?;
    if buffer.len() > max_bytes {
        return Err(IpcError::MessageTooLarge {
            len: buffer.len(),
            max: max_bytes,
        });
    }
    Ok(buffer)
}

pub fn build_direct_event(
    agent: AgentSource,
    session_id: &str,
    seq: u64,
    event: EventKind,
    alert_kind: Option<AlertKind>,
) -> Result<NormalizedEvent, IpcError> {
    validate_session_id(session_id)?;
    let normalized = NormalizedEvent {
        v: CURRENT_WIRE_VERSION,
        session_id: session_id.to_owned(),
        seq,
        agent,
        event,
        alert_kind,
        subagent: None,
    };
    validate_event(&normalized)?;
    Ok(normalized)
}

/// Parses either a pre-normalized Termibble wire event or a raw hook payload.
pub fn prepare_event_from_payload(
    agent: AgentSource,
    bytes: &[u8],
    now_ms: u64,
    env_session_id: Option<&str>,
) -> Result<NormalizedEvent, IpcError> {
    if bytes.is_empty() {
        return Err(IpcError::EmptyMessage);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| IpcError::InvalidUtf8)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(IpcError::EmptyMessage);
    }

    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
        && (map.contains_key("hook_event_name") || !map.contains_key("v"))
    {
        return normalize_hook_object(agent, &map, now_ms, env_session_id);
    }

    let event = decode_event_line(bytes)?;
    if event.agent != agent {
        return Err(IpcError::invalid_field(
            "agent",
            "normalized payload agent does not match --agent",
        ));
    }
    Ok(event)
}

pub fn normalize_hook_payload(
    agent: AgentSource,
    bytes: &[u8],
    now_ms: u64,
    env_session_id: Option<&str>,
) -> Result<NormalizedEvent, IpcError> {
    let text = std::str::from_utf8(bytes).map_err(|_| IpcError::InvalidUtf8)?;
    let value: Value = serde_json::from_str(text.trim())?;
    let Value::Object(map) = value else {
        return Err(IpcError::invalid_field(
            "hook_event_name",
            "hook payload must be a JSON object",
        ));
    };
    normalize_hook_object(agent, &map, now_ms, env_session_id)
}

fn normalize_hook_object(
    agent: AgentSource,
    map: &Map<String, Value>,
    now_ms: u64,
    env_session_id: Option<&str>,
) -> Result<NormalizedEvent, IpcError> {
    let raw_name = map
        .get("hook_event_name")
        .and_then(Value::as_str)
        .or_else(|| map.get("event_name").and_then(Value::as_str))
        .or_else(|| map.get("event").and_then(Value::as_str))
        .or_else(|| map.get("type").and_then(Value::as_str))
        .ok_or_else(|| IpcError::invalid_field("hook_event_name", "missing hook event name"))?;
    let canonical = canonical_event_name(raw_name);
    let error_indicated = has_error_indicator(map);
    let event = match canonical.as_str() {
        "sessionstart" | "sessionstarted" => EventKind::SessionStarted,
        "beforeagent" | "userpromptsubmit" | "promptsubmit" | "taskstarted" => {
            EventKind::TaskStarted
        }
        "beforemodel" | "beforetool" | "aftertool" | "aftermodel" | "pretooluse"
        | "posttooluse" | "activityheartbeat" | "heartbeat" => EventKind::ActivityHeartbeat,
        "subagentstart" | "subagentstarted" => EventKind::SubagentStarted,
        "subagentstop" | "subagentstopped" => EventKind::SubagentStopped,
        "notification" | "permissionrequest" | "elicitation" | "attentionneeded" => {
            EventKind::AttentionNeeded
        }
        "attentionresolved" => EventKind::AttentionResolved,
        "afteragent" | "stop" | "taskcompleted" => {
            if error_indicated {
                EventKind::TaskFailed
            } else {
                EventKind::TaskCompleted
            }
        }
        "agenterror" | "error" | "stopfailure" | "taskfailed" => EventKind::TaskFailed,
        "cancel" | "taskcanceled" | "taskcancelled" => EventKind::TaskCancelled,
        "sessionend" | "sessionended" => EventKind::SessionEnded,
        _ => {
            let mut preview = raw_name.chars().take(48).collect::<String>();
            if raw_name.chars().count() > 48 {
                preview.push_str("...");
            }
            return Err(IpcError::invalid_field(
                "hook_event_name",
                format!("unrecognized event '{preview}'"),
            ));
        }
    };

    let session_id = map
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or(env_session_id.filter(|value| !value.is_empty()))
        .unwrap_or(match agent {
            AgentSource::Codex => "codex-session",
            AgentSource::Gemini => "gemini-session",
        })
        .to_owned();
    validate_session_id(&session_id)?;

    let seq = map
        .get("seq")
        .and_then(Value::as_u64)
        .or_else(|| map.get("timestamp_ms").and_then(Value::as_u64))
        .unwrap_or(now_ms);

    let alert_kind = match event {
        EventKind::AttentionNeeded => {
            let explicit = map
                .get("alert_kind")
                .and_then(Value::as_str)
                .map(|value| value.eq_ignore_ascii_case("error"))
                .map(|is_error| {
                    if is_error {
                        AlertKind::Error
                    } else {
                        AlertKind::Input
                    }
                });
            Some(explicit.unwrap_or_else(|| {
                if notification_indicates_error(map) {
                    AlertKind::Error
                } else {
                    AlertKind::Input
                }
            }))
        }
        EventKind::TaskFailed => Some(AlertKind::Error),
        _ => None,
    };
    let subagent = map.get("subagent").and_then(Value::as_bool);

    let normalized = NormalizedEvent {
        v: CURRENT_WIRE_VERSION,
        session_id,
        seq,
        agent,
        event,
        alert_kind,
        subagent,
    };
    validate_event(&normalized)?;
    Ok(normalized)
}

fn canonical_event_name(raw: &str) -> String {
    raw.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn has_error_indicator(map: &Map<String, Value>) -> bool {
    if map.get("is_error").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(error) = map.get("error") {
        match error {
            Value::Null | Value::Bool(false) => {}
            Value::Bool(true) | Value::Number(_) => return true,
            Value::String(text) => {
                if !text.is_empty() {
                    return true;
                }
            }
            Value::Array(items) => {
                if !items.is_empty() {
                    return true;
                }
            }
            Value::Object(fields) => {
                if !fields.is_empty() {
                    return true;
                }
            }
        }
    }
    if let Some(status) = map.get("status").and_then(Value::as_str) {
        let lower = status.to_ascii_lowercase();
        if lower.contains("error") || lower.contains("fail") {
            return true;
        }
    }
    false
}

fn notification_indicates_error(map: &Map<String, Value>) -> bool {
    const KEYS: [&str; 6] = [
        "notification_type",
        "type",
        "level",
        "severity",
        "message",
        "reason",
    ];
    for key in KEYS {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("error") || lower.contains("fail") || lower.contains("crash") {
                return true;
            }
        }
    }
    false
}

pub fn emit_event(options: &EmitOptions, event: &NormalizedEvent) -> Result<EmitOutcome, IpcError> {
    validate_event(event)?;
    let mut client = IpcClient::new(options.transport).with_tcp_timeout(options.tcp_timeout);
    if let Some(sessions_root) = &options.sessions_root {
        client = client.with_sessions_root(sessions_root.clone());
    }
    if let Some(session_override) = &options.session_override {
        client = client.with_session(session_override.clone());
    }
    client.send(event)
}

pub fn emit_stdin_payload<R: Read>(
    options: &EmitOptions,
    reader: &mut R,
    now_ms: u64,
    env_session_id: Option<&str>,
) -> Result<EmitOutcome, IpcError> {
    let bytes = read_stdin_bounded(reader, MAX_HOOK_STDIN_BYTES)?;
    let event = prepare_event_from_payload(options.agent, &bytes, now_ms, env_session_id)?;
    emit_event(options, &event)
}

/// Kept for compatibility with callers that want an encoded wire line.
pub fn encode_normalized_event(event: &NormalizedEvent) -> Result<Vec<u8>, IpcError> {
    encode_event_line(event)
}

pub fn debug_enabled_from_env() -> bool {
    std::env::var(DEBUG_ENV).is_ok_and(|value| !value.is_empty() && value != "0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_stdin_with_hard_cap() {
        let mut small = std::io::Cursor::new(vec![b'a'; 10]);
        assert_eq!(
            read_stdin_bounded(&mut small, 10)
                .expect("within cap")
                .len(),
            10
        );
        let mut over = std::io::Cursor::new(vec![b'a'; 11]);
        assert!(matches!(
            read_stdin_bounded(&mut over, 10),
            Err(IpcError::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn normalizes_gemini_hook_payloads() {
        let event = prepare_event_from_payload(
            AgentSource::Gemini,
            br#"{"hook_event_name":"BeforeAgent","session_id":"gem-1"}"#,
            1_000,
            None,
        )
        .expect("normalizes");
        assert_eq!(event.event, EventKind::TaskStarted);
        assert_eq!(event.agent, AgentSource::Gemini);
        assert_eq!(event.session_id, "gem-1");
        assert_eq!(event.seq, 1_000);

        let notification = prepare_event_from_payload(
            AgentSource::Gemini,
            br#"{"hook_event_name":"Notification","level":"error","session_id":"gem-1"}"#,
            1_000,
            None,
        )
        .expect("normalizes notification");
        assert_eq!(notification.event, EventKind::AttentionNeeded);
        assert_eq!(notification.alert_kind, Some(AlertKind::Error));

        let failed = prepare_event_from_payload(
            AgentSource::Gemini,
            br#"{"hook_event_name":"AfterAgent","error":"rate limited"}"#,
            5_000,
            Some("env-session"),
        )
        .expect("normalizes failure");
        assert_eq!(failed.event, EventKind::TaskFailed);
        assert_eq!(failed.alert_kind, Some(AlertKind::Error));
        assert_eq!(failed.session_id, "env-session");
        assert_eq!(failed.seq, 5_000);
    }

    #[test]
    fn accepts_normalized_wire_event_and_rejects_agent_mismatch() {
        let event = NormalizedEvent::new("s-1", 9, AgentSource::Codex, EventKind::TaskStarted);
        let line = encode_event_line(&event).expect("encodes");
        let parsed = prepare_event_from_payload(AgentSource::Codex, &line, 0, None)
            .expect("accepts wire event");
        assert_eq!(parsed, event);
        assert!(prepare_event_from_payload(AgentSource::Gemini, &line, 0, None).is_err());
    }

    #[test]
    fn rejects_malformed_hook_payloads_without_panicking() {
        assert!(prepare_event_from_payload(AgentSource::Codex, b"not-json", 0, None).is_err());
        assert!(
            prepare_event_from_payload(
                AgentSource::Codex,
                br#"{"hook_event_name":"SomethingUnknown"}"#,
                0,
                None
            )
            .is_err()
        );
        assert!(
            prepare_event_from_payload(
                AgentSource::Codex,
                br#"{"hook_event_name":"BeforeAgent","session_id":"../bad"}"#,
                0,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn builds_direct_events_with_validation() {
        let event = build_direct_event(
            AgentSource::Gemini,
            "cli-session",
            42,
            EventKind::AttentionNeeded,
            Some(AlertKind::Input),
        )
        .expect("valid event");
        assert_eq!(event.seq, 42);
        assert!(
            build_direct_event(
                AgentSource::Gemini,
                "../bad",
                1,
                EventKind::TaskStarted,
                None
            )
            .is_err()
        );
    }
}
