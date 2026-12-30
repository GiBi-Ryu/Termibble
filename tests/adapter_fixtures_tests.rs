use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use termibble::agent_adapters::codex_rpc::{
    CodexRpcProcess, CodexRpcTranslator, JsonRpcMessage, MAX_RPC_LINE_BYTES, build_error_response,
    build_initialize_request, build_initialized_notification, build_success_response,
    build_thread_start_request, build_turn_cancel_request, build_turn_start_request,
};
use termibble::agent_adapters::{
    AgentSelection, EmitTranslation, HookEnv, HookTranslation, IgnoreReason,
    translate_emit_payload, translate_hook_payload,
};
use termibble::core_state::{
    AgentSource, AlertKind, ApplyOutcome, Clock, EventKind, MockClock, NormalizedEvent, PetState,
};
use termibble::ipc_bus::protocol::{
    IpcError, MAX_WIRE_MESSAGE_BYTES, encode_event_json, encode_event_line, validate_event,
};
use termibble::ipc_bus::{BridgeUpdate, IpcBus, IpcBusConfig, IpcStateBridge, TransportMode};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestRoot {
    path: PathBuf,
}

impl TestRoot {
    fn new(label: &str) -> Self {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "termibble-adapter-test-{label}-{}-{counter}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create isolated test root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn start_bus(root: &Path) -> IpcBus {
    IpcBus::start(
        IpcBusConfig::new()
            .with_sessions_root(root)
            .with_session_id("adapter-test-session")
            .with_transport(TransportMode::Both)
            .with_channel_capacity(1024),
    )
    .expect("start isolated IPC bus")
}

fn poll_updates(
    bridge: &mut IpcStateBridge,
    bus: &IpcBus,
    clock: &dyn Clock,
    expected: usize,
) -> Vec<BridgeUpdate> {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut updates = Vec::new();
    while updates.len() < expected && Instant::now() < deadline {
        updates.extend(bridge.poll(bus, clock));
        if updates.len() < expected {
            thread::sleep(Duration::from_millis(2));
        }
    }
    assert_eq!(
        updates.len(),
        expected,
        "timed out waiting for {expected} IPC bridge updates"
    );
    updates
}

fn assert_no_sensitive_leak(events: &[NormalizedEvent], secrets: &[&str]) {
    for event in events {
        let json = encode_event_json(event).expect("normalized event must encode");
        assert!(
            json.len() <= MAX_WIRE_MESSAGE_BYTES,
            "wire event exceeded 4096 bytes: {}",
            json.len()
        );
        assert!(validate_event(event).is_ok());
        for secret in secrets {
            assert!(
                !json.contains(secret),
                "sensitive value '{secret}' leaked into wire event: {json}"
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    Event {
        kind: EventKind,
        alert: Option<AlertKind>,
        subagent: Option<bool>,
        seq: Option<u64>,
    },
    Ignored(IgnoreReason),
}

const fn event_seq(kind: EventKind, seq: u64) -> Expected {
    Expected::Event {
        kind,
        alert: None,
        subagent: None,
        seq: Some(seq),
    }
}

const fn attention(alert: AlertKind, seq: Option<u64>) -> Expected {
    Expected::Event {
        kind: EventKind::AttentionNeeded,
        alert: Some(alert),
        subagent: None,
        seq,
    }
}

const fn failure(seq: Option<u64>) -> Expected {
    Expected::Event {
        kind: EventKind::TaskFailed,
        alert: Some(AlertKind::Error),
        subagent: None,
        seq,
    }
}

fn assert_translation(
    expected: Expected,
    translation: HookTranslation,
    agent: AgentSource,
    session_id: &str,
) -> Option<NormalizedEvent> {
    match (expected, translation) {
        (
            Expected::Event {
                kind,
                alert,
                subagent,
                seq,
            },
            HookTranslation::Event(normalized),
        ) => {
            assert_eq!(normalized.agent, agent);
            assert_eq!(normalized.session_id, session_id);
            assert_eq!(normalized.event, kind);
            assert_eq!(normalized.alert_kind, alert);
            assert_eq!(normalized.subagent, subagent);
            if let Some(seq) = seq {
                assert_eq!(normalized.seq, seq);
            }
            Some(normalized)
        }
        (Expected::Ignored(reason), HookTranslation::Ignored(actual)) => {
            assert_eq!(actual, reason);
            None
        }
        (expected, actual) => panic!("expected {expected:?}, got {actual:?}"),
    }
}

#[test]
fn gemini_golden_hook_fixtures_translate_and_drive_state_machine() {
    const SECRETS: [&str; 8] = [
        "SECRET_PROMPT_DO_NOT_LEAK",
        "sk-FAKE-SECRET-123",
        "SECRET_TOOL_OUTPUT_DO_NOT_LEAK",
        "SECRET_ASSISTANT_RESPONSE_DO_NOT_LEAK",
        "partial response",
        "API failure",
        "fatal API error",
        "Permission required",
    ];
    let base_seq = 1_798_550_520_000_u64;
    let expected = [
        event_seq(EventKind::SessionStarted, base_seq),
        event_seq(EventKind::TaskStarted, base_seq + 1_000),
        event_seq(EventKind::ActivityHeartbeat, base_seq + 2_000),
        event_seq(EventKind::ActivityHeartbeat, base_seq + 3_000),
        event_seq(EventKind::ActivityHeartbeat, base_seq + 4_000),
        event_seq(EventKind::ActivityHeartbeat, base_seq + 5_000),
        attention(AlertKind::Input, Some(base_seq + 6_000)),
        attention(AlertKind::Error, Some(base_seq + 7_000)),
        event_seq(EventKind::TaskCompleted, base_seq + 8_000),
        failure(Some(base_seq + 9_000)),
        event_seq(EventKind::TaskCompleted, base_seq + 10_000),
        failure(Some(base_seq + 11_000)),
        event_seq(EventKind::SessionEnded, base_seq + 12_000),
        Expected::Ignored(IgnoreReason::InformationalEvent),
        Expected::Ignored(IgnoreReason::UnknownEvent),
    ];
    let expected_states = [
        PetState::Idle,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Completed,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Completed,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Idle,
    ];

    let fixture = include_str!("fixtures/gemini_hooks.jsonl");
    let lines = fixture
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), expected.len());

    let env = HookEnv::default();
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    let mut events = Vec::new();
    let mut state_index = 0_usize;

    for (line, expected_case) in lines.iter().zip(expected) {
        let translation = translate_hook_payload(AgentSource::Gemini, line.as_bytes(), 0, &env)
            .expect("fixture payload translates");
        let normalized = assert_translation(
            expected_case,
            translation,
            AgentSource::Gemini,
            "gem-sess-1",
        );
        if let Some(normalized) = normalized {
            assert_eq!(
                bridge.apply_event(&normalized, &clock),
                ApplyOutcome::Applied
            );
            assert_eq!(bridge.state(), expected_states[state_index]);
            state_index += 1;
            events.push(normalized);
        }
    }
    assert_eq!(state_index, expected_states.len());
    assert_eq!(bridge.state(), PetState::Idle);
    assert_no_sensitive_leak(&events, &SECRETS);

    // Auto-detection recognizes Gemini's universal hook_event_name payloads.
    let auto = translate_emit_payload(lines[1].as_bytes(), AgentSelection::Auto, 5_000, &env)
        .expect("auto-detects Gemini");
    assert!(matches!(
        auto,
        EmitTranslation::Event(event) if event.agent == AgentSource::Gemini
    ));

    // Gemini state-aware heartbeat semantics: idle -> working, waiting -> resolved.
    let heartbeat = NormalizedEvent::new(
        "gem-heartbeat",
        100,
        AgentSource::Gemini,
        EventKind::ActivityHeartbeat,
    );
    bridge.apply_event(&heartbeat, &clock);
    assert_eq!(bridge.state(), PetState::Working);
    let prompt = NormalizedEvent::new(
        "gem-heartbeat",
        101,
        AgentSource::Gemini,
        EventKind::AttentionNeeded,
    )
    .with_alert_kind(AlertKind::Input);
    bridge.apply_event(&prompt, &clock);
    assert_eq!(
        bridge.state(),
        PetState::WaitingInput {
            kind: AlertKind::Input
        }
    );
    let resume = NormalizedEvent::new(
        "gem-heartbeat",
        102,
        AgentSource::Gemini,
        EventKind::ActivityHeartbeat,
    );
    bridge.apply_event(&resume, &clock);
    assert_eq!(bridge.state(), PetState::Working);
}

#[test]
fn codex_golden_hook_fixtures_translate_and_drive_state_machine() {
    const SECRETS: [&str; 6] = [
        "SECRET_PROMPT_DO_NOT_LEAK",
        "sk-FAKE-SECRET-123",
        "SECRET_TOOL_OUTPUT_DO_NOT_LEAK",
        "SECRET_ASSISTANT_RESPONSE_DO_NOT_LEAK",
        "rm -rf /tmp/fake",
        "rate limit",
    ];
    let expected = [
        event_seq(EventKind::SessionStarted, 1),
        event_seq(EventKind::TaskStarted, 2),
        event_seq(EventKind::ActivityHeartbeat, 3),
        event_seq(EventKind::ActivityHeartbeat, 4),
        Expected::Event {
            kind: EventKind::SubagentStarted,
            alert: None,
            subagent: Some(true),
            seq: Some(5),
        },
        Expected::Event {
            kind: EventKind::SubagentStopped,
            alert: None,
            subagent: Some(false),
            seq: Some(6),
        },
        attention(AlertKind::Input, Some(7)),
        event_seq(EventKind::AttentionResolved, 8),
        event_seq(EventKind::TaskCompleted, 9),
        failure(Some(10)),
        failure(Some(11)),
        event_seq(EventKind::TaskCancelled, 12),
        failure(Some(13)),
        Expected::Ignored(IgnoreReason::InformationalEvent),
        Expected::Ignored(IgnoreReason::UnknownEvent),
        event_seq(EventKind::TaskStarted, 16),
        event_seq(EventKind::SessionEnded, 17),
    ];
    let expected_states = [
        PetState::Idle,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        PetState::Working,
        PetState::Completed,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Idle,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Working,
        PetState::Idle,
    ];

    let fixture = include_str!("fixtures/codex_hooks.jsonl");
    let lines = fixture
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), expected.len());

