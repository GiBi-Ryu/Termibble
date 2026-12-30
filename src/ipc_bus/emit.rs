use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use crate::agent_adapters::{
    AgentSelection, EmitTranslation, HookEnv, HookTranslation, translate_emit_payload,
    translate_hook_payload,
};
use crate::core_state::{AgentSource, AlertKind, EventKind, NormalizedEvent};
use crate::ipc_bus::protocol::{
    CURRENT_WIRE_VERSION, IpcError, encode_event_line, validate_event, validate_session_id,
};
use crate::ipc_bus::{DEFAULT_CLIENT_TIMEOUT, EmitOutcome, IpcClient, TransportMode};

pub const MAX_HOOK_STDIN_BYTES: usize = 256 * 1024;
pub const DEBUG_ENV: &str = "TERMIBBLE_DEBUG";

#[derive(Debug, Clone)]
pub struct EmitOptions {
    pub agent: AgentSource,
    pub auto_detect_agent: bool,
    pub transport: TransportMode,
    pub session_override: Option<String>,
    pub session_fallback: bool,
    pub sessions_root: Option<PathBuf>,
    pub tcp_timeout: Duration,
}

impl EmitOptions {
    pub fn new(agent: AgentSource, transport: TransportMode) -> Self {
        Self {
            agent,
            auto_detect_agent: false,
            transport,
            session_override: None,
            session_fallback: false,
            sessions_root: None,
            tcp_timeout: DEFAULT_CLIENT_TIMEOUT,
        }
    }

    pub fn auto(transport: TransportMode) -> Self {
        Self {
            agent: AgentSource::Codex,
            auto_detect_agent: true,
            transport,
            session_override: None,
            session_fallback: false,
            sessions_root: None,
            tcp_timeout: DEFAULT_CLIENT_TIMEOUT,
        }
    }

    pub fn with_auto_detection(mut self, auto_detect_agent: bool) -> Self {
        self.auto_detect_agent = auto_detect_agent;
        self
    }

    pub fn with_session_override(mut self, session_override: Option<String>) -> Self {
        self.session_override = session_override;
        self
    }

    pub fn with_session_fallback(mut self, session_fallback: bool) -> Self {
        self.session_fallback = session_fallback;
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
    let env = HookEnv::with_agent_session(agent, env_session_id.map(str::to_owned));
    match translate_emit_payload(bytes, AgentSelection::Fixed(agent), now_ms, &env)? {
        EmitTranslation::Event(event) => Ok(event),
        EmitTranslation::Ignored { reason, .. } => Err(IpcError::invalid_field(
            "hook_event_name",
            reason.to_string(),
        )),
    }
}

pub fn normalize_hook_payload(
    agent: AgentSource,
    bytes: &[u8],
    now_ms: u64,
    env_session_id: Option<&str>,
) -> Result<NormalizedEvent, IpcError> {
    let env = HookEnv::with_agent_session(agent, env_session_id.map(str::to_owned));
    match translate_hook_payload(agent, bytes, now_ms, &env)? {
        HookTranslation::Event(event) => Ok(event),
        HookTranslation::Ignored(reason) => Err(IpcError::invalid_field(
            "hook_event_name",
            reason.to_string(),
        )),
    }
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
    if options.session_fallback {
        client = client.with_session_fallback(true);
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
    let selection = if options.auto_detect_agent {
        AgentSelection::Auto
    } else {
        AgentSelection::Fixed(options.agent)
    };
    let env = if options.auto_detect_agent {
        let mut env = HookEnv::from_process();
        if let Some(session_id) = env_session_id {
            if env.gemini_session_id.is_none() {
                env.gemini_session_id = Some(session_id.to_owned());
            }
            if env.codex_session_id.is_none() {
                env.codex_session_id = Some(session_id.to_owned());
            }
        }
        env
    } else {
        HookEnv::with_agent_session(options.agent, env_session_id.map(str::to_owned))
    };
    match translate_emit_payload(&bytes, selection, now_ms, &env)? {
        EmitTranslation::Event(event) => emit_event(options, &event),
        EmitTranslation::Ignored { .. } => Ok(EmitOutcome::Ignored),
    }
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
