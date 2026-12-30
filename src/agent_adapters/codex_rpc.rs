use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::core_state::{AgentSource, AlertKind, EventKind, NormalizedEvent};
use crate::ipc_bus::protocol::{
    CURRENT_WIRE_VERSION, IpcError, validate_event, validate_session_id,
};
use crate::ipc_bus::session::now_unix_ms;

use super::{DEFAULT_CODEX_SESSION_ID, HookEnv, has_error_indicator};

pub const MAX_RPC_LINE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_RPC_CHANNEL_CAPACITY: usize = 256;
pub const DEFAULT_RPC_UI_CHANNEL_CAPACITY: usize = 256;
pub const RPC_CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);
const UNKNOWN_EXIT_CODE: i32 = i32::MIN;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
}

impl RpcErrorObject {
    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Object(map) => {
                let code = map.get("code").and_then(Value::as_i64).unwrap_or(-32_000);
                let message = map
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("RPC error");
                Self {
                    code,
                    message: sanitize_diagnostic(message),
                }
            }
            Value::String(text) => Self {
                code: -32_000,
                message: sanitize_diagnostic(text),
            },
            _ => Self {
                code: -32_000,
                message: "RPC error".to_owned(),
            },
        }
    }
}

fn sanitize_diagnostic(text: &str) -> String {
    const LIMIT: usize = 240;
    let mut output = text.chars().take(LIMIT).collect::<String>();
    if text.chars().count() > LIMIT {
        output.push_str("...");
    }
    output
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsonRpcMessage {
    Request {
        id: Value,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response {
        id: Value,
        result: Option<Value>,
        error: Option<RpcErrorObject>,
    },
}

impl JsonRpcMessage {
    pub fn request(id: Value, method: impl Into<String>, params: Option<Value>) -> Self {
        Self::Request {
            id,
            method: method.into(),
            params,
        }
    }

    pub fn notification(method: impl Into<String>, params: Option<Value>) -> Self {
        Self::Notification {
            method: method.into(),
            params,
        }
    }

    pub fn success_response(id: Value, result: Value) -> Self {
        Self::Response {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error_response(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self::Response {
            id,
            result: None,
            error: Some(RpcErrorObject {
                code,
                message: sanitize_diagnostic(&message.into()),
            }),
        }
    }

    pub fn encode_json(&self) -> Result<String, IpcError> {
        let mut map = Map::new();
        map.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        match self {
            Self::Request { id, method, params } => {
                map.insert("id".to_owned(), id.clone());
                map.insert("method".to_owned(), Value::String(method.clone()));
                if let Some(params) = params {
                    map.insert("params".to_owned(), params.clone());
                }
            }
            Self::Notification { method, params } => {
                map.insert("method".to_owned(), Value::String(method.clone()));
                if let Some(params) = params {
                    map.insert("params".to_owned(), params.clone());
                }
            }
            Self::Response { id, result, error } => {
                map.insert("id".to_owned(), id.clone());
                if let Some(error) = error {
                    map.insert(
                        "error".to_owned(),
                        json!({
                            "code": error.code,
                            "message": error.message,
                        }),
                    );
                } else {
                    map.insert("result".to_owned(), result.clone().unwrap_or(Value::Null));
                }
            }
        }
        let json = serde_json::to_string(&Value::Object(map))?;
        if json.len() > MAX_RPC_LINE_BYTES {
            return Err(IpcError::MessageTooLarge {
                len: json.len(),
                max: MAX_RPC_LINE_BYTES,
            });
        }
        Ok(json)
    }

    pub fn encode_line(&self) -> Result<Vec<u8>, IpcError> {
        let json = self.encode_json()?;
        let mut line = Vec::with_capacity(json.len().saturating_add(1));
        line.extend_from_slice(json.as_bytes());
        line.push(b'\n');
        Ok(line)
    }

    pub fn decode_line(mut line: &[u8]) -> Result<Self, IpcError> {
        if line.last() == Some(&b'\n') {
            line = &line[..line.len().saturating_sub(1)];
        }
        if line.last() == Some(&b'\r') {
            line = &line[..line.len().saturating_sub(1)];
        }
        if line.is_empty() {
            return Err(IpcError::EmptyMessage);
        }
        if line.len() > MAX_RPC_LINE_BYTES {
            return Err(IpcError::MessageTooLarge {
                len: line.len(),
                max: MAX_RPC_LINE_BYTES,
            });
        }
        let text = std::str::from_utf8(line).map_err(|_| IpcError::InvalidUtf8)?;
        let value: Value = serde_json::from_str(text)?;
        let Value::Object(map) = value else {
            return Err(IpcError::invalid_field(
                "jsonrpc",
                "RPC frame must be a JSON object",
            ));
        };

        if let Some(method_value) = map.get("method") {
            let method = method_value
                .as_str()
                .filter(|method| !method.is_empty())
                .ok_or_else(|| IpcError::invalid_field("method", "must be a non-empty string"))?
                .to_owned();
            let params = map.get("params").cloned();
            return match map.get("id").filter(|id| !id.is_null()).cloned() {
                Some(id) => {
                    validate_rpc_id(&id)?;
                    Ok(Self::Request { id, method, params })
                }
                None => Ok(Self::Notification { method, params }),
            };
        }

        let id = map
            .get("id")
            .cloned()
            .ok_or_else(|| IpcError::invalid_field("id", "response requires an id"))?;
        validate_rpc_id(&id)?;
        let error = match map.get("error") {
            Some(value) if !value.is_null() => Some(RpcErrorObject::from_value(value)),
            _ => None,
        };
        let result = map.get("result").cloned();
        if error.is_none() && result.is_none() {
            return Err(IpcError::invalid_field(
                "result",
                "response requires result or error",
            ));
        }
        Ok(Self::Response { id, result, error })
    }
}

fn validate_rpc_id(id: &Value) -> Result<(), IpcError> {
    if id.is_string() || id.is_number() || id.is_null() {
        Ok(())
    } else {
        Err(IpcError::invalid_field(
            "id",
            "JSON-RPC id must be a string, number, or null",
        ))
    }
}

pub fn build_initialize_request(id: Value) -> JsonRpcMessage {
    JsonRpcMessage::request(
        id,
        "initialize",
        Some(json!({
            "clientInfo": {
                "name": "termibble",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {},
        })),
    )
}

pub fn build_initialized_notification() -> JsonRpcMessage {
    JsonRpcMessage::notification("initialized", None)
}

pub fn build_thread_start_request(id: Value, cwd: Option<&str>) -> JsonRpcMessage {
    let mut params = Map::new();
    if let Some(cwd) = cwd {
        params.insert("cwd".to_owned(), Value::String(cwd.to_owned()));
    }
    JsonRpcMessage::request(id, "thread/start", Some(Value::Object(params)))
}

pub fn build_turn_start_request(id: Value, thread_id: &str, prompt: &str) -> JsonRpcMessage {
    JsonRpcMessage::request(
        id,
        "turn/start",
        Some(json!({
            "threadId": thread_id,
            "input": [{
                "type": "text",
                "text": prompt,
            }],
        })),
    )
}

pub fn build_turn_cancel_request(id: Value, thread_id: &str) -> JsonRpcMessage {
    JsonRpcMessage::request(
        id,
        "turn/cancel",
        Some(json!({
            "threadId": thread_id,
        })),
    )
}

pub fn build_success_response(id: Value, result: Value) -> JsonRpcMessage {
    JsonRpcMessage::success_response(id, result)
}

pub fn build_error_response(id: Value, code: i64, message: &str) -> JsonRpcMessage {
    JsonRpcMessage::error_response(id, code, message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcTranslation {
    Event(NormalizedEvent),
    Ignored,
}

impl RpcTranslation {
    pub fn into_event(self) -> Option<NormalizedEvent> {
        match self {
            Self::Event(event) => Some(event),
            Self::Ignored => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CodexRpcUiEvent {
    TranscriptDelta {
        stream: String,
        text: String,
    },
    TranscriptLine(String),
    ApprovalRequest {
        request_id: Value,
        method: String,
        summary: String,
    },
    SessionIdChanged(String),
    ChildExited {
        code: Option<i32>,
        success: bool,
    },
}

#[derive(Debug, Clone)]
pub struct CodexRpcTranslator {
    session_id: String,
    last_seq: u64,
    pending_requests: BTreeMap<String, String>,
    pending_attention: BTreeSet<String>,
    child_exit_reported: bool,
}

impl Default for CodexRpcTranslator {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexRpcTranslator {
    pub fn new() -> Self {
        Self::with_session_id(DEFAULT_CODEX_SESSION_ID)
    }

    pub fn with_session_id(session_id: impl Into<String>) -> Self {
        let candidate = session_id.into();
        let session_id = if validate_session_id(&candidate).is_ok() {
            candidate
        } else {
            DEFAULT_CODEX_SESSION_ID.to_owned()
        };
        Self {
            session_id,
            last_seq: 0,
            pending_requests: BTreeMap::new(),
            pending_attention: BTreeSet::new(),
            child_exit_reported: false,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn set_session_id(&mut self, session_id: &str) -> Result<(), IpcError> {
        validate_session_id(session_id)?;
        self.session_id = session_id.to_owned();
        Ok(())
    }

    pub fn translate_inbound(&mut self, message: &JsonRpcMessage, now_ms: u64) -> RpcTranslation {
        self.adopt_session_id(message);
        match message {
            JsonRpcMessage::Request { id, method, .. } => {
                if is_approval_or_input_method(&canonical_method(method)) {
                    self.pending_attention.insert(id_key(id));
                    self.emit(
                        EventKind::AttentionNeeded,
                        Some(AlertKind::Input),
                        None,
                        now_ms,
                    )
                } else {
                    RpcTranslation::Ignored
                }
            }
            JsonRpcMessage::Notification { method, params } => {
                self.translate_notification(method, params.as_ref(), now_ms)
            }
            JsonRpcMessage::Response { id, result, error } => {
                let pending_method = self.pending_requests.remove(&id_key(id));
                if error.is_some() {
                    return self.emit(EventKind::TaskFailed, Some(AlertKind::Error), None, now_ms);
                }
                if let Some(method) = pending_method {
                    return match method.as_str() {
                        "threadstart" => self.emit(EventKind::SessionStarted, None, None, now_ms),
                        _ => RpcTranslation::Ignored,
                    };
                }
                if result.as_ref().is_some_and(result_starts_thread) {
                    return self.emit(EventKind::SessionStarted, None, None, now_ms);
                }
                RpcTranslation::Ignored
            }
        }
    }

    pub fn translate_outbound(&mut self, message: &JsonRpcMessage, now_ms: u64) -> RpcTranslation {
        self.adopt_session_id(message);
        match message {
            JsonRpcMessage::Request { id, method, .. } => {
                let canonical = canonical_method(method);
                self.pending_requests.insert(id_key(id), canonical.clone());
                if canonical.contains("turncancel")
                    || canonical.contains("taskcancel")
                    || canonical == "cancel"
                    || canonical.contains("interrupt")
                {
                    self.emit(EventKind::TaskCancelled, None, None, now_ms)
                } else if canonical.contains("turnstart")
                    || canonical.contains("taskstart")
                    || canonical == "userpromptsubmit"
                {
                    self.emit(EventKind::TaskStarted, None, None, now_ms)
                } else {
                    RpcTranslation::Ignored
                }
            }
            JsonRpcMessage::Notification { .. } => RpcTranslation::Ignored,
            JsonRpcMessage::Response { id, .. } => {
                if self.pending_attention.remove(&id_key(id)) {
                    self.emit(EventKind::AttentionResolved, None, None, now_ms)
                } else {
                    RpcTranslation::Ignored
                }
            }
        }
    }

    pub fn translate_child_exit(&mut self, success: bool, now_ms: u64) -> RpcTranslation {
        if self.child_exit_reported {
            return RpcTranslation::Ignored;
        }
        self.child_exit_reported = true;
        if success {
            self.emit(EventKind::SessionEnded, None, None, now_ms)
        } else {
            self.emit(EventKind::TaskFailed, Some(AlertKind::Error), None, now_ms)
        }
    }

    fn translate_notification(
        &mut self,
        method: &str,
        params: Option<&Value>,
        now_ms: u64,
    ) -> RpcTranslation {
        let canonical = canonical_method(method);

        if is_subagent_method(&canonical, params) {
            if contains_any(&canonical, &["stop", "end", "finish", "complete"]) {
                return self.emit(EventKind::SubagentStopped, None, Some(false), now_ms);
            }
            if contains_any(&canonical, &["start", "begin", "spawn", "created"]) {
                return self.emit(EventKind::SubagentStarted, None, Some(true), now_ms);
            }
        }

        if is_approval_or_input_method(&canonical) {
            return self.emit(
                EventKind::AttentionNeeded,
                Some(AlertKind::Input),
                None,
                now_ms,
            );
        }
        if canonical.contains("attentionresolved") || canonical.contains("approvalresolved") {
            return self.emit(EventKind::AttentionResolved, None, None, now_ms);
        }
        if canonical.contains("turncancel")
            || canonical.contains("taskcancel")
            || canonical == "cancel"
            || canonical.contains("interrupt")
        {
            return self.emit(EventKind::TaskCancelled, None, None, now_ms);
        }
        if canonical.contains("turnfail")
            || canonical.contains("taskfail")
            || canonical.contains("stopfailure")
            || canonical.contains("agenterror")
            || canonical == "error"
            || canonical.ends_with("error")
            || canonical.contains("rpcerror")
        {
            return self.emit(EventKind::TaskFailed, Some(AlertKind::Error), None, now_ms);
        }
        if canonical.contains("turncomplete")
            || canonical.contains("taskcomplete")
            || canonical.contains("agentturncomplete")
        {
            if params_indicate_error(params) {
                return self.emit(EventKind::TaskFailed, Some(AlertKind::Error), None, now_ms);
            }
            return self.emit(EventKind::TaskCompleted, None, None, now_ms);
        }
        if canonical.contains("turnstarted")
            || canonical == "turnstart"
            || canonical.contains("taskstarted")
            || canonical.contains("agentturnstart")
        {
            return self.emit(EventKind::TaskStarted, None, None, now_ms);
        }
        if canonical.contains("sessionstart")
            || canonical.contains("threadstarted")
            || canonical == "threadstart"
        {
            return self.emit(EventKind::SessionStarted, None, None, now_ms);
        }
        if canonical.contains("sessionend") || canonical.contains("threadended") {
            return self.emit(EventKind::SessionEnded, None, None, now_ms);
        }
        if canonical.contains("initializ") {
            return RpcTranslation::Ignored;
        }
        if contains_any(
            &canonical,
            &[
                "delta",
                "chunk",
                "output",
                "diff",
                "tool",
                "assistant",
                "reasoning",
                "message",
                "progress",
                "heartbeat",
                "update",
                "item",
                "exec",
                "command",
                "patch",
                "plan",
                "token",
                "stream",
            ],
        ) {
            return self.emit(EventKind::ActivityHeartbeat, None, None, now_ms);
        }
        RpcTranslation::Ignored
    }

    fn adopt_session_id(&mut self, message: &JsonRpcMessage) {
        let candidate = match message {
            JsonRpcMessage::Request { params, .. }
            | JsonRpcMessage::Notification { params, .. } => {
                params.as_ref().and_then(extract_rpc_session_id)
            }
            JsonRpcMessage::Response { result, .. } => {
                result.as_ref().and_then(extract_rpc_session_id)
            }
        };
        if let Some(candidate) = candidate {
            self.session_id = candidate;
        }
    }

    fn emit(
        &mut self,
        event: EventKind,
        alert_kind: Option<AlertKind>,
        subagent: Option<bool>,
        now_ms: u64,
    ) -> RpcTranslation {
        let seq = if now_ms > self.last_seq {
            now_ms
        } else {
            self.last_seq.saturating_add(1)
        };
        self.last_seq = seq;
        let normalized = NormalizedEvent {
            v: CURRENT_WIRE_VERSION,
            session_id: self.session_id.clone(),
            seq,
            agent: AgentSource::Codex,
            event,
            alert_kind,
            subagent,
        };
        match validate_event(&normalized) {
            Ok(()) => RpcTranslation::Event(normalized),
            Err(_) => RpcTranslation::Ignored,
        }
    }
}

fn canonical_method(method: &str) -> String {
    method
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_owned())
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn is_approval_or_input_method(canonical: &str) -> bool {
    contains_any(
        canonical,
        &[
            "approval",
            "requestuserinput",
            "requestinput",
            "elicitation",
            "permissionrequest",
            "toolpermission",
        ],
    )
}

fn is_subagent_method(canonical: &str, params: Option<&Value>) -> bool {
    if canonical.contains("subagent") || canonical.contains("collabagent") {
        return true;
    }
    let Some(Value::Object(map)) = params else {
        return false;
    };
    if let Some(Value::Object(item)) = map.get("item")
        && let Some(kind) = item.get("type").and_then(Value::as_str)
    {
        return kind.to_ascii_lowercase().contains("subagent");
    }
    map.get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.to_ascii_lowercase().contains("subagent"))
}

fn params_indicate_error(params: Option<&Value>) -> bool {
    let Some(Value::Object(map)) = params else {
        return false;
    };
    if has_error_indicator(map) {
        return true;
    }
    if let Some(Value::Object(turn)) = map.get("turn")
        && has_error_indicator(turn)
    {
        return true;
    }
    if let Some(Value::Object(turn)) = map.get("turn")
        && let Some(status) = turn.get("status").and_then(Value::as_str)
    {
        let lower = status.to_ascii_lowercase();
        if lower.contains("error") || lower.contains("fail") {
            return true;
        }
    }
    false
}

fn result_starts_thread(result: &Value) -> bool {
    matches!(result, Value::Object(map) if map.get("thread").is_some_and(Value::is_object))
}

fn extract_rpc_session_id(value: &Value) -> Option<String> {
    const KEYS: [&str; 6] = [
        "threadId",
        "thread_id",
        "thread-id",
        "sessionId",
        "session_id",
        "session-id",
    ];
    fn walk(value: &Value, depth: u8) -> Option<String> {
        if depth == 0 {
            return None;
        }
        let Value::Object(map) = value else {
            return None;
        };
        for key in KEYS {
            if let Some(candidate) = map.get(key).and_then(Value::as_str)
                && validate_session_id(candidate).is_ok()
            {
                return Some(candidate.to_owned());
            }
        }
        for container in ["thread", "session"] {
            let Some(child) = map.get(container) else {
                continue;
            };
            if let Value::Object(nested) = child
                && let Some(candidate) = nested.get("id").and_then(Value::as_str)
                && validate_session_id(candidate).is_ok()
            {
                return Some(candidate.to_owned());
            }
        }
        for container in ["thread", "turn", "item", "session", "params", "result"] {
            let Some(child) = map.get(container) else {
                continue;
            };
            if let Some(found) = walk(child, depth - 1) {
                return Some(found);
            }
        }
        None
    }
    walk(value, 4)
}

fn collect_rpc_ui_events(message: &JsonRpcMessage) -> Vec<CodexRpcUiEvent> {
    let mut events = Vec::new();
    match message {
        JsonRpcMessage::Request { id, method, params } => {
            if is_approval_or_input_method(&canonical_method(method)) {
                events.push(CodexRpcUiEvent::ApprovalRequest {
                    request_id: id.clone(),
                    method: method.clone(),
                    summary: approval_summary(params.as_ref(), method),
                });
            }
        }
        JsonRpcMessage::Notification { method, params } => {
            if let Some((stream, text)) = extract_transcript_delta(method, params.as_ref()) {
                events.push(CodexRpcUiEvent::TranscriptDelta { stream, text });
            }
        }
        JsonRpcMessage::Response { error, .. } => {
            if let Some(error) = error {
                events.push(CodexRpcUiEvent::TranscriptLine(format!(
                    "[error] {}",
                    sanitize_ui_text(&error.message, 200)
                )));
            }
        }
    }
    events
}

fn approval_summary(params: Option<&Value>, method: &str) -> String {
    const SUMMARY_KEYS: [&str; 7] = [
        "reason",
        "message",
        "command",
        "prompt",
        "description",
        "title",
        "question",
    ];
    let found = params.and_then(|value| {
        find_first_string(value, &SUMMARY_KEYS).or_else(|| {
            value
                .get("item")
                .and_then(|item| find_first_string(item, &SUMMARY_KEYS))
        })
    });
    match found {
        Some(text) => sanitize_ui_text(&text, 200),
        None => sanitize_ui_text(method, 200),
    }
}

fn extract_transcript_delta(method: &str, params: Option<&Value>) -> Option<(String, String)> {
    let canonical = canonical_method(method);
    let content_bearing = [
        "delta",
        "chunk",
        "output",
        "diff",
        "message",
        "reasoning",
        "response",
        "itemstarted",
        "itemcompleted",
        "toolcall",
        "commandexecution",
        "filechange",
        "exec",
    ]
    .iter()
    .any(|needle| canonical.contains(needle));
    if !content_bearing {
        return None;
    }
    const TEXT_KEYS: [&str; 9] = [
        "delta", "text", "output", "diff", "content", "message", "command", "prompt", "title",
    ];
    let params = params?;
    let text = find_first_string(params, &TEXT_KEYS).or_else(|| {
        params
            .get("item")
            .and_then(|item| find_first_string(item, &TEXT_KEYS))
    })?;
    if text.trim().is_empty() {
        return None;
    }
    let stream = if canonical.contains("command") || canonical.contains("exec") {
        "command"
    } else if canonical.contains("diff") || canonical.contains("patch") {
        "diff"
    } else if canonical.contains("tool") {
        "tool"
    } else if canonical.contains("reasoning") {
        "reasoning"
    } else if canonical.contains("agentmessage") || canonical.contains("message") {
        "assistant"
    } else {
        "codex"
    };
    Some((stream.to_owned(), sanitize_ui_text(&text, 4096)))
}

fn find_first_string(value: &Value, keys: &[&str]) -> Option<String> {
    let Value::Object(map) = value else {
        return None;
    };
    for key in keys {
        if let Some(text) = map.get(*key).and_then(Value::as_str)
            && !text.is_empty()
        {
            return Some(text.to_owned());
        }
    }
    None
}

fn sanitize_ui_text(text: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut count = 0_usize;
    for character in text.chars() {
        if count >= max_chars {
            break;
        }
        match character {
            '\n' => {
                output.push('\n');
                count += 1;
            }
            '\t' => {
                output.push(' ');
                count += 1;
            }
            character if character.is_control() => {}
            character => {
                output.push(character);
                count += 1;
            }
        }
    }
    output
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodexRpcStats {
    pub events_emitted: u64,
    pub events_dropped: u64,
    pub malformed_lines: u64,
    pub oversized_lines: u64,
    pub stderr_bytes: u64,
}

#[derive(Debug, Default)]
struct RpcCounters {
    emitted: AtomicU64,
    dropped: AtomicU64,
    malformed: AtomicU64,
    oversized: AtomicU64,
    stderr_bytes: AtomicU64,
}

impl RpcCounters {
    fn snapshot(&self) -> CodexRpcStats {
        CodexRpcStats {
            events_emitted: self.emitted.load(Ordering::Relaxed),
            events_dropped: self.dropped.load(Ordering::Relaxed),
            malformed_lines: self.malformed.load(Ordering::Relaxed),
            oversized_lines: self.oversized.load(Ordering::Relaxed),
            stderr_bytes: self.stderr_bytes.load(Ordering::Relaxed),
        }
    }
}

fn deliver_event(
    sender: &SyncSender<NormalizedEvent>,
    counters: &RpcCounters,
    event: NormalizedEvent,
) {
    match sender.try_send(event) {
        Ok(()) => {
            counters.emitted.fetch_add(1, Ordering::Relaxed);
        }
        Err(_) => {
            counters.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

enum LineRead {
    Line(Vec<u8>),
    Blank,
    Oversized,
    Eof,
}

fn read_capped_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<LineRead> {
    let mut line = Vec::new();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let consume;
        let mut result = None;
        {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                if !saw_any {
                    return Ok(LineRead::Eof);
                }
                if oversized {
                    return Ok(LineRead::Oversized);
                }
                return Ok(if line.is_empty() {
                    LineRead::Blank
                } else {
                    LineRead::Line(line)
                });
            }
            saw_any = true;
            if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
                if !oversized {
                    if line.len().saturating_add(position) > max_bytes.saturating_add(1) {
                        oversized = true;
                        line.clear();
                    } else {
                        line.extend_from_slice(&available[..position]);
                    }
                }
                consume = position.saturating_add(1);
                if oversized {
                    result = Some(LineRead::Oversized);
                } else {
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    if line.len() > max_bytes {
                        result = Some(LineRead::Oversized);
                    } else if line.is_empty() {
                        result = Some(LineRead::Blank);
                    } else {
                        result = Some(LineRead::Line(std::mem::take(&mut line)));
                    }
                }
            } else {
                let length = available.len();
                if !oversized {
                    if line.len().saturating_add(length) > max_bytes.saturating_add(1) {
                        oversized = true;
                        line.clear();
                    } else {
                        line.extend_from_slice(available);
                    }
                }
                consume = length;
            }
        }
        reader.consume(consume);
        if let Some(result) = result {
            return Ok(result);
        }
    }
}

pub struct CodexRpcProcess {
    pid: u32,
    child: Arc<Mutex<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    receiver: Receiver<NormalizedEvent>,
    sender: SyncSender<NormalizedEvent>,
    ui_receiver: Receiver<CodexRpcUiEvent>,
    translator: Arc<Mutex<CodexRpcTranslator>>,
    counters: Arc<RpcCounters>,
    shutdown: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    exit_code: Arc<AtomicI32>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    monitor_thread: Option<JoinHandle<()>>,
}

impl CodexRpcProcess {
    pub fn spawn_default() -> Result<Self, IpcError> {
        let mut command = Command::new("codex");
        command.arg("app-server");
        Self::spawn(command)
    }

    pub fn spawn(mut command: Command) -> Result<Self, IpcError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|source| IpcError::io("spawning Codex app-server child", source))?;
        let pid = child.id();
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(IpcError::invalid_field(
                "stdin",
                "Codex child did not provide piped stdin",
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(IpcError::invalid_field(
                "stdout",
                "Codex child did not provide piped stdout",
            ));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(IpcError::invalid_field(
                "stderr",
                "Codex child did not provide piped stderr",
            ));
        };

        let child = Arc::new(Mutex::new(child));
        let (sender, receiver) = mpsc::sync_channel(DEFAULT_RPC_CHANNEL_CAPACITY);
        let (ui_sender, ui_receiver) = mpsc::sync_channel(DEFAULT_RPC_UI_CHANNEL_CAPACITY);
        let counters = Arc::new(RpcCounters::default());
        let shutdown = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let exit_code = Arc::new(AtomicI32::new(UNKNOWN_EXIT_CODE));
        let initial_session = HookEnv::from_process()
            .codex()
            .unwrap_or(DEFAULT_CODEX_SESSION_ID)
            .to_owned();
        let translator = Arc::new(Mutex::new(CodexRpcTranslator::with_session_id(
            initial_session,
        )));

        let stdout_handle = {
            let sender = sender.clone();
            let ui_sender = ui_sender.clone();
            let translator = Arc::clone(&translator);
            let counters = Arc::clone(&counters);
            thread::Builder::new()
                .name("termibble-codex-stdout".to_owned())
                .spawn(move || {
                    stdout_loop(stdout, sender, ui_sender, translator, counters);
                })
        };
        let stdout_handle = match stdout_handle {
            Ok(handle) => handle,
            Err(source) => {
                kill_child(&child);
                return Err(IpcError::io("spawning Codex stdout reader", source));
            }
        };

        let stderr_handle = {
            let counters = Arc::clone(&counters);
            thread::Builder::new()
                .name("termibble-codex-stderr".to_owned())
                .spawn(move || {
                    stderr_loop(stderr, counters);
                })
        };
        let stderr_handle = match stderr_handle {
            Ok(handle) => handle,
            Err(source) => {
                shutdown.store(true, Ordering::SeqCst);
                kill_child(&child);
                let _ = stdout_handle.join();
                return Err(IpcError::io("spawning Codex stderr reader", source));
            }
        };

        let monitor_handle = {
            let child = Arc::clone(&child);
            let translator = Arc::clone(&translator);
            let counters = Arc::clone(&counters);
            let shutdown = Arc::clone(&shutdown);
            let exited = Arc::clone(&exited);
            let exit_code = Arc::clone(&exit_code);
            let sender = sender.clone();
            let ui_sender = ui_sender.clone();
            thread::Builder::new()
                .name("termibble-codex-monitor".to_owned())
                .spawn(move || {
                    monitor_child(
                        &child,
                        &sender,
                        &ui_sender,
                        &translator,
                        &counters,
                        &shutdown,
                        &exited,
                        &exit_code,
                    );
                })
        };
        let monitor_handle = match monitor_handle {
            Ok(handle) => handle,
            Err(source) => {
                shutdown.store(true, Ordering::SeqCst);
                kill_child(&child);
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(IpcError::io("spawning Codex exit monitor", source));
            }
        };

        Ok(Self {
            pid,
            child,
            stdin: Mutex::new(Some(stdin)),
            receiver,
            sender,
            ui_receiver,
            translator,
            counters,
            shutdown,
            exited,
            exit_code,
            stdout_thread: Some(stdout_handle),
            stderr_thread: Some(stderr_handle),
            monitor_thread: Some(monitor_handle),
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_running(&self) -> bool {
        !self.exited.load(Ordering::SeqCst) && !self.shutdown.load(Ordering::SeqCst)
    }

    pub fn exit_code(&self) -> Option<i32> {
        let code = self.exit_code.load(Ordering::SeqCst);
        (code != UNKNOWN_EXIT_CODE).then_some(code)
    }

    pub fn stats(&self) -> CodexRpcStats {
        self.counters.snapshot()
    }

    pub fn session_id(&self) -> String {
        match self.translator.lock() {
            Ok(translator) => translator.session_id().to_owned(),
            Err(_) => DEFAULT_CODEX_SESSION_ID.to_owned(),
        }
    }

    pub fn send(&self, message: &JsonRpcMessage) -> Result<(), IpcError> {
        let line = message.encode_line()?;
        {
            let mut guard = self
                .stdin
                .lock()
                .map_err(|_| IpcError::invalid_field("stdin", "Codex stdin lock is poisoned"))?;
            let stdin = guard
                .as_mut()
                .ok_or_else(|| IpcError::invalid_field("stdin", "Codex stdin is closed"))?;
            stdin
                .write_all(&line)
                .map_err(|source| IpcError::io("writing to Codex app-server stdin", source))?;
            stdin
                .flush()
                .map_err(|source| IpcError::io("flushing Codex app-server stdin", source))?;
        }

        let translation = match self.translator.lock() {
            Ok(mut translator) => translator.translate_outbound(message, now_unix_ms()),
            Err(_) => RpcTranslation::Ignored,
        };
        if let RpcTranslation::Event(event) = translation {
            deliver_event(&self.sender, &self.counters, event);
        }
        Ok(())
    }

    pub fn send_initialize(&self, id: Value) -> Result<(), IpcError> {
        self.send(&build_initialize_request(id))
    }

    pub fn send_initialized(&self) -> Result<(), IpcError> {
        self.send(&build_initialized_notification())
    }

    pub fn send_thread_start(&self, id: Value, cwd: Option<&str>) -> Result<(), IpcError> {
        self.send(&build_thread_start_request(id, cwd))
    }

    pub fn send_turn_start(
        &self,
        id: Value,
        thread_id: &str,
        prompt: &str,
    ) -> Result<(), IpcError> {
        self.send(&build_turn_start_request(id, thread_id, prompt))
    }

    pub fn send_turn_cancel(&self, id: Value, thread_id: &str) -> Result<(), IpcError> {
        self.send(&build_turn_cancel_request(id, thread_id))
    }

    pub fn respond(&self, id: Value, result: Value) -> Result<(), IpcError> {
        self.send(&build_success_response(id, result))
    }

    pub fn poll(&self) -> Option<NormalizedEvent> {
        self.receiver.try_recv().ok()
    }

    pub fn try_recv(&self) -> Result<NormalizedEvent, TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<NormalizedEvent, RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn drain(&self) -> Vec<NormalizedEvent> {
        std::iter::from_fn(|| self.receiver.try_recv().ok()).collect()
    }

    pub fn poll_ui(&self) -> Option<CodexRpcUiEvent> {
        self.ui_receiver.try_recv().ok()
    }

    pub fn try_recv_ui(&self) -> Result<CodexRpcUiEvent, TryRecvError> {
        self.ui_receiver.try_recv()
    }

    pub fn recv_ui_timeout(&self, timeout: Duration) -> Result<CodexRpcUiEvent, RecvTimeoutError> {
        self.ui_receiver.recv_timeout(timeout)
    }

    pub fn drain_ui(&self) -> Vec<CodexRpcUiEvent> {
        std::iter::from_fn(|| self.ui_receiver.try_recv().ok()).collect()
    }

    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Ok(mut stdin) = self.stdin.lock() {
            let _ = stdin.take();
        }
        if let Ok(mut child) = self.child.lock() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        if let Some(handle) = self.monitor_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CodexRpcProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn kill_child(child: &Arc<Mutex<Child>>) {
    if let Ok(mut child) = child.lock() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn stdout_loop(
    stdout: ChildStdout,
    sender: SyncSender<NormalizedEvent>,
    ui_sender: SyncSender<CodexRpcUiEvent>,
    translator: Arc<Mutex<CodexRpcTranslator>>,
    counters: Arc<RpcCounters>,
) {
    let mut reader = BufReader::new(stdout);
    process_stdout(&mut reader, &sender, &ui_sender, &translator, &counters);
}

fn process_stdout<R: BufRead>(
    reader: &mut R,
    sender: &SyncSender<NormalizedEvent>,
    ui_sender: &SyncSender<CodexRpcUiEvent>,
    translator: &Arc<Mutex<CodexRpcTranslator>>,
    counters: &Arc<RpcCounters>,
) {
    loop {
        match read_capped_line(reader, MAX_RPC_LINE_BYTES) {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::Blank) => {}
            Ok(LineRead::Oversized) => {
                counters.oversized.fetch_add(1, Ordering::Relaxed);
            }
            Ok(LineRead::Line(line)) => match JsonRpcMessage::decode_line(&line) {
                Ok(message) => {
                    for ui_event in collect_rpc_ui_events(&message) {
                        let _ = ui_sender.try_send(ui_event);
                    }
                    let (translation, session_change) = match translator.lock() {
                        Ok(mut translator) => {
                            let previous = translator.session_id().to_owned();
                            let translation = translator.translate_inbound(&message, now_unix_ms());
                            let current = translator.session_id().to_owned();
                            (translation, (current != previous).then_some(current))
                        }
                        Err(_) => (RpcTranslation::Ignored, None),
                    };
                    if let Some(session_id) = session_change {
                        let _ = ui_sender.try_send(CodexRpcUiEvent::SessionIdChanged(session_id));
                    }
                    if let RpcTranslation::Event(event) = translation {
                        deliver_event(sender, counters, event);
                    }
                }
                Err(_) => {
                    counters.malformed.fetch_add(1, Ordering::Relaxed);
                }
            },
            Err(_) => break,
        }
    }
}

fn stderr_loop(mut stderr: impl io::Read, counters: Arc<RpcCounters>) {
    let mut buffer = [0_u8; 4096];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                counters
                    .stderr_bytes
                    .fetch_add(read as u64, Ordering::Relaxed);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn monitor_child(
    child: &Arc<Mutex<Child>>,
    sender: &SyncSender<NormalizedEvent>,
    ui_sender: &SyncSender<CodexRpcUiEvent>,
    translator: &Arc<Mutex<CodexRpcTranslator>>,
    counters: &Arc<RpcCounters>,
    shutdown: &Arc<AtomicBool>,
    exited: &Arc<AtomicBool>,
    exit_code: &Arc<AtomicI32>,
) {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let wait_result = match child.lock() {
            Ok(mut guard) => guard.try_wait(),
            Err(_) => break,
        };
        match wait_result {
            Ok(Some(status)) => {
                exited.store(true, Ordering::SeqCst);
                let code = status.code();
                exit_code.store(code.unwrap_or(UNKNOWN_EXIT_CODE), Ordering::SeqCst);
                if !shutdown.load(Ordering::SeqCst) {
                    let translation = match translator.lock() {
                        Ok(mut translator) => {
                            translator.translate_child_exit(status.success(), now_unix_ms())
                        }
                        Err(_) => RpcTranslation::Ignored,
                    };
                    if let RpcTranslation::Event(event) = translation {
                        deliver_event(sender, counters, event);
                    }
                    let _ = ui_sender.try_send(CodexRpcUiEvent::ChildExited {
                        code,
                        success: status.success(),
                    });
                }
                break;
            }
            Ok(None) => thread::sleep(RPC_CHILD_POLL_INTERVAL),
            Err(_) => {
                exited.store(true, Ordering::SeqCst);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_line_reader_handles_lines_blanks_oversized_and_eof() {
        let input = b"{\"a\":1}\r\n\n{\"b\":2}";
        let mut reader = BufReader::new(std::io::Cursor::new(input.to_vec()));
        assert!(matches!(
            read_capped_line(&mut reader, 64).expect("line"),
            LineRead::Line(line) if line == b"{\"a\":1}"
        ));
        assert!(matches!(
            read_capped_line(&mut reader, 64).expect("blank"),
            LineRead::Blank
        ));
        assert!(matches!(
            read_capped_line(&mut reader, 64).expect("partial eof"),
            LineRead::Line(line) if line == b"{\"b\":2}"
        ));
        assert!(matches!(
            read_capped_line(&mut reader, 64).expect("eof"),
            LineRead::Eof
        ));

        let mut oversized = vec![b'x'; 40];
        oversized.push(b'\n');
        oversized.extend_from_slice(b"{\"ok\":true}\n");
        let mut reader = BufReader::new(std::io::Cursor::new(oversized));
        assert!(matches!(
            read_capped_line(&mut reader, 12).expect("oversized"),
            LineRead::Oversized
        ));
        assert!(matches!(
            read_capped_line(&mut reader, 12).expect("recovery"),
            LineRead::Line(line) if line == b"{\"ok\":true}"
        ));
    }

    #[test]
    fn stdout_processing_translates_valid_lines_and_counts_malformed_ones() {
        let translator = Arc::new(Mutex::new(CodexRpcTranslator::new()));
        let counters = Arc::new(RpcCounters::default());
        let (sender, receiver) = mpsc::sync_channel(8);
        let (ui_sender, ui_receiver) = mpsc::sync_channel(8);
        let mut input = Vec::new();
        input.extend_from_slice(b"not-json\n");
        input.push(b'\n');
        input.extend_from_slice(
            br#"{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"thread-1","turn":{"status":"completed"}}}"#,
        );
        input.push(b'\n');
        let mut reader = BufReader::new(std::io::Cursor::new(input));

        process_stdout(&mut reader, &sender, &ui_sender, &translator, &counters);

        let event = receiver.try_recv().expect("translated event");
        assert_eq!(event.agent, AgentSource::Codex);
        assert_eq!(event.session_id, "thread-1");
        assert_eq!(event.event, EventKind::TaskCompleted);
        assert!(receiver.try_recv().is_err());
        let stats = counters.snapshot();
        assert_eq!(stats.malformed_lines, 1);
        assert_eq!(stats.events_emitted, 1);
        assert_eq!(stats.oversized_lines, 0);
        assert_eq!(
            ui_receiver.try_recv().expect("session id ui event"),
            CodexRpcUiEvent::SessionIdChanged("thread-1".to_owned())
        );
        assert!(ui_receiver.try_recv().is_err());
    }

    #[test]
    fn rpc_ui_event_extraction_covers_approvals_transcript_and_errors() {
        let approval = JsonRpcMessage::decode_line(
            br#"{"jsonrpc":"2.0","id":99,"method":"item/commandExecution/requestApproval","params":{"threadId":"thread-1","command":"echo SECRET"}}"#,
        )
        .expect("decode approval request");
        let events = collect_rpc_ui_events(&approval);
        assert_eq!(events.len(), 1);
        match &events[0] {
            CodexRpcUiEvent::ApprovalRequest {
                request_id,
                method,
                summary,
            } => {
                assert_eq!(request_id, &json!(99));
                assert_eq!(method, "item/commandExecution/requestApproval");
                assert!(summary.contains("echo SECRET"));
            }
            other => panic!("unexpected approval event: {other:?}"),
        }

        let delta = JsonRpcMessage::decode_line(
            br#"{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"thread-1","delta":"hello"}}"#,
        )
        .expect("decode delta");
        assert_eq!(
            collect_rpc_ui_events(&delta),
            vec![CodexRpcUiEvent::TranscriptDelta {
                stream: "assistant".to_owned(),
                text: "hello".to_owned(),
            }]
        );

        let error = JsonRpcMessage::decode_line(
            br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32000,"message":"boom"}}"#,
        )
        .expect("decode error response");
        assert_eq!(
            collect_rpc_ui_events(&error),
            vec![CodexRpcUiEvent::TranscriptLine("[error] boom".to_owned())]
        );
    }
}