    let env = HookEnv::default();
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    let mut events = Vec::new();
    let mut state_index = 0_usize;

    for (line, expected_case) in lines.iter().zip(expected) {
        let auto = translate_emit_payload(line.as_bytes(), AgentSelection::Auto, 0, &env)
            .expect("auto-detects Codex hook");
        match &auto {
            EmitTranslation::Event(event) => assert_eq!(event.agent, AgentSource::Codex),
            EmitTranslation::Ignored { agent, .. } => {
                assert_eq!(*agent, Some(AgentSource::Codex));
            }
        }

        let translation = translate_hook_payload(AgentSource::Codex, line.as_bytes(), 0, &env)
            .expect("fixture payload translates");
        let normalized = assert_translation(
            expected_case,
            translation,
            AgentSource::Codex,
            "codex-thread-1",
        );
        if let Some(normalized) = normalized {
            assert_eq!(
                bridge.apply_event(&normalized, &clock),
                ApplyOutcome::Applied
            );
            assert_eq!(bridge.state(), expected_states[state_index]);
            state_index += 1;
            events.push(normalized);
        }
    }
    assert_eq!(state_index, expected_states.len());
    assert_eq!(bridge.state(), PetState::Idle);
    assert_no_sensitive_leak(&events, &SECRETS);
}

