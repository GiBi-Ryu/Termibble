use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use termibble::core_state::{
    AgentSource, AlertKind, ApplyOutcome, Clock, EventKind, MockClock, NormalizedEvent, PetState,
};
use termibble::ipc_bus::emit::{EmitOptions, emit_stdin_payload, prepare_event_from_payload};
use termibble::ipc_bus::protocol::{
    CURRENT_WIRE_VERSION, IpcError, MAX_WIRE_MESSAGE_BYTES, decode_event_line, encode_event_json,
    encode_event_line,
};
use termibble::ipc_bus::session::{
    SessionAgent, SessionDescriptor, load_descriptor_from_dir, read_latest_pointer,
};
use termibble::ipc_bus::{
    BridgeUpdate, EmitOutcome, IncomingEvent, IpcBus, IpcBusConfig, IpcClient, IpcStateBridge,
    Transport, TransportMode, send_tcp_frame, validate_session_id,
};
use termibble::sprite_engine::{SpriteTier, frame};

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
            "termibble-ipc-test-{label}-{}-{counter}-{nanos}",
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

fn bus_config(root: &Path, session_id: &str, transport: TransportMode) -> IpcBusConfig {
    IpcBusConfig::new()
        .with_sessions_root(root)
        .with_session_id(session_id)
        .with_transport(transport)
        .with_channel_capacity(2048)
}

fn start_bus(root: &Path, session_id: &str, transport: TransportMode) -> IpcBus {
    IpcBus::start(bus_config(root, session_id, transport)).expect("start IPC bus")
}

fn event(session_id: &str, seq: u64, agent: AgentSource, kind: EventKind) -> NormalizedEvent {
    NormalizedEvent::new(session_id, seq, agent, kind)
}

fn event_with_alert(
    session_id: &str,
    seq: u64,
    agent: AgentSource,
    kind: EventKind,
    alert_kind: AlertKind,
) -> NormalizedEvent {
    NormalizedEvent::new(session_id, seq, agent, kind).with_alert_kind(alert_kind)
}

fn apply_next(bridge: &mut IpcStateBridge, bus: &IpcBus, clock: &dyn Clock) -> BridgeUpdate {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut updates = bridge.poll(bus, clock);
        if !updates.is_empty() {
            return updates.remove(0);
        }
        thread::sleep(Duration::from_millis(2));
    }
    panic!("timed out waiting for IPC event delivery");
}

fn recv_events(bus: &IpcBus, expected: usize, timeout: Duration) -> Vec<IncomingEvent> {
    let deadline = Instant::now() + timeout;
    let mut received = Vec::new();
    while received.len() < expected && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match bus.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(incoming) => received.push(incoming),
            Err(_) => continue,
        }
    }
    received
}

fn wait_for_rejected(bus: &IpcBus, expected: u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if bus.stats().rejected >= expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "expected at least {expected} rejected frames, observed {:?}",
        bus.stats()
    );
}

fn write_raw_tcp(addr: SocketAddr, bytes: &[u8]) {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect raw TCP client");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");
    let _ = stream.write_all(bytes);
    let _ = stream.flush();
}

fn closed_loopback_addr() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    addr
}

