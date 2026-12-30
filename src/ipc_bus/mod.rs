pub mod emit;
pub mod jsonl;
pub mod protocol;
pub mod session;
pub mod tcp;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::time::Duration;

use crate::cli::IpcMode;
use crate::core_state::{
    AgentSource, ApplyOutcome, Clock, EventKind, NormalizedEvent, PetState, StateMachine,
};
use jsonl::JsonlWatcherHandle;

pub use jsonl::{JsonlTailer, append_encoded_line, append_event_line};
pub use protocol::{
    CURRENT_WIRE_VERSION, IpcError, MAX_SESSION_ID_LEN, MAX_WIRE_MESSAGE_BYTES, decode_event_line,
    encode_event_json, encode_event_line, read_bounded_line, read_bounded_line_until,
    validate_event, validate_session_id,
};
pub use session::{
    LatestSession, RUNTIME_DIR_ENV, SessionAgent, SessionDescriptor, SessionPaths,
    default_sessions_root, generate_session_id, normalize_root, resolve_active_session,
    resolve_sessions_root_from,
};
pub use tcp::{TcpListenerHandle, send_tcp_event, send_tcp_frame};

pub const DEFAULT_CHANNEL_CAPACITY: usize = 256;
pub const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_millis(10);
pub const DEFAULT_SERVER_READ_TIMEOUT: Duration = Duration::from_millis(250);
pub const DEFAULT_CONNECTION_DEADLINE: Duration = Duration::from_millis(1_000);
pub const DEFAULT_SERVER_POLL_INTERVAL: Duration = Duration::from_millis(25);
pub const DEFAULT_JSONL_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportMode {
    #[default]
    Both,
    Tcp,
    Jsonl,
}

impl TransportMode {
    pub const fn includes_tcp(self) -> bool {
        matches!(self, Self::Both | Self::Tcp)
    }

    pub const fn includes_jsonl(self) -> bool {
        matches!(self, Self::Both | Self::Jsonl)
    }
}