#[test]
fn codex_rpc_fixture_replay_matches_expected_events_and_states() {
    let expected = [
        (EventKind::SessionStarted, None, None),
        (EventKind::TaskStarted, None, None),
        (EventKind::ActivityHeartbeat, None, None),
        (EventKind::ActivityHeartbeat, None, None),
        (EventKind::AttentionNeeded, Some(AlertKind::Input), None),
        (EventKind::AttentionResolved, None, None),
        (EventKind::SubagentStarted, None, Some(true)),
        (EventKind::ActivityHeartbeat, None, None),
        (EventKind::SubagentStopped, None, Some(false)),
        (EventKind::TaskCompleted, None, None),
        (EventKind::TaskStarted, None, None),
        (EventKind::TaskFailed, Some(AlertKind::Error), None),
        (EventKind::TaskStarted, None, None),
        (EventKind::TaskCancelled, None, None),
        (EventKind::TaskCancelled, None, None),
        (EventKind::ActivityHeartbeat, None, None),
        (EventKind::TaskStarted, None, None),
        (EventKind::TaskFailed, Some(AlertKind::Error), None),
        (EventKind::SessionEnded, None, None),
    ];
    let expected_states = [
        PetState::Idle,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::Working,
        PetState::Completed,
        PetState::Working,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Working,
        PetState::Idle,
        PetState::Idle,
        PetState::Working,
        PetState::Working,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        PetState::Idle,
    ];
    const SECRETS: [&str; 6] = [
        "SECRET_PROMPT_DO_NOT_LEAK",
        "sk-FAKE-SECRET-123",
        "SECRET_TOOL_OUTPUT_DO_NOT_LEAK",
        "SECRET_ASSISTANT_RESPONSE_DO_NOT_LEAK",
        "SECRET_ERROR_MESSAGE",
        "SECRET_RPC_ERROR",
    ];

    let fixture = include_str!("fixtures/codex_rpc_transcript.jsonl");
    let mut translator = CodexRpcTranslator::new();
    let mut events = Vec::new();
    let mut now_ms = 1_000_u64;

    for line in fixture.lines().filter(|line| !line.trim().is_empty()) {
        let wrapper: Value = serde_json::from_str(line).expect("fixture wrapper JSON");
        let direction = wrapper
            .get("direction")
            .and_then(Value::as_str)
            .expect("direction");
        let message_value = wrapper.get("message").expect("message");
        let message_json = serde_json::to_vec(message_value).expect("serialize fixture message");
        let message = JsonRpcMessage::decode_line(&message_json).expect("decode RPC message");
        let encoded = message.encode_line().expect("encode RPC message");
        assert_eq!(
            JsonRpcMessage::decode_line(&encoded).expect("re-decode RPC message"),
            message
        );

        let translation = match direction {
            "inbound" => translator.translate_inbound(&message, now_ms),
            "outbound" => translator.translate_outbound(&message, now_ms),
            other => panic!("unexpected fixture direction {other}"),
        };
        if let Some(event) = translation.into_event() {
            events.push(event);
        }
        now_ms += 10;
    }

    assert_eq!(translator.session_id(), "thread-abc");
    assert_eq!(events.len(), expected.len());
    let mut previous_seq = 0_u64;
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    for (index, (event, expected_tuple)) in events.iter().zip(expected).enumerate() {
        assert_eq!(event.agent, AgentSource::Codex);
        assert_eq!(event.session_id, "thread-abc");
        assert_eq!(event.event, expected_tuple.0, "event index {index}");
        assert_eq!(event.alert_kind, expected_tuple.1, "event index {index}");
        assert_eq!(event.subagent, expected_tuple.2, "event index {index}");
        assert!(event.seq > previous_seq, "seq must strictly increase");
        previous_seq = event.seq;

        assert_eq!(
            bridge.apply_event(event, &clock),
            ApplyOutcome::Applied,
            "event index {index}"
        );
        assert_eq!(
            bridge.state(),
            expected_states[index],
            "state mismatch after event index {index}"
        );
    }
    assert_eq!(bridge.state(), PetState::Idle);
    assert_no_sensitive_leak(&events, &SECRETS);
}

#[test]
fn real_codex_hook_schema_covers_pascal_and_snake_case_and_wakes_idle() {
    let env = HookEnv::default();
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);

    // PreToolUse alone (no prior UserPromptSubmit) must wake Ember from IDLE.
    let pre_tool = translate_hook_payload(
        AgentSource::Codex,
        br#"{"hook_event_name":"PreToolUse","session_id":"codex-hooks-1","seq":1,"tool_name":"shell","tool_input":{"command":"echo ok"}}"#,
        0,
        &env,
    )
    .expect("PreToolUse translates");
    let HookTranslation::Event(event) = pre_tool else {
        panic!("PreToolUse must not be ignored");
    };
    assert_eq!(event.event, EventKind::ActivityHeartbeat);
    assert_eq!(bridge.apply_event(&event, &clock), ApplyOutcome::Applied);
    assert_eq!(bridge.state(), PetState::Working);

    // snake_case PreToolUse also maps to activity and keeps WORKING.
    let snake_pre_tool = translate_hook_payload(
        AgentSource::Codex,
        br#"{"hook_event_name":"pre_tool_use","session_id":"codex-hooks-1","seq":2,"tool_name":"shell"}"#,
        0,
        &env,
    )
    .expect("snake_case pre_tool_use translates");
    let HookTranslation::Event(event) = snake_pre_tool else {
        panic!("pre_tool_use must not be ignored");
    };
    assert_eq!(event.event, EventKind::ActivityHeartbeat);
    assert!(bridge.apply_event(&event, &clock) == ApplyOutcome::Applied);
    assert_eq!(bridge.state(), PetState::Working);

    // UserPromptSubmit / user_prompt_submit -> TaskStarted.
    for (seq, payload) in [
        (
            3_u64,
            br#"{"hook_event_name":"UserPromptSubmit","session_id":"codex-hooks-1","seq":3,"prompt":"do not log me"}"#.as_slice(),
        ),
        (
            4,
            br#"{"hook_event_name":"user_prompt_submit","session_id":"codex-hooks-1","seq":4,"prompt":"do not log me"}"#.as_slice(),
        ),
    ] {
        let translation =
            translate_hook_payload(AgentSource::Codex, payload, 0, &env).expect("prompt translates");
        let HookTranslation::Event(event) = translation else {
            panic!("prompt hook must not be ignored");
        };
        assert_eq!(event.seq, seq);
        assert_eq!(event.event, EventKind::TaskStarted);
        let _ = bridge.apply_event(&event, &clock);
        assert_eq!(bridge.state(), PetState::Working);
    }

    // PermissionRequest / permission_request -> AttentionNeeded(Input).
    for (permission_seq, heartbeat_seq, payload) in [
        (
            5_u64,
            6_u64,
            br#"{"hook_event_name":"PermissionRequest","session_id":"codex-hooks-1","seq":5,"tool_name":"shell"}"#.as_slice(),
        ),
        (
            7,
            8,
            br#"{"hook_event_name":"permission_request","session_id":"codex-hooks-1","seq":7,"tool_name":"shell"}"#.as_slice(),
        ),
    ] {
        let translation = translate_hook_payload(AgentSource::Codex, payload, 0, &env)
            .expect("permission request translates");
        let HookTranslation::Event(event) = translation else {
            panic!("permission request must not be ignored");
        };
        assert_eq!(event.seq, permission_seq);
        assert_eq!(event.event, EventKind::AttentionNeeded);
        assert_eq!(event.alert_kind, Some(AlertKind::Input));
        assert_eq!(bridge.apply_event(&event, &clock), ApplyOutcome::Applied);
        assert_eq!(
            bridge.state(),
            PetState::WaitingInput {
                kind: AlertKind::Input
            }
        );
        // PreModelRequest heartbeat wakes WAITING_INPUT back to WORKING.
        let heartbeat = translate_hook_payload(
            AgentSource::Codex,
            format!(
                r#"{{"hook_event_name":"PreModelRequest","session_id":"codex-hooks-1","seq":{}}}"#,
                heartbeat_seq
            )
            .as_bytes(),
            0,
            &env,
        )
        .expect("PreModelRequest translates");
        let HookTranslation::Event(event) = heartbeat else {
            panic!("PreModelRequest must not be ignored");
        };
        assert_eq!(event.event, EventKind::ActivityHeartbeat);
        let _ = bridge.apply_event(&event, &clock);
        assert_eq!(bridge.state(), PetState::Working);
    }

    // Stop / stop -> TaskCompleted (celebration loop).
    for (seq, heartbeat_seq, payload) in [
        (
            9_u64,
            Some(10_u64),
            br#"{"hook_event_name":"Stop","session_id":"codex-hooks-1","seq":9}"#.as_slice(),
        ),
        (
            11,
            None,
            br#"{"hook_event_name":"stop","session_id":"codex-hooks-1","seq":11}"#.as_slice(),
        ),
    ] {
        let translation =
            translate_hook_payload(AgentSource::Codex, payload, 0, &env).expect("stop translates");
        let HookTranslation::Event(event) = translation else {
            panic!("stop hook must not be ignored");
        };
        assert_eq!(event.seq, seq);
        assert_eq!(event.event, EventKind::TaskCompleted);
        // The state machine ignores duplicate Stop while already COMPLETED.
        let _ = bridge.apply_event(&event, &clock);
        assert_eq!(bridge.state(), PetState::Completed);
        if let Some(heartbeat_seq) = heartbeat_seq {
            // Wake COMPLETED back to WORKING with PostModelRequest activity.
            let heartbeat = translate_hook_payload(
                AgentSource::Codex,
                format!(
                    r#"{{"hook_event_name":"PostModelRequest","session_id":"codex-hooks-1","seq":{heartbeat_seq}}}"#
                )
                .as_bytes(),
                0,
                &env,
            )
            .expect("PostModelRequest translates");
            let HookTranslation::Event(event) = heartbeat else {
                panic!("PostModelRequest must not be ignored");
            };
            let _ = bridge.apply_event(&event, &clock);
            assert_eq!(bridge.state(), PetState::Working);
        }
    }

    // Interrupt -> TaskCancelled -> IDLE.
    let interrupt = translate_hook_payload(
        AgentSource::Codex,
        br#"{"hook_event_name":"interrupt","session_id":"codex-hooks-1","seq":12}"#,
        0,
        &env,
    )
    .expect("interrupt translates");
    let HookTranslation::Event(event) = interrupt else {
        panic!("interrupt must not be ignored");
    };
    assert_eq!(event.event, EventKind::TaskCancelled);
    let _ = bridge.apply_event(&event, &clock);
    assert_eq!(bridge.state(), PetState::Idle);
}