#[test]
fn tcp_events_drive_state_machine_and_preserve_priority_and_timers() {
    let root = TestRoot::new("tcp-state");
    let bus = start_bus(root.path(), "state-session", TransportMode::Both);
    assert!(bus.descriptor().tcp_addr.is_some());
    assert_eq!(bus.descriptor().agent, SessionAgent::Any);
    assert!(root.path().join("latest.json").exists());
    assert!(bus.session_dir().join("session.json").exists());
    assert!(bus.events_path().exists());

    let clock = MockClock::new(1_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());
    let session = "agent-session";

    let working = event(session, 1, AgentSource::Codex, EventKind::TaskStarted);
    assert_eq!(client.send(&working).expect("send"), EmitOutcome::SentTcp);
    let update = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(update.transport, Transport::Tcp);
    assert_eq!(update.outcome, ApplyOutcome::Applied);
    assert_eq!(update.state, PetState::Working);

    let waiting = event_with_alert(
        session,
        2,
        AgentSource::Codex,
        EventKind::AttentionNeeded,
        AlertKind::Input,
    );
    assert_eq!(client.send(&waiting).expect("send"), EmitOutcome::SentTcp);
    let update = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(
        update.state,
        PetState::WaitingInput {
            kind: AlertKind::Input
        }
    );

    let resolved = event(session, 3, AgentSource::Codex, EventKind::AttentionResolved);
    assert_eq!(client.send(&resolved).expect("send"), EmitOutcome::SentTcp);
    assert_eq!(
        apply_next(&mut bridge, &bus, &clock).state,
        PetState::Working
    );

    let error = event(session, 4, AgentSource::Codex, EventKind::TaskFailed);
    assert_eq!(client.send(&error).expect("send"), EmitOutcome::SentTcp);
    let update = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(
        update.state,
        PetState::WaitingInput {
            kind: AlertKind::Error
        }
    );

    let restart = event(session, 5, AgentSource::Codex, EventKind::TaskStarted);
    assert_eq!(client.send(&restart).expect("send"), EmitOutcome::SentTcp);
    assert_eq!(
        apply_next(&mut bridge, &bus, &clock).state,
        PetState::Working
    );

    let completed = event(session, 6, AgentSource::Codex, EventKind::TaskCompleted);
    assert_eq!(client.send(&completed).expect("send"), EmitOutcome::SentTcp);
    let update = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(update.state, PetState::Completed);
    assert_eq!(bridge.machine().completion_deadline_ms(), Some(151_000));

    // Duplicate sequence numbers are dropped without resetting the 150s timer.
    clock.set(10_000);
    assert_eq!(client.send(&completed).expect("send"), EmitOutcome::SentTcp);
    let duplicate = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(duplicate.outcome, ApplyOutcome::IgnoredSequence);
    assert_eq!(duplicate.state, PetState::Completed);
    assert_eq!(bridge.machine().completion_deadline_ms(), Some(151_000));

    clock.set(150_999);
    assert_eq!(bridge.tick(&bus, &clock), PetState::Completed);
    clock.set(151_000);
    assert_eq!(bridge.tick(&bus, &clock), PetState::Idle);

    let idle_transition = event(session, 7, AgentSource::Codex, EventKind::TaskCancelled);
    assert_eq!(
        client.send(&idle_transition).expect("send"),
        EmitOutcome::SentTcp
    );
    assert_eq!(apply_next(&mut bridge, &bus, &clock).state, PetState::Idle);

    // WAITING_INPUT remains semantically distinct for Input vs Error while sharing
    // the same baked waiting_input sprite frames.
    let input_frame = frame(
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        SpriteTier::Standard,
        0,
    )
    .expect("input frame");
    let error_frame = frame(
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        SpriteTier::Standard,
        0,
    )
    .expect("error frame");
    assert_eq!(input_frame.grid, error_frame.grid);
    assert_eq!(input_frame.badge, error_frame.badge);
    assert!(input_frame.indicator.is_none());
    assert!(error_frame.indicator.is_none());
    assert_ne!(
        PetState::WaitingInput {
            kind: AlertKind::Input
        },
        PetState::WaitingInput {
            kind: AlertKind::Error
        }
    );
}

