pub mod codex_hooks;
pub mod codex_rpc;
pub mod gemini_hooks;

use std::fmt;

use serde_json::{Map, Value};

use crate::core_state::{AgentSource, AlertKind, EventKind, NormalizedEvent};
use crate::ipc_bus::protocol::{
    CURRENT_WIRE_VERSION, IpcError, decode_event_line, validate_event, validate_session_id,
};

pub const DEFAULT_GEMINI_SESSION_ID: &str = "gemini-session";
pub const DEFAULT_CODEX_SESSION_ID: &str = "codex-session";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookEnv {
    pub gemini_session_id: Option<String>,
    pub codex_session_id: Option<String>,
    pub codex_thread_id: Option<String>,
}

impl HookEnv {
    pub fn from_process() -> Self {
        Self {
            gemini_session_id: non_empty_env("GEMINI_SESSION_ID"),
            codex_session_id: non_empty_env("CODEX_SESSION_ID"),
            codex_thread_id: non_empty_env("CODEX_THREAD_ID"),
        }
    }

    pub fn gemini(&self) -> Option<&str> {
        self.gemini_session_id.as_deref()
    }

    pub fn codex(&self) -> Option<&str> {
        self.codex_session_id
            .as_deref()
            .or(self.codex_thread_id.as_deref())
    }

    pub fn session_id_for(&self, agent: AgentSource) -> Option<&str> {
        match agent {
            AgentSource::Codex => self.codex(),
            AgentSource::Gemini => self.gemini(),
        }
    }