#[test]
fn codex_activity_events_wake_every_sleeping_state_across_name_styles() {
    let env = HookEnv::default();
    let clock = MockClock::new(1_000);
    let cases = [
        (
            "hook_event_name",
            "UserPromptSubmit",
            EventKind::TaskStarted,
        ),
        (
            "hook_event_name",
            "pre-tool-use",
            EventKind::ActivityHeartbeat,
        ),
        ("event", "post_tool_use", EventKind::ActivityHeartbeat),
        (
            "hook_event_name",
            "preModelRequest",
            EventKind::ActivityHeartbeat,
        ),
        ("type", "post-model-request", EventKind::ActivityHeartbeat),
        (
            "hook_event_name",
            "subagent-start",
            EventKind::SubagentStarted,
        ),
        (
            "hook_event_name",
            "subagent_stop",
            EventKind::SubagentStopped,
        ),
    ];
    let sleeping_states = [
        PetState::Idle,
        PetState::Completed,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
    ];

    for (key, name, expected_kind) in cases {
        for initial in sleeping_states {
            let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
            match initial {
                PetState::Idle => {}
                PetState::Completed => {
                    let completed = NormalizedEvent::new(
                        "seed",
                        1,
                        AgentSource::Codex,
                        EventKind::TaskCompleted,
                    );
                    bridge.apply_event(&completed, &clock);
                }
                PetState::WaitingInput { kind } => {
                    let waiting = NormalizedEvent::new(
                        "seed",
                        1,
                        AgentSource::Codex,
                        EventKind::AttentionNeeded,
                    )
                    .with_alert_kind(kind);
                    bridge.apply_event(&waiting, &clock);
                }
                PetState::Working => unreachable!(),
            }
            assert_eq!(bridge.state(), initial);

            let payload = json!({
                (key): name,
                "session_id": "wake-session",
                "seq": 1,
            });
            let bytes = serde_json::to_vec(&payload).expect("serialize event");
            let HookTranslation::Event(event) =
                translate_hook_payload(AgentSource::Codex, &bytes, 0, &env)
                    .expect("hook event translates")
            else {
                panic!("{name} must not be ignored");
            };
            assert_eq!(event.event, expected_kind, "{name}");
            assert_eq!(bridge.apply_event(&event, &clock), ApplyOutcome::Applied);
            assert_eq!(
                bridge.state(),
                PetState::Working,
                "{name} must wake {initial:?}"
            );
        }
    }
}

#[test]
fn codex_nonfatal_tool_errors_and_explicit_denials_classify_safely() {
    let env = HookEnv::default();
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);

    // A failed/retried tool is still live work, not a fatal error spike.
    for (seq, payload) in [
        (
            1_u64,
            json!({
                "hook_event_name": "PostToolUseFailure",
                "session_id": "classify",
                "seq": 1,
                "error": "transient SECRET_TOOL_FAILURE"
            }),
        ),
        (
            2,
            json!({
                "type": "post-tool-use-failed",
                "thread_id": "classify",
                "seq": 2,
                "error": "transient retry"
            }),
        ),
    ] {
        let bytes = serde_json::to_vec(&payload).expect("serialize tool failure");
        if seq == 1 {
            let auto = translate_emit_payload(&bytes, AgentSelection::Auto, 0, &env)
                .expect("auto-detects Codex tool failure");
            assert!(matches!(
                auto,
                EmitTranslation::Event(event) if event.agent == AgentSource::Codex
            ));
        }
        let HookTranslation::Event(event) =
            translate_hook_payload(AgentSource::Codex, &bytes, 0, &env)
                .expect("tool failure translates")
        else {
            panic!("tool failure seq {seq} must not be ignored");
        };
        assert_eq!(event.event, EventKind::ActivityHeartbeat);
        assert_eq!(event.alert_kind, None);
        bridge.apply_event(&event, &clock);
        assert_eq!(bridge.state(), PetState::Working);
    }

    // Camel/kebab permission requests ask for input; a resolved denial fails.
    let request = json!({
        "hook_event_name": "permissionRequest",
        "session_id": "classify",
        "seq": 3
    });
    let HookTranslation::Event(event) = translate_hook_payload(
        AgentSource::Codex,
        &serde_json::to_vec(&request).expect("serialize permission"),
        0,
        &env,
    )
    .expect("permission request translates") else {
        panic!("permission request must not be ignored");
    };
    assert_eq!(event.event, EventKind::AttentionNeeded);
    assert_eq!(event.alert_kind, Some(AlertKind::Input));
    bridge.apply_event(&event, &clock);
    assert_eq!(
        bridge.state(),
        PetState::WaitingInput {
            kind: AlertKind::Input
        }
    );

    for (seq, payload) in [
        (
            4_u64,
            json!({
                "hook_event_name": "approval-resolved",
                "session_id": "classify",
                "seq": 4,
                "decision": "denied",
                "reason": "SECRET_DENIAL_REASON"
            }),
        ),
        (
            5,
            json!({
                "event_name": "permissionDenied",
                "session_id": "classify",
                "seq": 5
            }),
        ),
    ] {
        let bytes = serde_json::to_vec(&payload).expect("serialize denial");
        let HookTranslation::Event(event) =
            translate_hook_payload(AgentSource::Codex, &bytes, 0, &env).expect("denial translates")
        else {
            panic!("denial seq {seq} must not be ignored");
        };
        assert_eq!(event.event, EventKind::TaskFailed);
        assert_eq!(event.alert_kind, Some(AlertKind::Error));
        bridge.apply_event(&event, &clock);
        assert_eq!(
            bridge.state(),
            PetState::WaitingInput {
                kind: AlertKind::Error
            }
        );
    }
}