#[test]
fn malformed_oversized_and_truncated_frames_never_poison_listener_or_state() {
    let root = TestRoot::new("malformed");
    let bus = start_bus(root.path(), "malformed-session", TransportMode::Both);
    let addr = bus.tcp_addr().expect("tcp address");
    let clock = MockClock::new(2_000);
    let mut bridge = IpcStateBridge::with_completion_duration_ms(150_000);
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());

    let task_started = event("stateful", 1, AgentSource::Codex, EventKind::TaskStarted);
    let task_completed = event("stateful", 2, AgentSource::Codex, EventKind::TaskCompleted);
    assert_eq!(
        client.send(&task_started).expect("send"),
        EmitOutcome::SentTcp
    );
    apply_next(&mut bridge, &bus, &clock);
    assert_eq!(
        client.send(&task_completed).expect("send"),
        EmitOutcome::SentTcp
    );
    apply_next(&mut bridge, &bus, &clock);
    assert_eq!(bridge.state(), PetState::Completed);
    let deadline = bridge.machine().completion_deadline_ms();
    assert_eq!(deadline, Some(152_000));

    write_raw_tcp(addr, b"not valid json\n");
    wait_for_rejected(&bus, 1, Duration::from_secs(2));

    write_raw_tcp(addr, &[0xff, 0xfe, 0xfd, b'\n']);
    wait_for_rejected(&bus, 2, Duration::from_secs(2));

    let mut unknown_version =
        br#"{"v":99,"session_id":"s","seq":1,"agent":"codex","event":"task_started"}"#.to_vec();
    unknown_version.push(b'\n');
    write_raw_tcp(addr, &unknown_version);
    wait_for_rejected(&bus, 3, Duration::from_secs(2));

    let mut oversized = vec![b' '; MAX_WIRE_MESSAGE_BYTES + 1];
    oversized.push(b'\n');
    write_raw_tcp(addr, &oversized);
    wait_for_rejected(&bus, 4, Duration::from_secs(2));

    // Truncated frame followed by immediate disconnect (EOF mid-frame).
    {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .expect("connect partial client");
        stream
            .write_all(br#"{"v":1,"session_id":"partial""#)
            .expect("partial write");
        // Dropping the stream produces EOF before a newline.
    }
    wait_for_rejected(&bus, 5, Duration::from_secs(2));

    assert!(bridge.poll(&bus, &clock).is_empty());
    assert_eq!(bridge.state(), PetState::Completed);
    assert_eq!(bridge.machine().completion_deadline_ms(), deadline);

    // Exact 4096-byte payload is accepted (leading JSON whitespace is valid JSON).
    let heartbeat = event(
        "stateful",
        3,
        AgentSource::Codex,
        EventKind::ActivityHeartbeat,
    );
    let json = encode_event_json(&heartbeat).expect("encode");
    let padded = format!(
        "{}{}",
        " ".repeat(MAX_WIRE_MESSAGE_BYTES - json.len()),
        json
    );
    assert_eq!(padded.len(), MAX_WIRE_MESSAGE_BYTES);
    let mut boundary_line = padded.into_bytes();
    boundary_line.push(b'\n');
    write_raw_tcp(addr, &boundary_line);
    let update = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(update.outcome, ApplyOutcome::Applied);
    assert_eq!(update.event, heartbeat);
    // Codex activity (e.g. PreToolUse/PreModelRequest) wakes COMPLETED into
    // WORKING and cancels the completion timer.
    assert_eq!(bridge.state(), PetState::Working);
    assert_eq!(bridge.machine().completion_deadline_ms(), None);

    // A subsequent normal client still succeeds.
    let preempt = event("stateful", 4, AgentSource::Codex, EventKind::TaskStarted);
    assert_eq!(client.send(&preempt).expect("send"), EmitOutcome::SentTcp);
    let update = apply_next(&mut bridge, &bus, &clock);
    assert_eq!(update.state, PetState::Working);
    assert_eq!(bridge.machine().completion_deadline_ms(), None);
}

