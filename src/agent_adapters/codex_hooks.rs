use serde_json::{Map, Value};

use crate::core_state::{AgentSource, AlertKind, EventKind};
use crate::ipc_bus::protocol::IpcError;

use super::{
    DEFAULT_CODEX_SESSION_ID, HookEnv, HookTranslation, IgnoreReason, build_hook_event,
    canonical_event_name, extract_event_name, extract_seq, extract_session_id, has_error_indicator,
    is_explicit_denial, notification_indicates_error, payload_bool,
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
        "sessionstart" | "sessionstarted" | "threadstart" | "threadstarted"
        | "conversationstart" => EventKind::SessionStarted,
        "sessionend" | "sessionended" | "threadend" | "threadended" | "detach" | "detached" => {
            EventKind::SessionEnded
        }
        "userpromptsubmit" | "beforeagent" | "promptsubmit" | "taskstarted" | "turnstarted"
        | "turnstart" | "agentturnstart" | "promptsubmitted" => EventKind::TaskStarted,
        // Any tool/model activity is a working heartbeat. Non-fatal tool
        // failures/retries deliberately stay here instead of spiking to ERROR.
        "pretooluse" | "posttooluse" | "toolusefailure" | "toolusefailed"
        | "posttoolusefailure" | "posttoolusefailed" | "pretoolusefailure" | "pretoolusefailed"
        | "toolfailed" | "toolretry" | "toolerror" | "beforetool" | "aftertool" | "beforemodel"
        | "aftermodel" | "premodelrequest" | "postmodelrequest" | "modelrequest"
        | "modelresponse" | "tooluse" | "toolcall" | "agentmessage" | "agentreasoning"
        | "responsedelta" | "streamchunk" | "heartbeat" | "activityheartbeat" | "turndelta"
        | "itemdelta" | "execapprovalbegin" | "itemstarted" | "itemcompleted"
        | "execcommandbegin" | "execcommandend" | "applypatchbegin" | "applypatchend" => {
            EventKind::ActivityHeartbeat
        }
        "notification"
        | "permissionrequest"
        | "permissionrequested"
        | "approvalrequest"
        | "approvalrequested"
        | "requestapproval"
        | "execapprovalrequested"
        | "execapprovalrequest"
        | "applypatchapprovalrequest"
        | "itemrequestapproval"
        | "toolapprovalrequest"
        | "attentionneeded"
        | "elicitation"
        | "elicitationrequest"
        | "inputrequest"
        | "inputrequested"
        | "inputrequired"
        | "userinputrequest"
        | "requestuserinput"
        | "toolpermission" => {
            if is_explicit_denial(map) {
                EventKind::TaskFailed
            } else {
                EventKind::AttentionNeeded
            }
        }
        "attentionresolved"
        | "approvalresolved"
        | "execapprovalresolved"
        | "permissiongranted"
        | "permissionresolved"
        | "approvalgranted"
        | "inputresolved" => {
            if is_explicit_denial(map) {
                EventKind::TaskFailed
            } else {
                EventKind::AttentionResolved
            }
        }
        "stop" | "stophook" | "afteragent" | "agentturncomplete" | "turncompleted"
        | "turncomplete" | "taskcompleted" | "taskcomplete" => {
            if has_error_indicator(map) || is_explicit_denial(map) {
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
        | "fatal"
        | "fatalerror"
        | "sessionerror"
        | "threadfailed"
        | "modelfailed"
        | "modelerror"
        | "requestfailed"
        | "hookerror"
        | "rpcerror"
        | "permissiondenied"
        | "permissiondeny"
        | "permissionrejected"
        | "approvaldenied"
        | "approvaldeny"
        | "approvalrejected"
        | "execapprovaldenied"
        | "execapprovalrejected"
        | "toolpermissiondenied"
        | "toolpermissionrejected"
        | "denied" => EventKind::TaskFailed,
        "cancel" | "taskcancelled" | "taskcanceled" | "turncancelled" | "turncanceled"
        | "turnaborted" | "abort" | "aborted" | "interrupt" | "interruption" | "userinterrupt"
        | "interrupted" => EventKind::TaskCancelled,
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
