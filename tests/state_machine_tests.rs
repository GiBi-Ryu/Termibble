use termibble::anim_scheduler::{AnimScheduler, AnimTick, animation_spec};
use termibble::core_state::{
    AgentSource, AlertKind, ApplyOutcome, Clock, EventKind, MockClock, NormalizedEvent, PetState,
    StateMachine, TickOutcome,
};

const SESSION: &str = "test-session";

fn event(kind: EventKind) -> NormalizedEvent {
    NormalizedEvent::new(SESSION, 0, AgentSource::Codex, kind)
}

fn event_with_alert(kind: EventKind, alert_kind: Option<AlertKind>) -> NormalizedEvent {
    NormalizedEvent {
        alert_kind,
        ..event(kind)
    }
}

fn numbered_event(seq: u64, kind: EventKind) -> NormalizedEvent {
    NormalizedEvent { seq, ..event(kind) }
}

fn machine_in(state: PetState) -> StateMachine {
    let mut machine = StateMachine::new();
    match state {
        PetState::Idle => {}
        PetState::Working => {
            machine.apply_at(&event(EventKind::TaskStarted), 0);
        }
        PetState::Completed => {
            machine.apply_at(&event(EventKind::TaskStarted), 0);
            machine.apply_at(&event(EventKind::TaskCompleted), 0);
        }
        PetState::WaitingInput { kind } => match kind {
            AlertKind::Input => {
                machine.apply_at(
                    &event_with_alert(EventKind::AttentionNeeded, Some(AlertKind::Input)),
                    0,
                );
            }
            AlertKind::Error => {
                machine.apply_at(&event(EventKind::TaskFailed), 0);
            }
        },
    }
    assert_eq!(machine.state(), state);
    machine
}

#[test]
fn full_state_transition_matrix() {
    use AlertKind::{Error, Input};
    use EventKind::{
        ActivityHeartbeat, AttentionNeeded, AttentionResolved, SessionEnded, SessionStarted,
        SubagentStarted, SubagentStopped, TaskCancelled, TaskCompleted, TaskFailed, TaskStarted,
    };
    use PetState::{Completed, Idle, WaitingInput, Working};

    let cases = [
        // From IDLE
        (Idle, SessionStarted, Idle),
        (Idle, TaskStarted, Working),
        (Idle, ActivityHeartbeat, Idle),
        (Idle, SubagentStarted, Working),
        (Idle, SubagentStopped, Idle),
        (Idle, AttentionNeeded, WaitingInput { kind: Input }),
        (Idle, AttentionResolved, Idle),
        (Idle, TaskCompleted, Idle),
        (Idle, TaskCancelled, Idle),
        (Idle, TaskFailed, WaitingInput { kind: Error }),
        (Idle, SessionEnded, Idle),
        // From WORKING
        (Working, SessionStarted, Idle),
        (Working, TaskStarted, Working),
        (Working, ActivityHeartbeat, Working),
        (Working, SubagentStarted, Working),
        (Working, SubagentStopped, Working),
        (Working, AttentionNeeded, WaitingInput { kind: Input }),
        (Working, AttentionResolved, Working),
        (Working, TaskCompleted, Completed),
        (Working, TaskCancelled, Idle),
        (Working, TaskFailed, WaitingInput { kind: Error }),
        (Working, SessionEnded, Idle),
        // From COMPLETED
        (Completed, SessionStarted, Idle),
        (Completed, TaskStarted, Working),
        (Completed, ActivityHeartbeat, Completed),
        (Completed, SubagentStarted, Working),
        (Completed, SubagentStopped, Completed),
        (Completed, AttentionNeeded, WaitingInput { kind: Input }),
        (Completed, AttentionResolved, Completed),
        (Completed, TaskCompleted, Completed),
        (Completed, TaskCancelled, Idle),
        (Completed, TaskFailed, WaitingInput { kind: Error }),
        (Completed, SessionEnded, Idle),
        // From WAITING_INPUT(Input)
        (WaitingInput { kind: Input }, SessionStarted, Idle),
        (WaitingInput { kind: Input }, TaskStarted, Working),
        (
            WaitingInput { kind: Input },
            ActivityHeartbeat,
            WaitingInput { kind: Input },
        ),
        (
            WaitingInput { kind: Input },
            SubagentStarted,
            WaitingInput { kind: Input },
        ),
        (
            WaitingInput { kind: Input },
            SubagentStopped,
            WaitingInput { kind: Input },
        ),
        (
            WaitingInput { kind: Input },
            AttentionNeeded,
            WaitingInput { kind: Input },
        ),
        (WaitingInput { kind: Input }, AttentionResolved, Working),
        (WaitingInput { kind: Input }, TaskCompleted, Completed),
        (WaitingInput { kind: Input }, TaskCancelled, Idle),
        (
            WaitingInput { kind: Input },
            TaskFailed,
            WaitingInput { kind: Error },
        ),
        (WaitingInput { kind: Input }, SessionEnded, Idle),
        // From WAITING_INPUT(Error)
        (WaitingInput { kind: Error }, SessionStarted, Idle),
        (WaitingInput { kind: Error }, TaskStarted, Working),
        (
            WaitingInput { kind: Error },
            ActivityHeartbeat,
            WaitingInput { kind: Error },
        ),
        (
            WaitingInput { kind: Error },
            SubagentStarted,
            WaitingInput { kind: Error },
        ),
        (
            WaitingInput { kind: Error },
            SubagentStopped,
            WaitingInput { kind: Error },
        ),
        (
            WaitingInput { kind: Error },
            AttentionNeeded,
            WaitingInput { kind: Input },
        ),
        (WaitingInput { kind: Error }, AttentionResolved, Working),
        (WaitingInput { kind: Error }, TaskCompleted, Completed),
        (WaitingInput { kind: Error }, TaskCancelled, Idle),
        (
            WaitingInput { kind: Error },
            TaskFailed,
            WaitingInput { kind: Error },
        ),
        (WaitingInput { kind: Error }, SessionEnded, Idle),
    ];

    for (from, kind, expected) in cases {
        let mut machine = machine_in(from);
        let incoming = if kind == AttentionNeeded {
            event_with_alert(kind, Some(Input))
        } else {
            event(kind)
        };

        assert_eq!(machine.apply_at(&incoming, 0), ApplyOutcome::Applied);
        assert_eq!(
            machine.state(),
            expected,
            "transition failed for ({from:?}, {kind:?})"
        );
    }
}