#[test]
fn graceful_shutdown_unblocks_stalled_clients_and_removes_session_artifacts() {
    let root = TestRoot::new("shutdown");
    let mut bus = start_bus(root.path(), "shutdown-session", TransportMode::Both);
    let addr = bus.tcp_addr().expect("tcp address");
    let session_dir = bus.session_dir();
    let events_path = bus.events_path();

    let mut stalled =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect stalled client");
    stalled.write_all(br#"{"v":1,"#).expect("partial write");
    // Intentionally keep `stalled` open while shutting down.

    let started = Instant::now();
    bus.shutdown();
    let elapsed = started.elapsed();
    assert!(bus.is_shutdown());
    assert!(
        elapsed < Duration::from_secs(1),
        "shutdown took too long: {elapsed:?}"
    );
    assert!(
        !session_dir.exists(),
        "owned session directory must be removed"
    );
    assert!(!events_path.exists(), "owned events.jsonl must be removed");
    assert!(read_latest_pointer(root.path()).is_none());
    assert!(
        TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_err(),
        "listener must stop accepting after shutdown"
    );
    drop(stalled);

    // The same session id can be reclaimed cleanly after graceful shutdown.
    let restarted = start_bus(root.path(), "shutdown-session", TransportMode::Both);
    assert_eq!(restarted.session_id(), "shutdown-session");
}

#[test]
fn burst_sequential_and_concurrent_clients_are_delivered_without_deadlock() {
    let root = TestRoot::new("burst");
    let bus = start_bus(root.path(), "burst-session", TransportMode::Both);
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());

    for seq in 1..=100_u64 {
        let incoming = event(
            "sequential",
            seq,
            AgentSource::Codex,
            EventKind::ActivityHeartbeat,
        );
        assert_eq!(client.send(&incoming).expect("send"), EmitOutcome::SentTcp);
    }
    let sequential = recv_events(&bus, 100, Duration::from_secs(5));
    assert_eq!(sequential.len(), 100);

    let mut handles = Vec::new();
    for worker in 0..6_u64 {
        let client = client.clone();
        handles.push(thread::spawn(move || {
            for seq in 1..=25_u64 {
                let incoming = event(
                    &format!("burst-{worker}"),
                    seq,
                    AgentSource::Gemini,
                    EventKind::ActivityHeartbeat,
                );
                let outcome = client.send(&incoming).expect("concurrent send");
                assert!(outcome.delivered(), "expected delivery, got {outcome:?}");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread must not panic");
    }

    let concurrent = recv_events(&bus, 150, Duration::from_secs(10));
    assert_eq!(concurrent.len(), 150);
    let mut unique = BTreeSet::new();
    for incoming in concurrent {
        assert!(unique.insert((incoming.event.session_id, incoming.event.seq)));
    }
    assert_eq!(unique.len(), 150);
    let stats = bus.stats();
    assert_eq!(stats.accepted, 250);
    assert_eq!(stats.dropped, 0);
    assert_eq!(stats.rejected, 0);
}

#[test]
fn forced_tcp_down_falls_back_to_atomic_jsonl_and_tailer_delivers() {
    let root = TestRoot::new("fallback");
    let bus = start_bus(root.path(), "fallback-session", TransportMode::Both);
    let closed_addr = closed_loopback_addr();

    // Rewrite session.json's TCP endpoint to a closed loopback port to simulate a
    // dead TCP listener while the JSONL watcher stays alive.
    let mut descriptor =
        load_descriptor_from_dir(root.path(), "fallback-session").expect("descriptor");
    descriptor.tcp_addr = Some(closed_addr.to_string());
    fs::write(
        bus.paths().session_json_path(),
        serde_json::to_vec(&descriptor).expect("serialize descriptor"),
    )
    .expect("write modified descriptor");

    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());
    let incoming = event(
        "jsonl-session",
        1,
        AgentSource::Gemini,
        EventKind::TaskStarted,
    );
    let outcome = client.send(&incoming).expect("fallback send");
    assert_eq!(outcome, EmitOutcome::SentJsonl);

    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].transport, Transport::Jsonl);
    assert_eq!(received[0].event, incoming);

    // JSONL-only listener advertises no TCP endpoint and still accepts emits.
    let jsonl_root = TestRoot::new("fallback-jsonl-only");
    let jsonl_bus = start_bus(
        jsonl_root.path(),
        "jsonl-only-session",
        TransportMode::Jsonl,
    );
    assert!(jsonl_bus.descriptor().tcp_addr.is_none());
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(jsonl_root.path());
    let second = event(
        "jsonl-session",
        2,
        AgentSource::Gemini,
        EventKind::TaskCompleted,
    );
    assert_eq!(
        client.send(&second).expect("jsonl fallback"),
        EmitOutcome::SentJsonl
    );
    let received = recv_events(&jsonl_bus, 1, Duration::from_secs(3));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].transport, Transport::Jsonl);
    assert_eq!(received[0].event, second);
}

