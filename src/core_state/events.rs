use serde::{Deserialize, Serialize};

pub const CURRENT_EVENT_VERSION: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Input,
    Error,
}

impl AlertKind {
    pub const fn glyph(self) -> char {
        match self {
            Self::Input => '?',
            Self::Error => '!',
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PetState {
    Idle,
    Working,
    Completed,
    WaitingInput { kind: AlertKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSource {
    Codex,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    SessionStarted,
    TaskStarted,
    ActivityHeartbeat,
    SubagentStarted,
    SubagentStopped,
    AttentionNeeded,
    AttentionResolved,
    TaskCompleted,
    TaskCancelled,
    TaskFailed,
    SessionEnded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedEvent {
    pub v: u8,
    pub session_id: String,
    pub seq: u64,
    pub agent: AgentSource,
    pub event: EventKind,
    #[serde(default)]
    pub alert_kind: Option<AlertKind>,
    #[serde(default)]
    pub subagent: Option<bool>,
}

impl NormalizedEvent {
    pub fn new(
        session_id: impl Into<String>,
        seq: u64,
        agent: AgentSource,
        event: EventKind,
    ) -> Self {
        Self {
            v: CURRENT_EVENT_VERSION,
            session_id: session_id.into(),
            seq,
            agent,
            event,
            alert_kind: None,
            subagent: None,
        }
    }

    pub fn with_alert_kind(mut self, alert_kind: AlertKind) -> Self {
        self.alert_kind = Some(alert_kind);
        self
    }
}