#[test]
fn codex_rpc_codec_round_trips_and_rejects_malformed_frames() {
    let messages = [
        build_initialize_request(json!(1)),
        build_initialized_notification(),
        build_thread_start_request(json!(2), Some("C:\\fake\\project")),
        build_turn_start_request(json!(3), "thread-1", "secret prompt"),
        build_turn_cancel_request(json!(4), "thread-1"),
        build_success_response(json!(99), json!({"decision": "approved"})),
        build_error_response(json!("err"), -32_000, "bad request"),
    ];
    for message in messages {
        let line = message.encode_line().expect("encode RPC line");
        assert!(line.ends_with(b"\n"));
        let decoded = JsonRpcMessage::decode_line(&line).expect("decode RPC line");
        assert_eq!(decoded, message);
    }

    assert!(matches!(
        JsonRpcMessage::decode_line(b""),
        Err(IpcError::EmptyMessage)
    ));
    assert!(matches!(
        JsonRpcMessage::decode_line(b"not-json"),
        Err(IpcError::Json(_))
    ));
    assert!(matches!(
        JsonRpcMessage::decode_line(&[0xff, 0xfe]),
        Err(IpcError::InvalidUtf8)
    ));
    assert!(matches!(
        JsonRpcMessage::decode_line(b"[]"),
        Err(IpcError::InvalidField { .. })
    ));
    let oversized = vec![b' '; MAX_RPC_LINE_BYTES + 1];
    assert!(matches!(
        JsonRpcMessage::decode_line(&oversized),
        Err(IpcError::MessageTooLarge { .. })
    ));

    let extra_field = br#"{"jsonrpc":"2.0","id":5,"method":"ping","params":{},"extra":true}"#;
    assert!(matches!(
        JsonRpcMessage::decode_line(extra_field),
        Ok(JsonRpcMessage::Request { ref method, .. }) if method == "ping"
    ));
}

#[test]
fn auto_detection_and_explicit_overrides_dispatch_correctly() {
    let env = HookEnv::default();
    let gemini_hook = br#"{"hook_event_name":"BeforeAgent","session_id":"gem-1"}"#;

    let auto_gemini = translate_emit_payload(gemini_hook, AgentSelection::Auto, 1_000, &env)
        .expect("auto Gemini");
    assert!(matches!(
        auto_gemini,
        EmitTranslation::Event(event)
            if event.agent == AgentSource::Gemini && event.event == EventKind::TaskStarted
    ));

    let forced_codex = translate_emit_payload(
        gemini_hook,
        AgentSelection::Fixed(AgentSource::Codex),
        1_000,
        &env,
    )
    .expect("explicit override");
    assert!(matches!(
        forced_codex,
        EmitTranslation::Event(event)
            if event.agent == AgentSource::Codex && event.event == EventKind::TaskStarted
    ));

    let codex_notify = br#"{"type":"agent-turn-complete","thread-id":"codex-thread-1"}"#;
    let auto_codex = translate_emit_payload(codex_notify, AgentSelection::Auto, 1_000, &env)
        .expect("auto Codex");
    assert!(matches!(
        auto_codex,
        EmitTranslation::Event(event)
            if event.agent == AgentSource::Codex
                && event.event == EventKind::TaskCompleted
                && event.session_id == "codex-thread-1"
    ));

    let codex_hook_name = br#"{"hook_event_name":"UserPromptSubmit","thread_id":"codex-thread-1"}"#;
    let auto_codex_name =
        translate_emit_payload(codex_hook_name, AgentSelection::Auto, 1_000, &env)
            .expect("Codex hook_event_name");
    assert!(matches!(
        auto_codex_name,
        EmitTranslation::Event(event)
            if event.agent == AgentSource::Codex && event.event == EventKind::TaskStarted
    ));

    let wire = encode_event_line(&NormalizedEvent::new(
        "wire-1",
        5,
        AgentSource::Gemini,
        EventKind::TaskCompleted,
    ))
    .expect("wire line");
    let wire_auto =
        translate_emit_payload(&wire, AgentSelection::Auto, 1_000, &env).expect("wire passthrough");
    assert!(matches!(
        wire_auto,
        EmitTranslation::Event(event) if event.agent == AgentSource::Gemini
    ));
    assert!(
        translate_emit_payload(
            &wire,
            AgentSelection::Fixed(AgentSource::Codex),
            1_000,
            &env
        )
        .is_err()
    );

    let unknown = br#"{"hook_event_name":"FutureNoise"}"#;
    let ignored = translate_emit_payload(unknown, AgentSelection::Auto, 1_000, &env)
        .expect("unknown event ignored");
    assert!(matches!(
        ignored,
        EmitTranslation::Ignored {
            agent: Some(AgentSource::Gemini),
            reason: IgnoreReason::UnknownEvent
        }
    ));
}