#[test]
fn session_discovery_uses_latest_explicit_override_then_live_scan() {
    let root = TestRoot::new("discovery");
    let bus_a = start_bus(root.path(), "session-a", TransportMode::Both);
    let mut bus_b = start_bus(root.path(), "session-b", TransportMode::Both);

    let latest = read_latest_pointer(root.path()).expect("latest pointer");
    assert_eq!(latest.session_id, "session-b");

    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());
    let to_latest = event("a", 1, AgentSource::Codex, EventKind::TaskStarted);
    assert_eq!(client.send(&to_latest).expect("send"), EmitOutcome::SentTcp);
    assert_eq!(
        recv_events(&bus_b, 1, Duration::from_secs(2))[0].event,
        to_latest
    );
    assert!(bus_a.poll().is_none());

    let explicit = IpcClient::new(TransportMode::Both)
        .with_sessions_root(root.path())
        .with_session("session-a");
    let to_explicit = event("a", 2, AgentSource::Codex, EventKind::TaskCompleted);
    assert_eq!(
        explicit.send(&to_explicit).expect("send explicit"),
        EmitOutcome::SentTcp
    );
    assert_eq!(
        recv_events(&bus_a, 1, Duration::from_secs(2))[0].event,
        to_explicit
    );

    // Stopping the session that owned latest.json removes it; the client then
    // discovers the remaining live session by scanning the sessions root.
    bus_b.shutdown();
    assert!(read_latest_pointer(root.path()).is_none());
    let after_shutdown = event("a", 3, AgentSource::Codex, EventKind::TaskCancelled);
    assert_eq!(
        client.send(&after_shutdown).expect("scan send"),
        EmitOutcome::SentTcp
    );
    assert_eq!(
        recv_events(&bus_a, 1, Duration::from_secs(2))[0].event,
        after_shutdown
    );
}

#[test]
fn stale_endpoint_is_reclaimed_and_live_collision_is_rejected() {
    let root = TestRoot::new("stale");
    let stale_sessions = root.path().join("session-reclaim");
    fs::create_dir_all(&stale_sessions).expect("create stale dir");
    fs::write(stale_sessions.join("stale.txt"), b"leftover").expect("stale marker");
    let stale_descriptor = SessionDescriptor {
        v: CURRENT_WIRE_VERSION,
        session_id: "session-reclaim".to_owned(),
        pid: u32::MAX - 1,
        tcp_addr: Some("127.0.0.1:9".to_owned()),
        jsonl_path: stale_sessions.join("events.jsonl"),
        agent: SessionAgent::Codex,
        started_at_ms: 1,
    };
    fs::write(
        stale_sessions.join("session.json"),
        serde_json::to_vec(&stale_descriptor).expect("serialize stale"),
    )
    .expect("write stale descriptor");

    let bus = start_bus(root.path(), "session-reclaim", TransportMode::Both);
    assert_eq!(bus.descriptor().pid, std::process::id());
    assert!(!stale_sessions.join("stale.txt").exists());

    let collision = IpcBus::start(bus_config(
        root.path(),
        "session-reclaim",
        TransportMode::Both,
    ));
    assert!(matches!(
        collision,
        Err(IpcError::SessionInUse { ref session_id, pid })
            if session_id == "session-reclaim" && pid == std::process::id()
    ));

    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());
    let incoming = event("live", 1, AgentSource::Codex, EventKind::TaskStarted);
    assert_eq!(client.send(&incoming).expect("send"), EmitOutcome::SentTcp);
    assert_eq!(
        recv_events(&bus, 1, Duration::from_secs(2))[0].event,
        incoming
    );
}

