pub mod clock;
pub mod events;

use std::collections::BTreeMap;

pub use clock::{Clock, MockClock, SystemClock};
pub use events::{
    AgentSource, AlertKind, CURRENT_EVENT_VERSION, EventKind, NormalizedEvent, PetState,
};

pub const DEFAULT_COMPLETION_DURATION_MS: u64 = 150_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    IgnoredSequence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    Expired,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateMachine {
    state: PetState,
    completion_duration_ms: u64,
    completion_deadline_ms: Option<u64>,
    main_turn_active: bool,
    active_subagents: u32,
    pending_completion: bool,
    last_seq_by_session: BTreeMap<String, u64>,
}

impl Default for StateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl StateMachine {
    pub fn new() -> Self {
        Self::with_completion_duration_ms(DEFAULT_COMPLETION_DURATION_MS)
    }

    pub fn with_completion_duration_ms(completion_duration_ms: u64) -> Self {
        Self {
            state: PetState::Idle,
            completion_duration_ms,
            completion_deadline_ms: None,
            main_turn_active: false,
            active_subagents: 0,
            pending_completion: false,
            last_seq_by_session: BTreeMap::new(),
        }
    }

    pub fn with_completion_duration_secs(seconds: u64) -> Self {
        Self::with_completion_duration_ms(seconds.saturating_mul(1_000))
    }

    pub const fn state(&self) -> PetState {
        self.state
    }

    pub const fn completion_duration_ms(&self) -> u64 {
        self.completion_duration_ms
    }

    pub const fn completion_deadline_ms(&self) -> Option<u64> {
        self.completion_deadline_ms
    }

    pub const fn main_turn_active(&self) -> bool {
        self.main_turn_active
    }

    pub const fn active_subagents(&self) -> u32 {
        self.active_subagents
    }

    pub const fn pending_completion(&self) -> bool {
        self.pending_completion
    }

    pub fn apply(&mut self, event: &NormalizedEvent, clock: &dyn Clock) -> ApplyOutcome {
        self.apply_at(event, clock.now_unix_ms())
    }

    pub fn apply_at(&mut self, event: &NormalizedEvent, now_ms: u64) -> ApplyOutcome {
        if !self.accept_sequence(event) {
            return ApplyOutcome::IgnoredSequence;
        }

        self.reduce_event(event, now_ms);
        ApplyOutcome::Applied
    }

    pub fn tick(&mut self, clock: &dyn Clock) -> TickOutcome {
        self.tick_at(clock.now_unix_ms())
    }

    pub fn tick_at(&mut self, now_ms: u64) -> TickOutcome {
        if self.state != PetState::Completed {
            return TickOutcome::Unchanged;
        }

        let Some(deadline_ms) = self.completion_deadline_ms else {
            return TickOutcome::Unchanged;
        };

        if now_ms >= deadline_ms {
            self.reset_to_idle();
            return TickOutcome::Expired;
        }

        TickOutcome::Unchanged
    }

    fn accept_sequence(&mut self, event: &NormalizedEvent) -> bool {
        if event.seq == 0 {
            return true;
        }

        if let Some(last_seq) = self.last_seq_by_session.get(&event.session_id)
            && event.seq <= *last_seq
        {
            return false;
        }

        self.last_seq_by_session
            .insert(event.session_id.clone(), event.seq);
        true
    }

    fn reduce_event(&mut self, event: &NormalizedEvent, now_ms: u64) {
        match event.event {
            EventKind::SessionStarted => self.reset_to_idle(),
            EventKind::TaskStarted => self.start_task(),
            EventKind::ActivityHeartbeat => self.activity_heartbeat(),
            EventKind::SubagentStarted => self.start_subagent(),
            EventKind::SubagentStopped => self.stop_subagent(now_ms),
            EventKind::AttentionNeeded => {
                self.attention_needed(event.alert_kind.unwrap_or(AlertKind::Input));
            }
            EventKind::AttentionResolved => self.attention_resolved(),
            EventKind::TaskCompleted => self.complete_task(now_ms),
            EventKind::TaskCancelled => self.reset_to_idle(),
            EventKind::TaskFailed => self.fail_task(),
            EventKind::SessionEnded => self.reset_to_idle(),
        }
    }

    fn reset_to_idle(&mut self) {
        self.state = PetState::Idle;
        self.completion_deadline_ms = None;
        self.main_turn_active = false;
        self.active_subagents = 0;
        self.pending_completion = false;
    }

    fn start_task(&mut self) {
        self.state = PetState::Working;
        self.completion_deadline_ms = None;
        self.main_turn_active = true;
        self.active_subagents = 0;
        self.pending_completion = false;
    }

    fn activity_heartbeat(&mut self) {
        // Tool/model activity means a live turn is running. Waking from IDLE,
        // COMPLETED, or WAITING_INPUT prevents Ember sleeping when an early
        // prompt hook was missed; WORKING stays a strict no-op for frame_idx.
        if self.state != PetState::Working {
            self.start_task();
        }
    }

    fn start_subagent(&mut self) {
        if self.state != PetState::Working {
            // A subagent can start before (or after a missed) top-level prompt
            // hook. Treat it as live activity and wake every sleeping state.
            self.start_task();
        }
        self.active_subagents = self.active_subagents.saturating_add(1);
        self.completion_deadline_ms = None;
    }

    fn stop_subagent(&mut self, now_ms: u64) {
        if self.state != PetState::Working {
            self.start_task();
            return;
        }
        self.active_subagents = self.active_subagents.saturating_sub(1);

        if self.state == PetState::Working
            && self.active_subagents == 0
            && !self.main_turn_active
            && self.pending_completion
        {
            self.enter_completed(now_ms);
        }
    }

    fn attention_needed(&mut self, kind: AlertKind) {
        self.state = PetState::WaitingInput { kind };
        self.completion_deadline_ms = None;
        self.pending_completion = false;
    }

    fn attention_resolved(&mut self) {
        if matches!(self.state, PetState::WaitingInput { .. }) {
            self.state = PetState::Working;
            self.completion_deadline_ms = None;
            self.main_turn_active = true;
            self.pending_completion = false;
        }
    }

    fn complete_task(&mut self, now_ms: u64) {
        match self.state {
            PetState::Idle => self.enter_completed(now_ms),
            PetState::Working | PetState::WaitingInput { .. } => {
                self.main_turn_active = false;
                if self.active_subagents == 0 {
                    self.enter_completed(now_ms);
                } else {
                    self.state = PetState::Working;
                    self.completion_deadline_ms = None;
                    self.pending_completion = true;
                }
            }
            PetState::Completed => {}
        }
    }

    fn enter_completed(&mut self, now_ms: u64) {
        self.state = PetState::Completed;
        self.completion_deadline_ms = Some(now_ms.saturating_add(self.completion_duration_ms));
        self.pending_completion = false;
    }

    fn fail_task(&mut self) {
        self.state = PetState::WaitingInput {
            kind: AlertKind::Error,
        };
        self.completion_deadline_ms = None;
        self.main_turn_active = false;
        self.active_subagents = 0;
        self.pending_completion = false;
    }
}