#[test]
fn hook_resilience_privacy_and_classification_edge_cases() {
    let env = HookEnv::default();

    assert!(matches!(
        translate_emit_payload(b"", AgentSelection::Auto, 0, &env),
        Err(IpcError::EmptyMessage)
    ));
    assert!(matches!(
        translate_emit_payload(&[0xff, 0xfe], AgentSelection::Auto, 0, &env),
        Err(IpcError::InvalidUtf8)
    ));
    assert!(translate_emit_payload(b"not-json", AgentSelection::Auto, 0, &env).is_err());
    assert!(translate_emit_payload(b"[]", AgentSelection::Auto, 0, &env).is_err());
    assert!(
        translate_hook_payload(
            AgentSource::Gemini,
            br#"{"session_id":"no-event-name"}"#,
            0,
            &env
        )
        .is_err()
    );
    assert!(
        translate_hook_payload(
            AgentSource::Gemini,
            br#"{"hook_event_name":"BeforeAgent","session_id":"../escape"}"#,
            0,
            &env
        )
        .is_err()
    );

    let env_fallback = HookEnv {
        gemini_session_id: Some("gem-env-session".to_owned()),
        ..HookEnv::default()
    };
    let translation = translate_hook_payload(
        AgentSource::Gemini,
        br#"{"hook_event_name":"BeforeAgent","prompt":"SECRET"}"#,
        12_345,
        &env_fallback,
    )
    .expect("env session fallback");
    let HookTranslation::Event(event) = translation else {
        panic!("expected event");
    };
    assert_eq!(event.session_id, "gem-env-session");
    assert_eq!(event.seq, 12_345);

    // Notification classification: permission/idle -> Input, error -> Error.
    for (payload, expected_alert) in [
        (
            br#"{"hook_event_name":"Notification","notification_type":"ToolPermission"}"#
                .as_slice(),
            AlertKind::Input,
        ),
        (
            br#"{"hook_event_name":"Notification","notification_type":"IdlePrompt"}"#.as_slice(),
            AlertKind::Input,
        ),
        (
            br#"{"hook_event_name":"Notification","notification_type":"SystemError"}"#.as_slice(),
            AlertKind::Error,
        ),
        (
            br#"{"hook_event_name":"Notification","level":"error","message":"API error"}"#
                .as_slice(),
            AlertKind::Error,
        ),
    ] {
        let HookTranslation::Event(event) =
            translate_hook_payload(AgentSource::Gemini, payload, 0, &env)
                .expect("notification translates")
        else {
            panic!("notification must not be ignored");
        };
        assert_eq!(event.event, EventKind::AttentionNeeded);
        assert_eq!(event.alert_kind, Some(expected_alert));
    }

    // Assistant response text mentioning "error" is not an explicit error field.
    let HookTranslation::Event(clean_after_agent) = translate_hook_payload(
        AgentSource::Gemini,
        br#"{"hook_event_name":"AfterAgent","prompt_response":"the word error appears here","stop_hook_active":false}"#,
        0,
        &env,
    )
    .expect("clean AfterAgent")
    else {
        panic!("expected event");
    };
    assert_eq!(clean_after_agent.event, EventKind::TaskCompleted);
    assert_eq!(clean_after_agent.alert_kind, None);

    // Non-fatal tool errors stay heartbeats (no false error state spike).
    let HookTranslation::Event(tool_retry) = translate_hook_payload(
        AgentSource::Gemini,
        br#"{"hook_event_name":"AfterTool","tool_response":{"error":"transient retry"}}"#,
        0,
        &env,
    )
    .expect("AfterTool") else {
        panic!("expected event");
    };
    assert_eq!(tool_retry.event, EventKind::ActivityHeartbeat);

    // Extra + moderately nested unknown fields are ignored safely.
    let mut nested = json!("leaf");
    for _ in 0..30 {
        nested = json!({"level": nested});
    }
    let huge_extra = json!({
        "hook_event_name": "BeforeAgent",
        "session_id": "nested-session",
        "extra": nested,
    });
    let bytes = serde_json::to_vec(&huge_extra).expect("serialize");
    assert!(matches!(
        translate_hook_payload(AgentSource::Gemini, &bytes, 1_000, &env),
        Ok(HookTranslation::Event(event)) if event.event == EventKind::TaskStarted
    ));

    // Excessively deep JSON fails cleanly without panic.
    let mut too_deep = String::from("leaf");
    for _ in 0..200 {
        too_deep = format!("{{\"level\":{too_deep}}}");
    }
    let deep_payload = format!(
        "{{\"hook_event_name\":\"BeforeAgent\",\"session_id\":\"deep-session\",\"extra\":{too_deep}}}"
    );
    assert!(translate_hook_payload(AgentSource::Gemini, deep_payload.as_bytes(), 0, &env).is_err());
}

#[test]
fn large_hook_payloads_stay_small_and_never_leak_sensitive_fields() {
    let env = HookEnv::default();
    let huge_prompt = format!(
        "SECRET_PROMPT_DO_NOT_LEAK sk-FAKE-SECRET-123 {}",
        "x".repeat(180_000)
    );
    let gemini_payload = json!({
        "hook_event_name": "BeforeAgent",
        "session_id": "large-gemini",
        "prompt": huge_prompt,
        "tool_input": {"command": "SECRET_TOOL_OUTPUT_DO_NOT_LEAK"},
        "extra": {"api_key": "sk-FAKE-SECRET-123"},
    });
    let gemini_bytes = serde_json::to_vec(&gemini_payload).expect("serialize gemini");
    assert!(gemini_bytes.len() > 100_000);
    let HookTranslation::Event(gemini_event) =
        translate_hook_payload(AgentSource::Gemini, &gemini_bytes, 1_000, &env)
            .expect("large Gemini hook translates")
    else {
        panic!("expected Gemini event");
    };
    assert_eq!(gemini_event.event, EventKind::TaskStarted);
    assert_no_sensitive_leak(
        &[gemini_event],
        &[
            "SECRET_PROMPT_DO_NOT_LEAK",
            "sk-FAKE-SECRET-123",
            "SECRET_TOOL_OUTPUT_DO_NOT_LEAK",
        ],
    );

    let huge_response = format!(
        "SECRET_ASSISTANT_RESPONSE_DO_NOT_LEAK {}",
        "y".repeat(180_000)
    );
    let codex_payload = json!({
        "type": "agent-turn-complete",
        "thread_id": "large-codex",
        "last-assistant-message": huge_response,
        "input-messages": ["SECRET_PROMPT_DO_NOT_LEAK"],
    });
    let codex_bytes = serde_json::to_vec(&codex_payload).expect("serialize codex");
    let HookTranslation::Event(codex_event) =
        translate_hook_payload(AgentSource::Codex, &codex_bytes, 1_000, &env)
            .expect("large Codex hook translates")
    else {
        panic!("expected Codex event");
    };
    assert_eq!(codex_event.event, EventKind::TaskCompleted);
    assert_no_sensitive_leak(
        &[codex_event],
        &[
            "SECRET_PROMPT_DO_NOT_LEAK",
            "SECRET_ASSISTANT_RESPONSE_DO_NOT_LEAK",
        ],
    );
}

fn exit_command(code: i32) -> Command {
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd");
        command.args(["/C", &format!("exit {code}")]);
        command
    }
    #[cfg(unix)]
    {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("exit {code}")]);
        command
    }
    #[cfg(not(any(windows, unix)))]
    {
        let mut command = Command::new("exit-helper");
        let _ = code;
        command
    }
}