#[test]
fn stopped_companion_and_closed_ports_fail_fast_without_files_or_panics() {
    let root = TestRoot::new("stopped");
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());
    let incoming = event("stopped", 1, AgentSource::Codex, EventKind::TaskStarted);

    let started = Instant::now();
    let outcome = client
        .send(&incoming)
        .expect("no active session is a no-op");
    assert_eq!(outcome, EmitOutcome::NoActiveSession);
    assert!(!outcome.delivered());
    assert_eq!(outcome.exit_code(), 0);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(fs::read_dir(root.path()).expect("read root").count(), 0);

    let closed = closed_loopback_addr();
    let line = encode_event_line(&incoming).expect("encode");
    let started = Instant::now();
    let result = send_tcp_frame(closed, &line, Duration::from_millis(10));
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_millis(500));

    let remote: SocketAddr = "192.0.2.1:9999".parse().expect("addr");
    assert!(matches!(
        send_tcp_frame(remote, &line, Duration::from_millis(10)),
        Err(IpcError::InvalidEndpoint(_))
    ));

    // A stale latest.json pointing at a dead PID resolves to no active session.
    let stale_dir = root.path().join("stale-session");
    fs::create_dir_all(&stale_dir).expect("stale dir");
    let stale = SessionDescriptor {
        v: CURRENT_WIRE_VERSION,
        session_id: "stale-session".to_owned(),
        pid: u32::MAX - 1,
        tcp_addr: Some(closed.to_string()),
        jsonl_path: stale_dir.join("events.jsonl"),
        agent: SessionAgent::Any,
        started_at_ms: 1,
    };
    fs::write(
        stale_dir.join("session.json"),
        serde_json::to_vec(&stale).expect("serialize"),
    )
    .expect("write stale");
    fs::write(
        root.path().join("latest.json"),
        serde_json::to_vec(&serde_json::json!({
            "v": 1,
            "session_id": "stale-session",
            "session_json": stale_dir.join("session.json"),
        }))
        .expect("serialize latest"),
    )
    .expect("write latest");
    assert_eq!(
        client.send(&incoming).expect("stale latest is no-op"),
        EmitOutcome::NoActiveSession
    );
    assert!(!stale_dir.join("events.jsonl").exists());
}

#[test]
fn emit_stdin_handles_hooks_malformed_and_oversized_payloads() {
    let root = TestRoot::new("emit-stdin");
    let bus = start_bus(root.path(), "emit-session", TransportMode::Both);
    let options = EmitOptions::new(AgentSource::Gemini, TransportMode::Both)
        .with_sessions_root(Some(root.path().to_path_buf()));

    let hook = br#"{"hook_event_name":"BeforeAgent","session_id":"gem-9a2f","seq":5}"#;
    let mut cursor = std::io::Cursor::new(hook.to_vec());
    assert_eq!(
        emit_stdin_payload(&options, &mut cursor, 1_000, None).expect("emit hook"),
        EmitOutcome::SentTcp
    );
    let received = recv_events(&bus, 1, Duration::from_secs(2));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].event.event, EventKind::TaskStarted);
    assert_eq!(received[0].event.agent, AgentSource::Gemini);
    assert_eq!(received[0].event.session_id, "gem-9a2f");
    assert_eq!(received[0].event.seq, 5);

    let mut malformed = std::io::Cursor::new(b"not-json".to_vec());
    assert!(
        emit_stdin_payload(&options, &mut malformed, 1_000, None).is_err(),
        "malformed hook payloads must be rejected cleanly"
    );
    assert!(bus.poll().is_none());

    let mut oversized = std::io::Cursor::new(vec![b'x'; 256 * 1024 + 1]);
    assert!(matches!(
        emit_stdin_payload(&options, &mut oversized, 1_000, None),
        Err(IpcError::MessageTooLarge { .. })
    ));

    let parsed = prepare_event_from_payload(
        AgentSource::Gemini,
        br#"{"v":1,"session_id":"gem-9a2f","seq":6,"agent":"gemini","event":"task_completed"}"#,
        2_000,
        None,
    )
    .expect("wire envelope");
    assert_eq!(parsed.event, EventKind::TaskCompleted);
    assert_eq!(parsed.seq, 6);
}