#[test]
fn completed_expires_at_exact_150_second_deadline() {
    let clock = MockClock::new(1_000);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    machine.apply(&event(EventKind::TaskCompleted), &clock);
    assert_eq!(machine.state(), PetState::Completed);
    assert_eq!(machine.completion_deadline_ms(), Some(151_000));

    clock.advance(149_999);
    assert_eq!(machine.tick(&clock), TickOutcome::Unchanged);
    assert_eq!(machine.state(), PetState::Completed);

    clock.advance(1);
    assert_eq!(machine.tick(&clock), TickOutcome::Expired);
    assert_eq!(machine.state(), PetState::Idle);
    assert_eq!(machine.completion_deadline_ms(), None);
}

#[test]
fn suspend_jump_expires_completed_immediately() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    machine.apply(&event(EventKind::TaskCompleted), &clock);
    clock.advance(3_600_000);

    assert_eq!(machine.tick(&clock), TickOutcome::Expired);
    assert_eq!(machine.state(), PetState::Idle);
}

#[test]
fn task_started_immediately_preempts_completed_and_cancels_timer() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    machine.apply(&event(EventKind::TaskCompleted), &clock);
    assert_eq!(machine.completion_deadline_ms(), Some(150_000));

    clock.advance(50_000);
    machine.apply(&event(EventKind::TaskStarted), &clock);
    assert_eq!(machine.state(), PetState::Working);
    assert_eq!(machine.completion_deadline_ms(), None);

    clock.set(150_000);
    assert_eq!(machine.tick(&clock), TickOutcome::Unchanged);
    assert_eq!(machine.state(), PetState::Working);

    clock.advance(3_600_000);
    assert_eq!(machine.tick(&clock), TickOutcome::Unchanged);
    assert_eq!(machine.state(), PetState::Working);
}

