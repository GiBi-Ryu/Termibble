use serde_json::{Map, Value};

use crate::core_state::{AgentSource, AlertKind, EventKind};
use crate::ipc_bus::protocol::IpcError;

use super::{
    DEFAULT_GEMINI_SESSION_ID, HookEnv, HookTranslation, IgnoreReason, build_hook_event,
    canonical_event_name, extract_event_name, extract_seq, extract_session_id, has_error_indicator,
    notification_indicates_error, payload_bool,
};

pub fn translate(
    map: &Map<String, Value>,
    now_ms: u64,
    env: &HookEnv,
) -> Result<HookTranslation, IpcError> {
    let raw_name = extract_event_name(map)
        .ok_or_else(|| IpcError::invalid_field("hook_event_name", "missing hook event name"))?;
    let canonical = canonical_event_name(raw_name);

    let event = match canonical.as_str() {
        "sessionstart" | "sessionstarted" => EventKind::SessionStarted,
        "beforeagent" | "userpromptsubmit" | "taskstarted" => EventKind::TaskStarted,
        "beforemodel" | "beforetool" | "aftertool" | "aftermodel" => EventKind::ActivityHeartbeat,
        "notification" | "permissionrequest" | "elicitation" => EventKind::AttentionNeeded,
        "afteragent" => {
            // `stop_hook_active` is a Gemini recursion guard; it is inspected for
            // completeness but a clean AfterAgent remains a successful completion.
            let _stop_hook_active = payload_bool(map, &["stop_hook_active", "stopHookActive"]);
            if has_error_indicator(map) {
                EventKind::TaskFailed
            } else {
                EventKind::TaskCompleted
            }
        }
        "stopfailure" | "agenterror" | "error" => EventKind::TaskFailed,
        "attentionresolved" => EventKind::AttentionResolved,
        "cancel" | "taskcancelled" | "taskcanceled" => EventKind::TaskCancelled,
        "sessionend" | "sessionended" => EventKind::SessionEnded,
        "beforetoolselection" | "precompress" | "postcompress" => {
            return Ok(HookTranslation::Ignored(IgnoreReason::InformationalEvent));
        }
        _ => return Ok(HookTranslation::Ignored(IgnoreReason::UnknownEvent)),
    };

    let session_id = extract_session_id(
        map,
        &["session_id", "sessionId", "session-id"],
        env.gemini(),
        DEFAULT_GEMINI_SESSION_ID,
    )?;
    let seq = extract_seq(map, now_ms);
    let alert_kind = match event {
        EventKind::AttentionNeeded => Some(if notification_indicates_error(map) {
            AlertKind::Error
        } else {
            AlertKind::Input
        }),
        EventKind::TaskFailed => Some(AlertKind::Error),
        _ => None,
    };
    let subagent = payload_bool(map, &["subagent", "is_subagent", "isSubagent"]);
    let normalized = build_hook_event(
        AgentSource::Gemini,
        session_id,
        seq,
        event,
        alert_kind,
        subagent,
    )?;
    Ok(HookTranslation::Event(normalized))
}