#[test]
fn emit_latency_meets_prd_budget_on_loopback() {
    let root = TestRoot::new("latency");
    let bus = start_bus(root.path(), "latency-session", TransportMode::Both);
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());

    for seq in 1..=3_u64 {
        let incoming = event(
            "warmup",
            seq,
            AgentSource::Codex,
            EventKind::ActivityHeartbeat,
        );
        assert!(client.send(&incoming).expect("warmup").delivered());
    }
    let warmup = recv_events(&bus, 3, Duration::from_secs(2));
    assert_eq!(warmup.len(), 3);

    let iterations = 20_u64;
    let started = Instant::now();
    for seq in 1..=iterations {
        let incoming = event(
            "latency",
            seq,
            AgentSource::Codex,
            EventKind::ActivityHeartbeat,
        );
        let outcome = client.send(&incoming).expect("send");
        assert!(outcome.delivered(), "expected delivery, got {outcome:?}");
    }
    let elapsed = started.elapsed();
    let average = elapsed / iterations as u32;
    assert!(
        average < Duration::from_millis(20),
        "average emit latency {average:?} exceeded 20 ms"
    );
    let delivered = recv_events(&bus, iterations as usize, Duration::from_secs(5));
    assert_eq!(delivered.len(), iterations as usize);
}

fn run_cli(args: &[&str], runtime_root: &Path, stdin: Option<&[u8]>) -> (Output, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_termibble"));
    command
        .args(args)
        .env("TERMIBBLE_RUNTIME_DIR", runtime_root)
        .env_remove("TERMIBBLE_DEBUG")
        .env_remove("TERMIBBLE_SESSION")
        .env_remove("GEMINI_SESSION_ID")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
fn cli_emit_delivers_direct_events_and_reads_stdin_with_zero_stdout() {
    let root = TestRoot::new("cli-live");
    let bus = start_bus(root.path(), "cli-session", TransportMode::Both);

    let (output, _) = run_cli(
        &[
            "emit",
            "--agent",
            "codex",
            "--event",
            "task_started",
            "--agent-session",
            "cli-session-id",
            "--seq",
            "7",
        ],
        root.path(),
        None,
    );
    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "emit must write zero stdout bytes"
    );
    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].event.event, EventKind::TaskStarted);
    assert_eq!(received[0].event.agent, AgentSource::Codex);
    assert_eq!(received[0].event.session_id, "cli-session-id");
    assert_eq!(received[0].event.seq, 7);

    let (output, _) = run_cli(
        &[
            "emit",
            "--agent",
            "gemini",
            "--state",
            "waiting_input",
            "--seq",
            "8",
        ],
        root.path(),
        None,
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received[0].event.event, EventKind::AttentionNeeded);
    assert_eq!(received[0].event.alert_kind, Some(AlertKind::Input));

    let (output, _) = run_cli(
        &["emit", "--agent", "codex", "--state", "error", "--seq", "9"],
        root.path(),
        None,
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received[0].event.event, EventKind::TaskFailed);
    assert_eq!(received[0].event.alert_kind, Some(AlertKind::Error));

    let wire =
        br#"{"v":1,"session_id":"pipe-1","seq":10,"agent":"gemini","event":"session_started"}"#;
    let (output, _) = run_cli(&["emit", "--agent", "gemini"], root.path(), Some(wire));
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received[0].event.event, EventKind::SessionStarted);
    assert_eq!(received[0].event.session_id, "pipe-1");

    let gemini_hook = br#"{"hook_event_name":"AfterAgent","session_id":"gem-hook","seq":11}"#;
    let (output, _) = run_cli(
        &["emit", "--agent", "gemini"],
        root.path(),
        Some(gemini_hook),
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received[0].event.event, EventKind::TaskCompleted);
    assert_eq!(received[0].event.agent, AgentSource::Gemini);
}