#[test]
fn duplicate_task_completed_does_not_reset_completion_timer() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&numbered_event(1, EventKind::TaskStarted), &clock);
    machine.apply(&numbered_event(2, EventKind::TaskCompleted), &clock);
    assert_eq!(machine.completion_deadline_ms(), Some(150_000));

    clock.advance(40_000);
    assert_eq!(
        machine.apply(&numbered_event(3, EventKind::TaskCompleted), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(machine.state(), PetState::Completed);
    assert_eq!(machine.completion_deadline_ms(), Some(150_000));

    clock.set(150_000);
    assert_eq!(machine.tick(&clock), TickOutcome::Expired);
    assert_eq!(machine.state(), PetState::Idle);
}

#[test]
fn activity_heartbeat_keeps_working_and_does_not_reset_animation_frame() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();
    let mut scheduler = AnimScheduler::new_at(machine.state(), clock.now_unix_ms(), false);

    machine.apply(&event(EventKind::TaskStarted), &clock);
    assert_eq!(
        scheduler.tick(machine.state(), clock.now_unix_ms()),
        AnimTick::Redraw { frame_index: 0 }
    );
    clock.advance(125);
    assert_eq!(
        scheduler.tick(machine.state(), clock.now_unix_ms()),
        AnimTick::Redraw { frame_index: 1 }
    );

    assert_eq!(
        machine.apply(&event(EventKind::ActivityHeartbeat), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(machine.state(), PetState::Working);
    assert_eq!(
        scheduler.tick(machine.state(), clock.now_unix_ms()),
        AnimTick::Unchanged { frame_index: 1 }
    );

    clock.advance(125);
    assert_eq!(
        scheduler.tick(machine.state(), clock.now_unix_ms()),
        AnimTick::Redraw { frame_index: 2 }
    );
}

#[test]
fn subagents_keep_machine_working_until_top_level_turn_completes() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    machine.apply(&event(EventKind::SubagentStarted), &clock);
    assert_eq!(machine.active_subagents(), 1);
    assert_eq!(machine.state(), PetState::Working);

    clock.advance(1_000);
    machine.apply(&event(EventKind::TaskCompleted), &clock);
    assert_eq!(machine.state(), PetState::Working);
    assert_eq!(machine.completion_deadline_ms(), None);
    assert_eq!(machine.active_subagents(), 1);
    assert!(machine.pending_completion());

    clock.advance(1_000_000);
    assert_eq!(machine.tick(&clock), TickOutcome::Unchanged);
    assert_eq!(machine.state(), PetState::Working);

    machine.apply(&event(EventKind::SubagentStopped), &clock);
    assert_eq!(machine.active_subagents(), 0);
    assert_eq!(machine.state(), PetState::Completed);
    assert_eq!(machine.completion_deadline_ms(), Some(1_151_000));
}

#[test]
fn subagent_stop_before_top_level_completion_stays_working() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    machine.apply(&event(EventKind::SubagentStarted), &clock);
    machine.apply(&event(EventKind::SubagentStopped), &clock);
    assert_eq!(machine.active_subagents(), 0);
    assert_eq!(machine.state(), PetState::Working);

    machine.apply(&event(EventKind::TaskCompleted), &clock);
    assert_eq!(machine.state(), PetState::Completed);
    assert_eq!(machine.completion_deadline_ms(), Some(150_000));
}

#[test]
fn subagent_counter_saturates_at_zero() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    for _ in 0..4 {
        machine.apply(&event(EventKind::SubagentStopped), &clock);
    }

    assert_eq!(machine.active_subagents(), 0);
    assert_eq!(machine.state(), PetState::Working);
}

#[test]
fn task_failed_maps_to_error_alert_with_bang_indicator() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    machine.apply(&event(EventKind::TaskFailed), &clock);

    assert_eq!(
        machine.state(),
        PetState::WaitingInput {
            kind: AlertKind::Error
        }
    );
    assert_eq!(AlertKind::Input.glyph(), '?');
    assert_eq!(AlertKind::Error.glyph(), '!');
}