impl From<IpcMode> for TransportMode {
    fn from(value: IpcMode) -> Self {
        match value {
            IpcMode::Both => Self::Both,
            IpcMode::Tcp => Self::Tcp,
            IpcMode::Jsonl => Self::Jsonl,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Tcp,
    Jsonl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingEvent {
    pub event: NormalizedEvent,
    pub transport: Transport,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IpcStats {
    pub accepted: u64,
    pub rejected: u64,
    pub dropped: u64,
}

impl IpcStats {
    pub const fn received(self) -> u64 {
        self.accepted
            .saturating_add(self.rejected)
            .saturating_add(self.dropped)
    }
}

#[derive(Debug, Default)]
pub(crate) struct IpcCounters {
    accepted: AtomicU64,
    rejected: AtomicU64,
    dropped: AtomicU64,
}

impl IpcCounters {
    fn snapshot(&self) -> IpcStats {
        IpcStats {
            accepted: self.accepted.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EventSink {
    sender: SyncSender<IncomingEvent>,
    counters: Arc<IpcCounters>,
    transport: Transport,
}

impl EventSink {
    pub(crate) fn deliver(&self, event: NormalizedEvent) {
        match self.sender.try_send(IncomingEvent {
            event,
            transport: self.transport,
        }) {
            Ok(()) => {
                self.counters.accepted.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn reject(&self) {
        self.counters.rejected.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub struct IpcBusConfig {
    pub session_id: Option<String>,
    pub agent: SessionAgent,
    pub transport: TransportMode,
    pub sessions_root: Option<PathBuf>,
    pub channel_capacity: usize,
    pub server_read_timeout: Duration,
    pub connection_deadline: Duration,
    pub server_poll_interval: Duration,
    pub jsonl_poll_interval: Duration,
    pub max_concurrent_connections: usize,
}

impl Default for IpcBusConfig {
    fn default() -> Self {
        Self {
            session_id: None,
            agent: SessionAgent::Any,
            transport: TransportMode::Both,
            sessions_root: None,
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            server_read_timeout: DEFAULT_SERVER_READ_TIMEOUT,
            connection_deadline: DEFAULT_CONNECTION_DEADLINE,
            server_poll_interval: DEFAULT_SERVER_POLL_INTERVAL,
            jsonl_poll_interval: DEFAULT_JSONL_POLL_INTERVAL,
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
        }
    }
}

impl IpcBusConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_agent(mut self, agent: SessionAgent) -> Self {
        self.agent = agent;
        self
    }

    pub fn with_transport(mut self, transport: TransportMode) -> Self {
        self.transport = transport;
        self
    }

    pub fn with_sessions_root(mut self, sessions_root: impl Into<PathBuf>) -> Self {
        self.sessions_root = Some(sessions_root.into());
        self
    }

    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = capacity;
        self
    }
}

#[derive(Debug)]
pub struct IpcBus {
    descriptor: SessionDescriptor,
    paths: SessionPaths,
    receiver: Receiver<IncomingEvent>,
    counters: Arc<IpcCounters>,
    tcp: Option<TcpListenerHandle>,
    jsonl: Option<JsonlWatcherHandle>,
    shutdown_done: bool,
}

/// Alias matching PRD terminology for the listener handle.
pub type IpcServer = IpcBus;
pub type IpcListener = IpcBus;

impl IpcBus {
    pub fn start(config: IpcBusConfig) -> Result<Self, IpcError> {
        let sessions_root = normalize_root(
            config
                .sessions_root
                .clone()
                .unwrap_or_else(default_sessions_root),
        );
        session::ensure_sessions_root(&sessions_root)?;

        let paths = match config.session_id.clone() {
            Some(session_id) => {
                validate_session_id(&session_id)?;
                session::create_owned_session_dir(&sessions_root, &session_id)?
            }
            None => {
                let mut last_conflict = None;
                let mut created = None;
                for _ in 0..8 {
                    let candidate = session::generate_unique_session_id(
                        &sessions_root,
                        session::now_unix_ms(),
                        std::process::id(),
                    );
                    match session::create_owned_session_dir(&sessions_root, &candidate) {
                        Ok(paths) => {
                            created = Some(paths);
                            break;
                        }
                        Err(error @ IpcError::SessionInUse { .. }) => {
                            last_conflict = Some(error);
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => return Err(error),
                    }
                }
                match created {
                    Some(paths) => paths,
                    None => {
                        return Err(last_conflict.unwrap_or_else(|| {
                            IpcError::invalid_field(
                                "session_id",
                                "unable to allocate a unique session id",
                            )
                        }));
                    }
                }
            }
        };
        match Self::start_owned(config, paths.clone()) {
            Ok(bus) => Ok(bus),
            Err(error) => {
                session::cleanup_session(&paths);
                Err(error)
            }
        }
    }

    pub fn bind(config: IpcBusConfig) -> Result<Self, IpcError> {
        Self::start(config)
    }

    fn start_owned(config: IpcBusConfig, paths: SessionPaths) -> Result<Self, IpcError> {
        let capacity = config.channel_capacity.max(1);
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let counters = Arc::new(IpcCounters::default());

        let mut tcp = None;
        let mut tcp_addr = None;
        if config.transport.includes_tcp() {
            let sink = EventSink {
                sender: sender.clone(),
                counters: Arc::clone(&counters),
                transport: Transport::Tcp,
            };
            let (addr, handle) = tcp::spawn_tcp_listener(
                sink,
                config.server_read_timeout,
                config.connection_deadline,
                config.max_concurrent_connections,
                config.server_poll_interval,
            )?;
            tcp_addr = Some(addr);
            tcp = Some(handle);
        }

        let mut jsonl = None;
        if config.transport.includes_jsonl() {
            session::ensure_events_file(&paths.events_jsonl_path())?;
            let sink = EventSink {
                sender: sender.clone(),
                counters: Arc::clone(&counters),
                transport: Transport::Jsonl,
            };
            let handle = JsonlWatcherHandle::spawn(
                paths.events_jsonl_path(),
                paths.session_dir(),
                sink,
                config.jsonl_poll_interval,
            )?;
            jsonl = Some(handle);
        }

        let descriptor = SessionDescriptor {
            v: CURRENT_WIRE_VERSION,
            session_id: paths.session_id().to_owned(),
            pid: std::process::id(),
            tcp_addr: tcp_addr.map(|addr| addr.to_string()),
            jsonl_path: paths.events_jsonl_path(),
            agent: config.agent,
            started_at_ms: session::now_unix_ms(),
        };
        session::write_descriptor(&paths, &descriptor)?;
        session::write_latest_pointer(&paths)?;

        Ok(Self {
            descriptor,
            paths,
            receiver,
            counters,
            tcp,
            jsonl,
            shutdown_done: false,
        })
    }

    pub fn descriptor(&self) -> &SessionDescriptor {
        &self.descriptor
    }

    pub fn paths(&self) -> &SessionPaths {
        &self.paths
    }

    pub fn session_id(&self) -> &str {
        self.paths.session_id()
    }

    pub fn session_dir(&self) -> PathBuf {
        self.paths.session_dir()
    }

    pub fn events_path(&self) -> PathBuf {
        self.paths.events_jsonl_path()
    }

    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.descriptor.tcp_socket_addr().ok().flatten()
    }

    pub fn stats(&self) -> IpcStats {
        self.counters.snapshot()
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown_done
    }

    pub fn poll(&self) -> Option<IncomingEvent> {
        self.receiver.try_recv().ok()
    }

    pub fn try_recv(&self) -> Result<IncomingEvent, TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<IncomingEvent, RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn drain(&self) -> Vec<IncomingEvent> {
        std::iter::from_fn(|| self.receiver.try_recv().ok()).collect()
    }

    pub fn shutdown(&mut self) {
        if let Some(mut tcp) = self.tcp.take() {
            tcp.shutdown();
        }
        if let Some(mut jsonl) = self.jsonl.take() {
            jsonl.shutdown();
        }
        if !self.shutdown_done {
            self.shutdown_done = true;
            session::cleanup_session(&self.paths);
        }
    }
}

impl Drop for IpcBus {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmitOutcome {
    SentTcp,
    SentJsonl,
    NoActiveSession,
    Ignored,
}

impl EmitOutcome {
    pub const fn exit_code(self) -> i32 {
        // The PRD hook safety contract requires exit 0 even when Termibble is stopped.
        0
    }

    pub const fn delivered(self) -> bool {
        matches!(self, Self::SentTcp | Self::SentJsonl)
    }
}

#[derive(Debug, Clone)]
pub struct IpcClient {
    transport: TransportMode,
    sessions_root: Option<PathBuf>,
    session_override: Option<String>,
    session_fallback: bool,
    tcp_timeout: Duration,
}

impl IpcClient {
    pub fn new(transport: TransportMode) -> Self {
        Self {
            transport,
            sessions_root: None,
            session_override: None,
            session_fallback: false,
            tcp_timeout: DEFAULT_CLIENT_TIMEOUT,
        }
    }

    pub fn with_sessions_root(mut self, sessions_root: impl Into<PathBuf>) -> Self {
        self.sessions_root = Some(sessions_root.into());
        self
    }

    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_override = Some(session_id.into());
        self
    }

    /// If an explicit/env session id is stale or missing, retry discovery
    /// through `latest.json` and the live `session.json` scan.
    pub fn with_session_fallback(mut self, fallback: bool) -> Self {
        self.session_fallback = fallback;
        self
    }

    pub fn with_tcp_timeout(mut self, timeout: Duration) -> Self {
        self.tcp_timeout = timeout;
        self
    }

    pub const fn transport(&self) -> TransportMode {
        self.transport
    }

    pub fn send(&self, event: &NormalizedEvent) -> Result<EmitOutcome, IpcError> {
        validate_event(event)?;
        let root = self
            .sessions_root
            .clone()
            .map(normalize_root)
            .unwrap_or_else(default_sessions_root);
        let resolved = match resolve_active_session(&root, self.session_override.as_deref()) {
            Err(IpcError::NoActiveSession)
                if self.session_fallback && self.session_override.is_some() =>
            {
                resolve_active_session(&root, None)
            }
            other => other,
        };
        match resolved {
            Ok(descriptor) => self.send_to_descriptor(&descriptor, event),
            Err(IpcError::NoActiveSession) => Ok(EmitOutcome::NoActiveSession),
            Err(error) => Err(error),
        }
    }

    pub fn send_to_descriptor(
        &self,
        descriptor: &SessionDescriptor,
        event: &NormalizedEvent,
    ) -> Result<EmitOutcome, IpcError> {
        descriptor.validate()?;
        validate_event(event)?;
        let line = encode_event_line(event)?;
        self.send_encoded(descriptor, &line)
    }

    pub fn send_encoded(
        &self,
        descriptor: &SessionDescriptor,
        line: &[u8],
    ) -> Result<EmitOutcome, IpcError> {
        descriptor.validate()?;
        let mut tcp_error = None;
        if self.transport.includes_tcp() {
            match descriptor.tcp_socket_addr()? {
                Some(addr) => match tcp::send_tcp_frame(addr, line, self.tcp_timeout) {
                    Ok(()) => return Ok(EmitOutcome::SentTcp),
                    Err(error) => tcp_error = Some(error),
                },
                None => {
                    tcp_error = Some(IpcError::invalid_field(
                        "tcp_addr",
                        "session has no TCP endpoint",
                    ));
                }
            }
        }

        if self.transport.includes_jsonl() {
            jsonl::append_encoded_line(&descriptor.jsonl_path, line)?;
            return Ok(EmitOutcome::SentJsonl);
        }

        match tcp_error {
            Some(error) => Err(error),
            None => Err(IpcError::NoActiveSession),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeUpdate {
    pub event: NormalizedEvent,
    pub transport: Transport,
    pub outcome: ApplyOutcome,
    pub state: PetState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcStateBridge {
    machine: StateMachine,
    applied: u64,
    ignored_sequences: u64,
}

impl IpcStateBridge {
    pub fn new(machine: StateMachine) -> Self {
        Self {
            machine,
            applied: 0,
            ignored_sequences: 0,
        }
    }

    pub fn with_completion_duration_ms(completion_duration_ms: u64) -> Self {
        Self::new(StateMachine::with_completion_duration_ms(
            completion_duration_ms,
        ))
    }

    pub fn machine(&self) -> &StateMachine {
        &self.machine
    }

    pub fn machine_mut(&mut self) -> &mut StateMachine {
        &mut self.machine
    }

    pub const fn state(&self) -> PetState {
        self.machine.state()
    }

    pub const fn applied_count(&self) -> u64 {
        self.applied
    }

    pub const fn ignored_sequence_count(&self) -> u64 {
        self.ignored_sequences
    }

    pub fn apply_incoming(&mut self, incoming: &IncomingEvent, clock: &dyn Clock) -> BridgeUpdate {
        let outcome = self.apply_event(&incoming.event, clock);
        BridgeUpdate {
            event: incoming.event.clone(),
            transport: incoming.transport,
            outcome,
            state: self.machine.state(),
        }
    }

    pub fn apply_event(&mut self, event: &NormalizedEvent, clock: &dyn Clock) -> ApplyOutcome {
        let resolved = resolve_bridge_event(event, self.machine.state());
        let outcome = self.machine.apply(&resolved, clock);
        match outcome {
            ApplyOutcome::Applied => {
                self.applied = self.applied.saturating_add(1);
            }
            ApplyOutcome::IgnoredSequence => {
                self.ignored_sequences = self.ignored_sequences.saturating_add(1);
            }
        }
        outcome
    }

    pub fn poll(&mut self, bus: &IpcBus, clock: &dyn Clock) -> Vec<BridgeUpdate> {
        let incoming = bus.drain();
        let mut updates = Vec::with_capacity(incoming.len());
        for item in &incoming {
            updates.push(self.apply_incoming(item, clock));
        }
        updates
    }

    /// Drains pending IPC events, then advances the completion timer once.
    pub fn tick(&mut self, bus: &IpcBus, clock: &dyn Clock) -> PetState {
        let _ = self.poll(bus, clock);
        let _ = self.machine.tick(clock);
        self.machine.state()
    }
}

/// Gemini model/tool lifecycle heartbeats are expressed as explicit
/// TaskStarted / AttentionResolved transitions for backwards compatibility.
/// Codex heartbeats rely on `StateMachine`'s own wake-on-activity rule, so
/// Codex activity wakes every sleeping state even without an earlier prompt.
fn resolve_bridge_event(event: &NormalizedEvent, state: PetState) -> NormalizedEvent {
    if event.agent == AgentSource::Gemini && event.event == EventKind::ActivityHeartbeat {
        match state {
            PetState::Idle => {
                let mut resolved = event.clone();
                resolved.event = EventKind::TaskStarted;
                return resolved;
            }
            PetState::WaitingInput { .. } => {
                let mut resolved = event.clone();
                resolved.event = EventKind::AttentionResolved;
                return resolved;
            }
            PetState::Working | PetState::Completed => {}
        }
    }
    event.clone()
}
