use serde_json::{Map, Value};

use crate::core_state::{AgentSource, AlertKind, EventKind};
use crate::ipc_bus::protocol::IpcError;

use super::{
    DEFAULT_CODEX_SESSION_ID, HookEnv, HookTranslation, IgnoreReason, build_hook_event,
    canonical_event_name, extract_event_name, extract_seq, extract_session_id, has_error_indicator,
    notification_indicates_error, payload_bool,
};

const CODEX_SESSION_KEYS: [&str; 8] = [
    "thread_id",
    "threadId",
    "thread-id",
    "session_id",
    "sessionId",
    "session-id",
    "conversation_id",
    "conversationId",
];

pub fn translate(
    map: &Map<String, Value>,
    now_ms: u64,
    env: &HookEnv,
) -> Result<HookTranslation, IpcError> {
    let raw_name = extract_event_name(map)
        .ok_or_else(|| IpcError::invalid_field("hook_event_name", "missing hook event name"))?;
    let canonical = canonical_event_name(raw_name);

    let event = match canonical.as_str() {
        "sessionstart" | "sessionstarted" | "threadstarted" => EventKind::SessionStarted,
        "sessionend" | "sessionended" | "threadended" => EventKind::SessionEnded,
        "userpromptsubmit" | "beforeagent" | "promptsubmit" | "taskstarted" | "turnstarted"
        | "turnstart" | "agentturnstart" => EventKind::TaskStarted,
        "pretooluse" | "posttooluse" | "beforetool" | "aftertool" | "beforemodel"
        | "aftermodel" | "tooluse" | "toolcall" | "agentmessage" | "agentreasoning"
        | "responsedelta" | "streamchunk" | "heartbeat" | "activityheartbeat" | "turndelta"
        | "itemdelta" | "execapprovalbegin" | "itemstarted" | "itemcompleted"
        | "execcommandbegin" | "execcommandend" | "applypatchbegin" | "applypatchend"
        | "premodelrequest" | "postmodelrequest" => EventKind::ActivityHeartbeat,
        "notification"
        | "permissionrequest"
        | "approvalrequest"
        | "execapprovalrequested"
        | "attentionneeded"
        | "elicitation"
        | "toolpermission" => EventKind::AttentionNeeded,
        "attentionresolved" | "approvalresolved" | "execapprovalresolved" | "permissiongranted" => {
            EventKind::AttentionResolved
        }
        "stop" | "stophook" | "afteragent" | "agentturncomplete" | "turncompleted"
        | "turncomplete" | "taskcompleted" => {
            if has_error_indicator(map) {
                EventKind::TaskFailed
            } else {
                EventKind::TaskCompleted
            }
        }
        "stopfailure"
        | "stopfailed"
        | "taskfailed"
        | "turnfailed"
        | "turnerror"
        | "agentturnfailed"
        | "agenterror"
        | "error"
        | "rpcerror"
        | "permissiondenied"
        | "approvaldenied"
        | "execapprovaldenied"
        | "toolpermissiondenied" => EventKind::TaskFailed,
        "cancel" | "taskcancelled" | "taskcanceled" | "turncancelled" | "turncanceled"
        | "abort" | "interrupt" | "userinterrupt" | "interrupted" => EventKind::TaskCancelled,
        "subagentstart"
        | "subagentstarted"
        | "collabagentspawnbegin"
        | "agentspawnbegin"
        | "agentstart" => EventKind::SubagentStarted,
        "subagentstop"
        | "subagentstopped"
        | "collabagentspawnend"
        | "agentspawnend"
        | "agentstop"
        | "subagentcomplete" => EventKind::SubagentStopped,
        "precompact" | "postcompact" | "compact" | "toolselection" | "info" | "debug" => {
            return Ok(HookTranslation::Ignored(IgnoreReason::InformationalEvent));
        }
        _ => return Ok(HookTranslation::Ignored(IgnoreReason::UnknownEvent)),
    };

    let session_id = extract_session_id(
        map,
        &CODEX_SESSION_KEYS,
        env.codex(),
        DEFAULT_CODEX_SESSION_ID,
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
    let subagent = match event {
        EventKind::SubagentStarted => Some(true),
        EventKind::SubagentStopped => Some(false),
        _ => payload_bool(map, &["subagent", "is_subagent", "isSubagent"]),
    };
    let normalized = build_hook_event(
        AgentSource::Codex,
        session_id,
        seq,
        event,
        alert_kind,
        subagent,
    )?;
    Ok(HookTranslation::Event(normalized))
}