    pub fn with_agent_session(agent: AgentSource, session_id: Option<String>) -> Self {
        let mut env = Self::default();
        match agent {
            AgentSource::Codex => env.codex_session_id = session_id,
            AgentSource::Gemini => env.gemini_session_id = session_id,
        }
        env
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentSelection {
    #[default]
    Auto,
    Fixed(AgentSource),
}

impl From<Option<AgentSource>> for AgentSelection {
    fn from(value: Option<AgentSource>) -> Self {
        match value {
            Some(agent) => Self::Fixed(agent),
            None => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    UnknownEvent,
    InformationalEvent,
}

impl fmt::Display for IgnoreReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownEvent => formatter.write_str("unrecognized hook event ignored"),
            Self::InformationalEvent => formatter.write_str("informational hook event ignored"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookTranslation {
    Event(NormalizedEvent),
    Ignored(IgnoreReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitTranslation {
    Event(NormalizedEvent),
    Ignored {
        agent: Option<AgentSource>,
        reason: IgnoreReason,
    },
}

pub fn translate_emit_payload(
    bytes: &[u8],
    selection: AgentSelection,
    now_ms: u64,
    env: &HookEnv,
) -> Result<EmitTranslation, IpcError> {
    if bytes.is_empty() {
        return Err(IpcError::EmptyMessage);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| IpcError::InvalidUtf8)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(IpcError::EmptyMessage);
    }

    let value: Value = serde_json::from_str(trimmed)?;
    let Value::Object(map) = value else {
        return Err(IpcError::invalid_field(
            "hook_event_name",
            "hook payload must be a JSON object",
        ));
    };

    if map.contains_key("v")
        && !map.contains_key("hook_event_name")
        && map.contains_key("session_id")
        && map.contains_key("agent")
        && map.contains_key("event")
    {
        let event = decode_event_line(bytes)?;
        if let AgentSelection::Fixed(agent) = selection
            && event.agent != agent
        {
            return Err(IpcError::invalid_field(
                "agent",
                "normalized payload agent does not match --agent",
            ));
        }
        return Ok(EmitTranslation::Event(event));
    }

    let agent = match selection {
        AgentSelection::Fixed(agent) => agent,
        AgentSelection::Auto => detect_hook_agent(&map, env).unwrap_or(AgentSource::Codex),
    };
    match translate_hook_object(agent, &map, now_ms, env)? {
        HookTranslation::Event(event) => Ok(EmitTranslation::Event(event)),
        HookTranslation::Ignored(reason) => Ok(EmitTranslation::Ignored {
            agent: Some(agent),
            reason,
        }),
    }
}

pub fn translate_hook_payload(
    agent: AgentSource,
    bytes: &[u8],
    now_ms: u64,
    env: &HookEnv,
) -> Result<HookTranslation, IpcError> {
    let text = std::str::from_utf8(bytes).map_err(|_| IpcError::InvalidUtf8)?;
    let value: Value = serde_json::from_str(text.trim())?;
    let Value::Object(map) = value else {
        return Err(IpcError::invalid_field(
            "hook_event_name",
            "hook payload must be a JSON object",
        ));
    };
    translate_hook_object(agent, &map, now_ms, env)
}

pub fn translate_hook_object(
    agent: AgentSource,
    map: &Map<String, Value>,
    now_ms: u64,
    env: &HookEnv,
) -> Result<HookTranslation, IpcError> {
    match agent {
        AgentSource::Codex => codex_hooks::translate(map, now_ms, env),
        AgentSource::Gemini => gemini_hooks::translate(map, now_ms, env),
    }
}

pub fn detect_hook_agent(map: &Map<String, Value>, env: &HookEnv) -> Option<AgentSource> {
    for key in ["agent", "source", "client", "agent_name"] {
        if let Some(value) = map.get(key).and_then(Value::as_str) {
            let lower = value.to_ascii_lowercase();
            if lower.contains("gemini") {
                return Some(AgentSource::Gemini);
            }
            if lower.contains("codex") {
                return Some(AgentSource::Codex);
            }
        }
    }

    if let Some(raw_name) = extract_event_name(map) {
        let canonical = canonical_event_name(raw_name);
        if is_gemini_specific_event(&canonical) {
            return Some(AgentSource::Gemini);
        }
        if is_codex_specific_event(&canonical) {
            return Some(AgentSource::Codex);
        }
    }

    const CODEX_KEYS: [&str; 10] = [
        "thread-id",
        "thread_id",
        "threadId",
        "turn-id",
        "turn_id",
        "turnId",
        "input-messages",
        "last-assistant-message",
        "last_assistant_message",
        "tool_use_id",
    ];
    if CODEX_KEYS.iter().any(|key| map.contains_key(*key)) {
        return Some(AgentSource::Codex);
    }

    const GEMINI_KEYS: [&str; 8] = [
        "prompt_response",
        "promptResponse",
        "llm_request",
        "llm_response",
        "stop_hook_active",
        "stopHookActive",
        "tool_response",
        "toolResponse",
    ];
    if GEMINI_KEYS.iter().any(|key| map.contains_key(*key)) {
        return Some(AgentSource::Gemini);
    }

    if env.gemini().is_some() && env.codex().is_none() {
        return Some(AgentSource::Gemini);
    }
    if env.codex().is_some() && env.gemini().is_none() {
        return Some(AgentSource::Codex);
    }

    if map.contains_key("hook_event_name") {
        return Some(AgentSource::Gemini);
    }
    if map.contains_key("type") || map.contains_key("event") || map.contains_key("event_name") {
        return Some(AgentSource::Codex);
    }
    None
}

fn is_gemini_specific_event(canonical: &str) -> bool {
    matches!(
        canonical,
        "beforeagent"
            | "afteragent"
            | "beforemodel"
            | "aftermodel"
            | "beforetool"
            | "aftertool"
            | "beforetoolselection"
            | "precompress"
    )
}

fn is_codex_specific_event(canonical: &str) -> bool {
    matches!(
        canonical,
        "userpromptsubmit"
            | "promptsubmitted"
            | "pretooluse"
            | "posttooluse"
            | "posttoolusefailure"
            | "posttoolusefailed"
            | "pretoolusefailure"
            | "toolusefailure"
            | "toolfailed"
            | "toolretry"
            | "toolerror"
            | "stop"
            | "stophook"
            | "taskfailed"
            | "turnfailed"
            | "turnerror"
            | "turnstarted"
            | "turncompleted"
            | "turncancelled"
            | "turnaborted"
            | "fatal"
            | "fatalerror"
            | "rpcerror"
            | "sessionerror"
            | "threadfailed"
            | "modelfailed"
            | "modelerror"
            | "requestfailed"
            | "hookerror"
            | "subagentstart"
            | "subagentstop"
            | "agentturncomplete"
            | "agentturnstart"
            | "agentturnfailed"
            | "permissionrequest"
            | "permissionrequested"
            | "execapprovalrequested"
            | "approvalrequest"
            | "approvalrequested"
            | "requestapproval"
            | "applypatchapprovalrequest"
            | "itemrequestapproval"
            | "toolapprovalrequest"
            | "execapprovalresolved"
            | "permissiondenied"
            | "permissionrejected"
            | "approvalrejected"
            | "approvaldenied"
            | "execapprovalrejected"
            | "toolpermissionrejected"
            | "execcommandbegin"
            | "execcommandend"
            | "applypatchbegin"
            | "applypatchend"
            | "collabagentspawnbegin"
            | "collabagentspawnend"
            | "premodelrequest"
            | "postmodelrequest"
            | "modelrequest"
            | "modelresponse"
            | "interrupt"
            | "interruption"
            | "threadstart"
            | "threadend"
            | "conversationstart"
            | "detach"
            | "precompact"
            | "postcompact"
            | "execapprovalbegin"
            | "execapprovalrequest"
            | "execapprovaldenied"
            | "inputrequest"
            | "inputrequested"
            | "inputrequired"
            | "userinputrequest"
            | "requestuserinput"
            | "elicitationrequest"
    )
}

pub(crate) fn extract_event_name(map: &Map<String, Value>) -> Option<&str> {
    [
        "hook_event_name",
        "event_name",
        "event",
        "type",
        "hook",
        "hook_name",
    ]
    .iter()
    .find_map(|key| map.get(*key).and_then(Value::as_str))
    .filter(|value| !value.trim().is_empty())
}

pub(crate) fn canonical_event_name(raw: &str) -> String {
    raw.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

pub(crate) fn build_hook_event(
    agent: AgentSource,
    session_id: String,
    seq: u64,
    event: EventKind,
    alert_kind: Option<AlertKind>,
    subagent: Option<bool>,
) -> Result<NormalizedEvent, IpcError> {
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

pub(crate) fn extract_session_id(
    map: &Map<String, Value>,
    payload_keys: &[&str],
    env_fallback: Option<&str>,
    default_id: &str,
) -> Result<String, IpcError> {
    if let Some(candidate) = find_string_value(map, payload_keys) {
        validate_session_id(&candidate)?;
        return Ok(candidate);
    }
    if let Some(env_value) = env_fallback.filter(|value| !value.is_empty()) {
        validate_session_id(env_value)?;
        return Ok(env_value.to_owned());
    }
    Ok(default_id.to_owned())
}

fn find_string_value(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = map.get(*key) {
            match value {
                Value::String(text) if !text.is_empty() => return Some(text.clone()),
                Value::Null => {}
                _ => {}
            }
        }
    }
    for container in ["session", "thread"] {
        if let Some(Value::Object(nested)) = map.get(container) {
            for key in keys {
                if let Some(Value::String(text)) = nested.get(*key)
                    && !text.is_empty()
                {
                    return Some(text.clone());
                }
            }
            if let Some(Value::String(text)) = nested.get("id")
                && !text.is_empty()
            {
                return Some(text.clone());
            }
        }
    }
    None
}

pub(crate) fn extract_seq(map: &Map<String, Value>, now_ms: u64) -> u64 {
    const SEQ_KEYS: [&str; 2] = ["seq", "sequence"];
    for key in SEQ_KEYS {
        if let Some(value) = map.get(key).and_then(value_as_u64) {
            return value;
        }
    }
    const MS_KEYS: [&str; 3] = ["timestamp_ms", "timestampMs", "ts_ms"];
    for key in MS_KEYS {
        if let Some(value) = map.get(key).and_then(value_as_u64) {
            return value;
        }
    }
    for key in ["timestamp", "ts", "created_at_ms", "createdAtMs"] {
        if let Some(value) = map.get(key) {
            if let Some(number) = value_as_u64(value) {
                return number;
            }
            if let Some(text) = value.as_str()
                && let Some(parsed) = parse_timestamp_ms(text)
            {
                return parsed;
            }
        }
    }
    now_ms
}

fn value_as_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<u64>().ok())
    })
}

fn parse_timestamp_ms(raw: &str) -> Option<u64> {
    let text = raw.trim();
    if let Ok(number) = text.parse::<u64>() {
        return Some(number);
    }
    let bytes = text.as_bytes();
    if bytes.len() < 20 || !text.ends_with('Z') {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: u32 = text.get(5..7)?.parse().ok()?;
    let day: u32 = text.get(8..10)?.parse().ok()?;
    let hour: u64 = text.get(11..13)?.parse().ok()?;
    let minute: u64 = text.get(14..16)?.parse().ok()?;
    let second: u64 = text.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour >= 24
        || minute >= 60
        || second > 60
    {
        return None;
    }
    let mut millis = 0_u64;
    let rest = text.get(19..text.len().saturating_sub(1))?;
    if !rest.is_empty() {
        let fraction = rest.strip_prefix('.')?;
        if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let mut digits = fraction.chars().take(3).collect::<String>();
        while digits.len() < 3 {
            digits.push('0');
        }
        millis = digits.parse().ok()?;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let seconds = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    seconds.checked_mul(1_000)?.checked_add(millis)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = (adjusted_year - era * 400) as u64;
    let month_prime = if month > 2 { month - 3 } else { month + 9 } as u64;
    let day_of_year = (153 * month_prime + 2) / 5 + u64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era as i64 - 719_468
}

pub(crate) fn has_error_indicator(map: &Map<String, Value>) -> bool {
    if map.get("is_error").and_then(Value::as_bool) == Some(true)
        || map.get("isError").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if map.get("error").is_some_and(value_is_truthy) {
        return true;
    }
    if map
        .get("errors")
        .is_some_and(|value| matches!(value, Value::Array(items) if !items.is_empty()))
    {
        return true;
    }
    for key in ["status", "outcome", "state"] {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("error") || lower.contains("fail") {
                return true;
            }
        }
    }
    false
}

pub(crate) fn notification_indicates_error(map: &Map<String, Value>) -> bool {
    for key in ["alert_kind", "alertKind"] {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("error") {
                return true;
            }
            if lower.contains("input") {
                return false;
            }
        }
    }
    if has_error_indicator(map) {
        return true;
    }

    let structured_keys = [
        "notification_type",
        "notificationType",
        "type",
        "level",
        "severity",
        "category",
    ];
    let mut saw_known_non_error = false;
    for key in structured_keys {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("error")
                || lower.contains("fail")
                || lower.contains("fatal")
                || lower.contains("crash")
                || lower.contains("denied")
                || lower.contains("rejected")
                || lower.contains("blocked")
            {
                return true;
            }
            if lower.contains("permission")
                || lower.contains("idle")
                || lower.contains("prompt")
                || lower.contains("warning")
                || lower.contains("info")
            {
                saw_known_non_error = true;
            }
        }
    }
    if saw_known_non_error {
        return false;
    }

    for key in ["message", "reason"] {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("error")
                || lower.contains("fail")
                || lower.contains("crash")
                || lower.contains("fatal")
                || lower.contains("denied")
            {
                return true;
            }
        }
    }
    false
}

fn value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) | Value::Number(_) => true,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