#[test]
fn sequence_deduplication_drops_duplicate_and_out_of_order_events() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    assert_eq!(
        machine.apply(&numbered_event(10, EventKind::TaskStarted), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(
        machine.apply(&numbered_event(10, EventKind::TaskStarted), &clock),
        ApplyOutcome::IgnoredSequence
    );
    assert_eq!(
        machine.apply(&numbered_event(9, EventKind::TaskFailed), &clock),
        ApplyOutcome::IgnoredSequence
    );
    assert_eq!(machine.state(), PetState::Working);

    assert_eq!(
        machine.apply(&numbered_event(11, EventKind::ActivityHeartbeat), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(
        machine.apply(&numbered_event(12, EventKind::TaskCompleted), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(machine.state(), PetState::Completed);
}

#[test]
fn zero_sequence_events_bypass_sequence_deduplication() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    assert_eq!(
        machine.apply(&numbered_event(0, EventKind::TaskStarted), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(
        machine.apply(&numbered_event(0, EventKind::TaskCompleted), &clock),
        ApplyOutcome::Applied
    );
    assert_eq!(machine.state(), PetState::Completed);
}

#[test]
fn no_silence_watchdog_in_working_state() {
    let clock = MockClock::new(0);
    let mut machine = StateMachine::new();

    machine.apply(&event(EventKind::TaskStarted), &clock);
    clock.advance(24 * 60 * 60 * 1_000);

    assert_eq!(machine.tick(&clock), TickOutcome::Unchanged);
    assert_eq!(machine.state(), PetState::Working);

    machine.apply(&event(EventKind::ActivityHeartbeat), &clock);
    assert_eq!(machine.tick(&clock), TickOutcome::Unchanged);
    assert_eq!(machine.state(), PetState::Working);
}

#[test]
fn animation_specs_stay_within_prd_fps_ranges() {
    assert!((500..=1_000).contains(&animation_spec(PetState::Idle).frame_duration_ms));
    assert!((100..=160).contains(&animation_spec(PetState::Working).frame_duration_ms));
    assert!((170..=250).contains(&animation_spec(PetState::Completed).frame_duration_ms));
    assert!(
        (250..=500).contains(
            &animation_spec(PetState::WaitingInput {
                kind: AlertKind::Input
            })
            .frame_duration_ms
        )
    );
}

#[test]
fn animation_scheduler_uses_fixed_timesteps_and_idle_wake_skip() {
    let mut idle = AnimScheduler::new_at(PetState::Idle, 0, false);
    assert_eq!(
        idle.tick(PetState::Idle, 0),
        AnimTick::Unchanged { frame_index: 0 }
    );
    assert_eq!(idle.next_wakeup_delay_ms(0), Some(750));
    assert_eq!(
        idle.tick(PetState::Idle, 749),
        AnimTick::Unchanged { frame_index: 0 }
    );
    assert_eq!(
        idle.tick(PetState::Idle, 750),
        AnimTick::Redraw { frame_index: 1 }
    );

    let mut working = AnimScheduler::new_at(PetState::Working, 0, false);
    assert_eq!(
        working.tick(PetState::Working, 100),
        AnimTick::Unchanged { frame_index: 0 }
    );
    assert_eq!(
        working.tick(PetState::Working, 125),
        AnimTick::Redraw { frame_index: 1 }
    );
    assert_eq!(
        working.tick(PetState::Working, 250),
        AnimTick::Redraw { frame_index: 2 }
    );
}

#[test]
fn animation_scheduler_state_change_resets_to_keyframe_zero() {
    let mut scheduler = AnimScheduler::new_at(PetState::Working, 0, false);
    assert_eq!(
        scheduler.tick(PetState::Working, 375),
        AnimTick::Redraw { frame_index: 3 }
    );
    assert_eq!(
        scheduler.tick(PetState::Completed, 375),
        AnimTick::Redraw { frame_index: 0 }
    );
}

#[test]
fn reduced_motion_bypasses_animation_cycling() {
    let mut scheduler = AnimScheduler::new_at(PetState::Idle, 0, true);

    assert_eq!(
        scheduler.tick(PetState::Idle, 60_000),
        AnimTick::Unchanged { frame_index: 0 }
    );
    assert_eq!(scheduler.next_wakeup_delay_ms(60_000), None);
    assert_eq!(
        scheduler.tick(PetState::Working, 60_000),
        AnimTick::Redraw { frame_index: 0 }
    );
    assert_eq!(
        scheduler.tick(PetState::Working, 120_000),
        AnimTick::Unchanged { frame_index: 0 }
    );
}

#[test]
fn locked_dependencies_compile_on_the_local_target() {
    let _ = std::mem::size_of::<ratatui::layout::Rect>();
    let _ = std::mem::size_of::<crossterm::event::Event>();
    let _ = std::mem::size_of::<notify::RecommendedWatcher>();
    let _ = std::mem::size_of::<tokio::sync::mpsc::Sender<()>>();
    let value = serde_json::json!({ "ready": true });
    assert_eq!(value["ready"], true);
}