#[test]
fn simulated_abrupt_child_exit_triggers_waiting_input_error() {
    let process = CodexRpcProcess::spawn(exit_command(3)).expect("spawn fake Codex child");
    let event = process
        .recv_timeout(Duration::from_secs(5))
        .expect("child exit must emit a normalized event");
    assert_eq!(event.agent, AgentSource::Codex);
    assert_eq!(event.event, EventKind::TaskFailed);
    assert_eq!(event.alert_kind, Some(AlertKind::Error));

    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    let clock = MockClock::new(1_000);
    assert_eq!(bridge.apply_event(&event, &clock), ApplyOutcome::Applied);
    assert_eq!(
        bridge.state(),
        PetState::WaitingInput {
            kind: AlertKind::Error
        }
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (process.is_running() || process.exit_code().is_none()) {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!process.is_running());
    assert_eq!(process.exit_code(), Some(3));

    let started = Instant::now();
    drop(process);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "child process shutdown must not hang"
    );
}

#[test]
fn clean_child_exit_maps_to_session_ended() {
    let process = CodexRpcProcess::spawn(exit_command(0)).expect("spawn fake Codex child");
    let event = process
        .recv_timeout(Duration::from_secs(5))
        .expect("clean exit event");
    assert_eq!(event.event, EventKind::SessionEnded);
    assert_eq!(event.agent, AgentSource::Codex);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    let clock = MockClock::new(1_000);
    bridge.apply_event(&event, &clock);
    assert_eq!(bridge.state(), PetState::Idle);
}

fn run_cli(
    args: &[&str],
    runtime_root: &Path,
    stdin: Option<&[u8]>,
    extra_env: &[(&str, &str)],
) -> (Output, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_termibble"));
    command
        .args(args)
        .env("TERMIBBLE_RUNTIME_DIR", runtime_root)
        .env_remove("TERMIBBLE_DEBUG")
        .env_remove("TERMIBBLE_SESSION")
        .env_remove("TERMIBBLE_EMIT_STDOUT")
        .env_remove("GEMINI_SESSION_ID")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let started = Instant::now();
    let mut child = command.spawn().expect("spawn termibble binary");
    if let Some(bytes) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        pipe.write_all(bytes).expect("write child stdin");
    }
    let output = child.wait_with_output().expect("wait for termibble");
    (output, started.elapsed())
}