pub(crate) fn payload_bool(map: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| map.get(*key).and_then(Value::as_bool))
}

/// Returns true only for an explicit negative approval/permission decision.
/// Missing fields and unrelated payload text never imply a denial.
pub(crate) fn is_explicit_denial(map: &Map<String, Value>) -> bool {
    const TEXT_DECISION_KEYS: [&str; 8] = [
        "decision",
        "verdict",
        "approval",
        "permission",
        "resolution",
        "result",
        "outcome",
        "status",
    ];
    const BOOLEAN_APPROVAL_KEYS: [&str; 3] = ["approved", "allowed", "granted"];

    for key in BOOLEAN_APPROVAL_KEYS {
        if map.get(key).and_then(Value::as_bool) == Some(false) {
            return true;
        }
    }
    for key in TEXT_DECISION_KEYS {
        let Some(value) = map.get(key) else {
            continue;
        };
        if let Some(text) = value.as_str() {
            let canonical = canonical_event_name(text);
            if matches!(
                canonical.as_str(),
                "deny"
                    | "denied"
                    | "reject"
                    | "rejected"
                    | "decline"
                    | "declined"
                    | "block"
                    | "blocked"
                    | "refuse"
                    | "refused"
                    | "notapproved"
                    | "notallowed"
                    | "notgranted"
            ) || canonical.contains("denied")
                || canonical.contains("rejected")
                || canonical.contains("disallowed")
                || canonical.contains("declined")
            {
                return true;
            }
        }
        if let Value::Object(nested) = value
            && nested
                .get("decision")
                .and_then(Value::as_str)
                .is_some_and(|text| {
                    let canonical = canonical_event_name(text);
                    matches!(
                        canonical.as_str(),
                        "deny" | "denied" | "reject" | "rejected" | "decline" | "declined"
                    )
                })
        {
            return true;
        }
    }
    false
}