#[test]
fn cli_emit_jsonl_transport_and_stopped_companion_are_silent_exit_zero() {
    let root = TestRoot::new("cli-jsonl");
    let bus = start_bus(root.path(), "cli-jsonl-session", TransportMode::Both);
    let (output, _) = run_cli(
        &[
            "--ipc",
            "jsonl",
            "emit",
            "--agent",
            "codex",
            "--event",
            "task_started",
            "--seq",
            "1",
        ],
        root.path(),
        None,
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let received = recv_events(&bus, 1, Duration::from_secs(3));
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].transport, Transport::Jsonl);
    assert_eq!(received[0].event.event, EventKind::TaskStarted);

    let stopped_root = TestRoot::new("cli-stopped");
    let (output, elapsed) = run_cli(
        &["emit", "--agent", "codex", "--event", "task_started"],
        stopped_root.path(),
        None,
    );
    assert!(output.status.success(), "stopped companion must exit 0");
    assert!(output.stdout.is_empty());
    assert!(elapsed < Duration::from_secs(2));
    assert_eq!(
        fs::read_dir(stopped_root.path())
            .expect("read stopped root")
            .count(),
        0,
        "emit must not create endpoint files when Termibble is stopped"
    );

    let (output, _) = run_cli(
        &["emit", "--agent", "gemini"],
        stopped_root.path(),
        Some(b"not-json"),
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());

    let (output, _) = run_cli(
        &[
            "emit",
            "--agent",
            "codex",
            "--session",
            "../escape",
            "--event",
            "task_started",
        ],
        stopped_root.path(),
        None,
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        fs::read_dir(stopped_root.path())
            .expect("read stopped root")
            .count(),
        0
    );
}

#[test]
fn cli_emit_invalid_arguments_use_clap_usage_error_without_stdout() {
    let root = TestRoot::new("cli-invalid");

    for args in [
        vec!["emit", "--unknown-flag"],
        vec!["emit", "--agent", "bogus"],
        vec!["emit", "--agent", "codex", "--event", "not_an_event"],
        vec![
            "emit",
            "--agent",
            "codex",
            "--event",
            "task_started",
            "--state",
            "working",
        ],
    ] {
        let (output, _) = run_cli(&args, root.path(), None);
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected usage error for {args:?}"
        );
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn cli_emit_debug_mode_writes_only_stderr_on_failure() {
    let root = TestRoot::new("cli-debug");
    let mut command = Command::new(env!("CARGO_BIN_EXE_termibble"));
    command
        .args(["emit", "--agent", "codex", "--event", "task_started"])
        .env("TERMIBBLE_RUNTIME_DIR", root.path())
        .env("TERMIBBLE_DEBUG", "1")
        .env_remove("TERMIBBLE_SESSION")
        .env_remove("GEMINI_SESSION_ID")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let output = command.output().expect("run termibble");
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn session_id_validation_and_wire_decoder_cover_protocol_edges() {
    assert!(validate_session_id("valid-session_1.0").is_ok());
    assert!(validate_session_id("../traversal").is_err());
    assert!(validate_session_id("bad/name").is_err());
    assert!(validate_session_id("bad\\name").is_err());
    assert!(validate_session_id("con").is_err());
    assert!(validate_session_id(&"a".repeat(129)).is_err());

    let line = encode_event_line(&event(
        "edge",
        1,
        AgentSource::Codex,
        EventKind::AttentionNeeded,
    ))
    .expect("encode");
    let decoded = decode_event_line(&line).expect("decode");
    assert_eq!(decoded.event, EventKind::AttentionNeeded);
    assert!(decoded.alert_kind.is_none());

    let mut oversized = vec![b' '; MAX_WIRE_MESSAGE_BYTES + 1];
    oversized.push(b'\n');
    assert!(matches!(
        decode_event_line(&oversized),
        Err(IpcError::MessageTooLarge { .. })
    ));
}