#[test]
fn cli_auto_detection_and_stdout_contract() {
    let root = TestRoot::new("cli-auto-stdout");
    let mut bus = start_bus(root.path());
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);

    // Auto-detected Gemini hook, default stdout is silent.
    let gemini_hook = br#"{"hook_event_name":"BeforeAgent","session_id":"std-gem","seq":1}"#;
    let (output, _) = run_cli(&["emit"], root.path(), Some(gemini_hook), &[]);
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let updates = poll_updates(&mut bridge, &bus, &clock, 1);
    assert_eq!(updates[0].event.agent, AgentSource::Gemini);
    assert_eq!(updates[0].state, PetState::Working);

    // Explicit --stdout json yields exact `{}` for Gemini hooks.
    let (output, _) = run_cli(
        &["emit", "--stdout", "json"],
        root.path(),
        Some(
            br#"{"hook_event_name":"AfterAgent","session_id":"std-gem","seq":2,"prompt_response":"SECRET"}"#,
        ),
        &[],
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{}");
    let updates = poll_updates(&mut bridge, &bus, &clock, 1);
    assert_eq!(updates[0].state, PetState::Completed);

    // Environment override enables `{}` too; CLI --stdout empty wins over env.
    let (output, _) = run_cli(
        &["emit"],
        root.path(),
        Some(br#"{"hook_event_name":"SessionStart","session_id":"std-gem","seq":3}"#),
        &[("TERMIBBLE_EMIT_STDOUT", "json")],
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{}");
    poll_updates(&mut bridge, &bus, &clock, 1);

    let (output, _) = run_cli(
        &["emit", "--stdout", "empty"],
        root.path(),
        Some(br#"{"hook_event_name":"SessionStart","session_id":"std-gem","seq":4}"#),
        &[("TERMIBBLE_EMIT_STDOUT", "json")],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    poll_updates(&mut bridge, &bus, &clock, 1);

    // Codex always gets zero stdout bytes even when --stdout json is passed.
    let (output, _) = run_cli(
        &["emit", "--stdout", "json"],
        root.path(),
        Some(br#"{"type":"user-prompt-submit","thread_id":"std-codex","seq":5}"#),
        &[],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let updates = poll_updates(&mut bridge, &bus, &clock, 1);
    assert_eq!(updates[0].event.agent, AgentSource::Codex);
    assert_eq!(updates[0].state, PetState::Working);

    // Direct manual emit with --stdout json remains silent as well.
    let (output, _) = run_cli(
        &[
            "emit",
            "--agent",
            "gemini",
            "--event",
            "task_started",
            "--agent-session",
            "std-direct",
            "--seq",
            "6",
            "--stdout",
            "json",
        ],
        root.path(),
        None,
        &[],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let updates = poll_updates(&mut bridge, &bus, &clock, 1);
    assert_eq!(updates[0].event.session_id, "std-direct");

    // Malformed or unknown Gemini hooks still print `{}` when requested.
    let (output, _) = run_cli(
        &["emit", "--agent", "gemini", "--stdout", "json"],
        root.path(),
        Some(b"not-json"),
        &[],
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{}");
    assert!(bus.poll().is_none());

    let (output, _) = run_cli(
        &["emit", "--stdout", "json"],
        root.path(),
        Some(br#"{"hook_event_name":"FutureNoise","session_id":"std-gem"}"#),
        &[],
    );
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{}");
    assert!(bus.poll().is_none());

    bus.shutdown();
}

#[test]
fn cli_e2e_gemini_hooks_drive_idle_to_working_to_completed_to_idle() {
    let root = TestRoot::new("cli-e2e-gemini");
    let mut bus = start_bus(root.path());
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);

    let steps: [(u64, &str, PetState); 7] = [
        (
            1,
            r#"{"hook_event_name":"SessionStart","session_id":"e2e-gem"}"#,
            PetState::Idle,
        ),
        (
            2,
            r#"{"hook_event_name":"BeforeAgent","session_id":"e2e-gem"}"#,
            PetState::Working,
        ),
        (
            3,
            r#"{"hook_event_name":"Notification","session_id":"e2e-gem","notification_type":"ToolPermission"}"#,
            PetState::WaitingInput {
                kind: AlertKind::Input,
            },
        ),
        (
            4,
            r#"{"hook_event_name":"BeforeTool","session_id":"e2e-gem","tool_name":"shell","tool_input":{"command":"echo SECRET"}}"#,
            PetState::Working,
        ),
        (
            5,
            r#"{"hook_event_name":"AfterModel","session_id":"e2e-gem"}"#,
            PetState::Working,
        ),
        (
            6,
            r#"{"hook_event_name":"AfterAgent","session_id":"e2e-gem","prompt_response":"SECRET"}"#,
            PetState::Completed,
        ),
        (
            7,
            r#"{"hook_event_name":"SessionEnd","session_id":"e2e-gem"}"#,
            PetState::Idle,
        ),
    ];

    for (seq, payload, expected_state) in steps {
        let seq_arg = seq.to_string();
        let (output, _) = run_cli(
            &["emit", "--seq", seq_arg.as_str()],
            root.path(),
            Some(payload.as_bytes()),
            &[],
        );
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        let updates = poll_updates(&mut bridge, &bus, &clock, 1);
        assert_eq!(updates[0].event.agent, AgentSource::Gemini);
        assert_eq!(updates[0].state, expected_state, "seq {seq}");
    }
    bus.shutdown();
}

#[test]
fn cli_e2e_codex_hooks_drive_idle_to_working_to_completed_to_idle() {
    let root = TestRoot::new("cli-e2e-codex");
    let mut bus = start_bus(root.path());
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);

    let steps: [(u64, &str, PetState); 7] = [
        (
            1,
            r#"{"type":"session-start","thread_id":"e2e-codex"}"#,
            PetState::Idle,
        ),
        (
            2,
            r#"{"type":"user-prompt-submit","thread_id":"e2e-codex"}"#,
            PetState::Working,
        ),
        (
            3,
            r#"{"type":"exec-approval-requested","thread_id":"e2e-codex","command":"echo SECRET"}"#,
            PetState::WaitingInput {
                kind: AlertKind::Input,
            },
        ),
        (
            4,
            r#"{"type":"exec-approval-resolved","thread_id":"e2e-codex"}"#,
            PetState::Working,
        ),
        (
            5,
            r#"{"type":"post-tool-use","thread_id":"e2e-codex","tool_response":"SECRET"}"#,
            PetState::Working,
        ),
        (
            6,
            r#"{"type":"agent-turn-complete","thread_id":"e2e-codex","last-assistant-message":"SECRET"}"#,
            PetState::Completed,
        ),
        (
            7,
            r#"{"type":"turn-cancelled","thread_id":"e2e-codex"}"#,
            PetState::Idle,
        ),
    ];

    for (seq, payload, expected_state) in steps {
        let seq_arg = seq.to_string();
        let (output, _) = run_cli(
            &["emit", "--seq", seq_arg.as_str()],
            root.path(),
            Some(payload.as_bytes()),
            &[],
        );
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        let updates = poll_updates(&mut bridge, &bus, &clock, 1);
        assert_eq!(updates[0].event.agent, AgentSource::Codex);
        assert_eq!(updates[0].state, expected_state, "seq {seq}");
    }
    bus.shutdown();
}

#[test]
fn cli_large_and_oversized_payloads_do_not_leak_in_wire_or_debug_stderr() {
    let root = TestRoot::new("cli-privacy");
    let mut bus = start_bus(root.path());
    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);

    let huge_prompt = format!(
        "SECRET_PROMPT_DO_NOT_LEAK sk-FAKE-SECRET-123 {}",
        "z".repeat(150_000)
    );
    let payload = serde_json::to_vec(&json!({
        "hook_event_name": "BeforeAgent",
        "session_id": "privacy-gem",
        "prompt": huge_prompt,
        "tool_input": {"command": "SECRET_TOOL_OUTPUT_DO_NOT_LEAK"},
    }))
    .expect("serialize large payload");
    let (output, elapsed) = run_cli(
        &["emit", "--seq", "1"],
        root.path(),
        Some(&payload),
        &[("TERMIBBLE_DEBUG", "1")],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty(), "debug mode should log outcome");
    assert!(elapsed < Duration::from_secs(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("SECRET_PROMPT_DO_NOT_LEAK"));
    assert!(!stderr.contains("sk-FAKE-SECRET-123"));
    assert!(!stderr.contains("SECRET_TOOL_OUTPUT_DO_NOT_LEAK"));

    let updates = poll_updates(&mut bridge, &bus, &clock, 1);
    let json = encode_event_json(&updates[0].event).expect("encode event");
    assert!(json.len() <= MAX_WIRE_MESSAGE_BYTES);
    assert!(!json.contains("SECRET"));
    assert!(!json.contains("sk-FAKE"));

    // > 256 KiB stdin is rejected cleanly and silently (except optional debug).
    let oversized = format!(
        r#"{{"hook_event_name":"BeforeAgent","session_id":"privacy-gem","prompt":"SECRET_PROMPT_DO_NOT_LEAK {}"}}"#,
        "q".repeat(270_000)
    );
    let (output, _) = run_cli(
        &["emit", "--agent", "gemini"],
        root.path(),
        Some(oversized.as_bytes()),
        &[("TERMIBBLE_DEBUG", "1")],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("SECRET_PROMPT_DO_NOT_LEAK"));
    assert!(bus.poll().is_none());

    // Unknown events are silent no-ops and never mutate state.
    let before = bridge.state();
    let (output, _) = run_cli(
        &["emit", "--seq", "2"],
        root.path(),
        Some(br#"{"hook_event_name":"FutureNoise","session_id":"privacy-gem","secret":"sk-FAKE-SECRET-123"}"#),
        &[("TERMIBBLE_DEBUG", "1")],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("sk-FAKE-SECRET-123"));
    assert!(bus.poll().is_none());
    assert_eq!(bridge.state(), before);

    // Serde enum diagnostics containing payload text must not reach stderr.
    let (output, _) = run_cli(
        &["emit", "--agent", "codex"],
        root.path(),
        Some(
            br#"{"v":1,"session_id":"privacy-gem","seq":3,"agent":"SECRET_AGENT","event":"SECRET_EVENT"}"#,
        ),
        &[("TERMIBBLE_DEBUG", "1")],
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("SECRET_AGENT"));
    assert!(!stderr.contains("SECRET_EVENT"));
    assert!(bus.poll().is_none());

    bus.shutdown();
}

#[test]
fn codex_turn_start_prompt_is_sent_over_stdin_but_never_emitted() {
    let line = encode_event_line(&NormalizedEvent::new(
        "rpc-session",
        1,
        AgentSource::Codex,
        EventKind::TaskStarted,
    ))
    .expect("encode event");
    assert!(!String::from_utf8_lossy(&line).contains("SECRET"));

    // Builder carries the prompt only in the outbound request to the child.
    let request = build_turn_start_request(json!(1), "thread-1", "SECRET_PROMPT_DO_NOT_LEAK");
    let encoded = request.encode_json().expect("encode request");
    assert!(encoded.contains("SECRET_PROMPT_DO_NOT_LEAK"));

    // Outbound translation emits only the state event, never the prompt.
    let mut translator = CodexRpcTranslator::new();
    let translation = translator.translate_outbound(&request, 1_000);
    let Some(event) = translation.into_event() else {
        panic!("turn/start must emit TaskStarted");
    };
    assert_eq!(event.event, EventKind::TaskStarted);
    assert_eq!(event.agent, AgentSource::Codex);
    let wire = encode_event_json(&event).expect("encode event");
    assert!(!wire.contains("SECRET_PROMPT_DO_NOT_LEAK"));
}
