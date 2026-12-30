use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::Color;
use serde_json::json;

use termibble::core_state::{
    AgentSource, AlertKind, Clock, EventKind, MockClock, NormalizedEvent, PetState,
};
use termibble::ipc_bus::{IpcBus, IpcBusConfig, IpcClient, TransportMode};
use termibble::sprite_engine::{ColorTier, EmberSprite, SpriteTier, select_tier};
use termibble::tui_shell::{
    ApprovalPrompt, ControllerConfig, DISABLE_BRACKETED_PASTE, DISABLE_MOUSE_CAPTURE,
    DISABLE_SYNCHRONIZED_OUTPUT, InputBar, LEAVE_ALTERNATE_SCREEN, MAX_INPUT_CHARS,
    MAX_TRANSCRIPT_LINE_CHARS, RESET_SCROLL_MARGINS, RESET_SGR, ResizeDebouncer, RunRuntime,
    SHOW_CURSOR, SYNC_BEGIN, SYNC_END, TerminalMode, TranscriptBuffer, TuiController, TuiIntent,
    TuiMode, TuiRuntimeOptions, TuiSessionConfig, WatchRuntime, restore_sequence, solve_watch,
};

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
            "termibble-tui-test-{label}-{}-{counter}-{nanos}",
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

fn test_controller(mode: TuiMode, reduced_motion: bool) -> TuiController {
    TuiController::new(ControllerConfig {
        mode,
        completion_duration_ms: 150_000,
        color_tier: ColorTier::TrueColor,
        force_compact: false,
        reduced_motion,
        debounce_ms: 30,
        max_poll_ms: 25,
    })
}

fn event(seq: u64, kind: EventKind) -> NormalizedEvent {
    NormalizedEvent::new("tui-session", seq, AgentSource::Codex, kind)
}

fn event_with_alert(seq: u64, kind: EventKind, alert: AlertKind) -> NormalizedEvent {
    NormalizedEvent::new("tui-session", seq, AgentSource::Codex, kind).with_alert_kind(alert)
}

fn apply_state(controller: &mut TuiController, state: PetState, clock: &MockClock) {
    match state {
        PetState::Idle => {}
        PetState::Working => {
            controller.apply_event(&event(1, EventKind::TaskStarted), clock);
        }
        PetState::Completed => {
            controller.apply_event(&event(1, EventKind::TaskStarted), clock);
            controller.apply_event(&event(2, EventKind::TaskCompleted), clock);
        }
        PetState::WaitingInput {
            kind: AlertKind::Input,
        } => {
            controller.apply_event(
                &event_with_alert(1, EventKind::AttentionNeeded, AlertKind::Input),
                clock,
            );
        }
        PetState::WaitingInput {
            kind: AlertKind::Error,
        } => {
            controller.apply_event(&event(1, EventKind::TaskFailed), clock);
        }
    }
    assert_eq!(controller.state(), state);
}

fn all_states() -> [PetState; 5] {
    [
        PetState::Idle,
        PetState::Working,
        PetState::Completed,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
    ]
}

fn render_controller(controller: &TuiController, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend terminal");
    terminal
        .draw(|frame| controller.render(frame))
        .expect("controller draw must succeed");
    terminal.backend().buffer().clone()
}

fn render_reference_sprite(
    state: PetState,
    frame_index: usize,
    tier: SpriteTier,
    area: Rect,
    width: u16,
    height: u16,
) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend terminal");
    terminal
        .draw(|frame| {
            if tier != SpriteTier::Hidden
                && let Some(sprite) =
                    EmberSprite::new(state, frame_index, tier, ColorTier::TrueColor)
            {
                frame.render_widget(&sprite, area);
            }
        })
        .expect("reference draw must succeed");
    terminal.backend().buffer().clone()
}

fn cell_tuple(cell: &Cell) -> (String, Color, Color) {
    (cell.symbol().to_owned(), cell.fg, cell.bg)
}

fn buffers_equal(first: &Buffer, second: &Buffer) -> bool {
    if first.area() != second.area() {
        return false;
    }
    let area = *first.area();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let position = Position::new(x, y);
            if cell_tuple(&first[position]) != cell_tuple(&second[position]) {
                return false;
            }
        }
    }
    true
}

fn rects_equal_cells(first: &Buffer, second: &Buffer, rect: Rect) -> bool {
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            let position = Position::new(x, y);
            if cell_tuple(&first[position]) != cell_tuple(&second[position]) {
                return false;
            }
        }
    }
    true
}

fn is_default_cell(cell: &Cell) -> bool {
    cell.symbol() == " " && cell.fg == Color::Reset && cell.bg == Color::Reset
}

fn row_text(buffer: &Buffer, row: u16) -> String {
    let area = *buffer.area();
    (area.x..area.right())
        .map(|x| buffer[Position::new(x, row)].symbol().to_owned())
        .collect()
}

#[test]
fn layout_solver_is_disjoint_and_saturating_across_all_sizes() {
    let sizes = [
        (120_u16, 40_u16),
        (80, 24),
        (60, 20),
        (60, 24),
        (50, 14),
        (40, 12),
        (39, 22),
        (25, 8),
        (24, 10),
        (10, 6),
        (1, 1),
        (0, 0),
    ];
    for (width, height) in sizes {
        for force_compact in [false, true] {
            for show_input in [false, true] {
                let area = Rect::new(5, 2, width, height);
                let layout = termibble::tui_shell::solve(area, force_compact, show_input);
                assert!(
                    layout.is_disjoint(),
                    "overlap for {width}x{height} compact={force_compact} input={show_input}"
                );
                assert_eq!(
                    layout.tier,
                    select_tier(width, height, force_compact),
                    "tier mismatch for {width}x{height}"
                );
                assert_eq!(
                    u32::from(layout.transcript.height)
                        + u32::from(layout.mascot.height)
                        + u32::from(layout.input.height),
                    u32::from(height)
                );
                assert!(layout.transcript.right() <= area.right());
                assert!(layout.mascot.right() <= area.right());
                assert!(layout.input.right() <= area.right());
                assert!(layout.input.bottom() <= area.bottom());
                if show_input {
                    assert_eq!(layout.input.height, 1_u16.min(height));
                } else {
                    assert_eq!(layout.input.height, 0);
                }
            }
        }
        let area = Rect::new(0, 0, width, height);
        let watch = solve_watch(area, false);
        assert_eq!(watch.tier, select_tier(width, height, false));
        assert!(watch.mascot.right() <= area.right());
        assert_eq!(watch.mascot.bottom(), area.bottom());
    }
}

#[test]
fn resize_debouncer_coalesces_rapid_events_within_16_to_50ms_window() {
    assert_eq!(ResizeDebouncer::new(0).debounce_ms(), 16);
    assert_eq!(ResizeDebouncer::new(500).debounce_ms(), 50);

    let mut debouncer = ResizeDebouncer::new(30);
    debouncer.reset(80, 24);
    assert_eq!(debouncer.applied(), Some((80, 24)));

    debouncer.on_resize(60, 20, 1_000);
    debouncer.on_resize(50, 14, 1_015);
    assert_eq!(debouncer.next_wakeup_ms(), Some(1_045));
    assert_eq!(debouncer.poll(1_044), None);
    assert_eq!(debouncer.poll(1_045), Some((50, 14)));
    assert_eq!(debouncer.applied(), Some((50, 14)));
    assert_eq!(debouncer.poll(2_000), None);

    debouncer.on_resize(50, 14, 2_000);
    assert_eq!(debouncer.next_wakeup_ms(), None);
}

#[test]
fn renders_all_states_tiers_and_shared_waiting_frames_without_panics() {
    let clock = MockClock::new(1_000);
    let sizes = [
        (80_u16, 24_u16, SpriteTier::Standard),
        (50, 14, SpriteTier::Compact),
        (30, 10, SpriteTier::Minimal),
        (24, 10, SpriteTier::Hidden),
        (10, 6, SpriteTier::Hidden),
        (1, 1, SpriteTier::Hidden),
        (0, 0, SpriteTier::Hidden),
    ];

    for state in all_states() {
        for (width, height, expected_tier) in sizes {
            for mode in [TuiMode::Watch, TuiMode::Run] {
                let mut controller = test_controller(mode, true);
                apply_state(&mut controller, state, &clock);
                let buffer = render_controller(&controller, width, height);
                let area = Rect::new(0, 0, width, height);

                match mode {
                    TuiMode::Watch => {
                        let layout = controller.watch_layout(area);
                        assert_eq!(layout.tier, expected_tier);
                        if expected_tier == SpriteTier::Hidden {
                            assert!(buffer.content().iter().all(is_default_cell));
                        } else {
                            let reference = render_reference_sprite(
                                state,
                                0,
                                expected_tier,
                                layout.mascot,
                                width,
                                height,
                            );
                            assert!(
                                buffers_equal(&buffer, &reference),
                                "watch render mismatch for {state:?} at {width}x{height}"
                            );
                        }
                    }
                    TuiMode::Run => {
                        let layout = controller.layout(area);
                        assert_eq!(layout.tier, expected_tier);
                        if expected_tier != SpriteTier::Hidden {
                            let reference = render_reference_sprite(
                                state,
                                0,
                                expected_tier,
                                layout.mascot,
                                width,
                                height,
                            );
                            assert!(
                                rects_equal_cells(&buffer, &reference, layout.mascot),
                                "run mascot mismatch for {state:?} at {width}x{height}"
                            );
                        }
                    }
                }
            }
        }
    }

    let mut input_controller = test_controller(TuiMode::Watch, true);
    apply_state(
        &mut input_controller,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        &clock,
    );
    let mut error_controller = test_controller(TuiMode::Watch, true);
    apply_state(
        &mut error_controller,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        &clock,
    );
    assert!(buffers_equal(
        &render_controller(&input_controller, 80, 24),
        &render_controller(&error_controller, 80, 24)
    ));
}

#[test]
fn working_animation_redraws_only_mascot_cells_on_schedule() {
    let clock = MockClock::new(1_000);
    let mut controller = test_controller(TuiMode::Watch, false);
    controller.apply_event(&event(1, EventKind::TaskStarted), &clock);
    controller.clear_dirty();

    let before = render_controller(&controller, 80, 24);
    assert!(!controller.advance(&clock));
    clock.advance(124);
    assert!(!controller.advance(&clock));
    assert_eq!(controller.frame_index(), 0);
    clock.advance(1);
    assert!(controller.advance(&clock));
    assert_eq!(controller.frame_index(), 1);
    controller.clear_dirty();
    assert!(!controller.advance(&clock));

    let after = render_controller(&controller, 80, 24);
    let layout = controller.watch_layout(Rect::new(0, 0, 80, 24));
    let mut changed = Vec::new();
    for y in 0..24 {
        for x in 0..80 {
            let position = Position::new(x, y);
            if cell_tuple(&before[position]) != cell_tuple(&after[position]) {
                changed.push(position);
            }
        }
    }
    assert!(!changed.is_empty(), "animation frame must change cells");
    for position in changed {
        assert!(
            layout.mascot.contains(position),
            "animation changed a cell outside mascot rect: {position:?}"
        );
    }
}

#[test]
fn no_color_tier_renders_without_colored_cells() {
    let mut controller = TuiController::new(ControllerConfig {
        mode: TuiMode::Run,
        completion_duration_ms: 150_000,
        color_tier: ColorTier::NoColor,
        force_compact: false,
        reduced_motion: true,
        debounce_ms: 30,
        max_poll_ms: 25,
    });
    controller.push_transcript_line("transcript");
    for character in "prompt".chars() {
        let _ = controller
            .handle_key_event(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
    let buffer = render_controller(&controller, 80, 24);
    assert!(
        buffer
            .content()
            .iter()
            .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
    );
}

#[test]
fn heartbeat_does_not_dirty_or_reset_active_animation() {
    let clock = MockClock::new(1_000);
    let mut controller = test_controller(TuiMode::Watch, false);
    controller.apply_event(&event(1, EventKind::TaskStarted), &clock);
    clock.advance(125);
    assert!(controller.advance(&clock));
    assert_eq!(controller.frame_index(), 1);
    controller.clear_dirty();

    let applied = controller.apply_event(&event(2, EventKind::ActivityHeartbeat), &clock);
    assert!(!applied);
    assert!(!controller.is_dirty());
    assert_eq!(controller.frame_index(), 1);
    assert!(!controller.advance(&clock));
    assert_eq!(controller.frame_index(), 1);
}

#[test]
fn idle_and_completed_timer_ticks_only_mark_dirty_when_needed() {
    let clock = MockClock::new(1_000);
    let mut idle = test_controller(TuiMode::Watch, true);
    idle.clear_dirty();
    let _ = idle.advance(&clock);
    idle.clear_dirty();
    clock.advance(100);
    assert!(!idle.advance(&clock));
    assert!(!idle.is_dirty());
    assert!(
        idle.next_wakeup_delay_ms(clock.now_unix_ms()) <= termibble::tui_shell::DEFAULT_MAX_POLL_MS
    );

    let timer_clock = MockClock::new(0);
    let mut completed = test_controller(TuiMode::Watch, true);
    completed.apply_event(&event(1, EventKind::TaskStarted), &timer_clock);
    completed.apply_event(&event(2, EventKind::TaskCompleted), &timer_clock);
    assert_eq!(completed.state(), PetState::Completed);
    completed.clear_dirty();

    timer_clock.advance(149_999);
    assert!(!completed.advance(&timer_clock));
    assert_eq!(completed.state(), PetState::Completed);
    timer_clock.advance(1);
    assert!(completed.advance(&timer_clock));
    assert_eq!(completed.state(), PetState::Idle);
    assert!(completed.is_dirty());
}

fn send_ipc_and_wait(
    client: &IpcClient,
    controller: &mut TuiController,
    bus: &IpcBus,
    clock: &MockClock,
    normalized: &NormalizedEvent,
    expected_state: PetState,
) {
    let outcome = client.send(normalized).expect("send IPC event");
    assert!(outcome.delivered(), "expected delivery, got {outcome:?}");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        controller.step(bus, clock);
        if controller.state() == expected_state {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    panic!(
        "timed out waiting for state {expected_state:?}, current {:?}",
        controller.state()
    );
}

#[test]
fn ipc_events_update_controller_and_rendered_buffers_through_all_states() {
    let root = TestRoot::new("ipc-e2e");
    let bus = IpcBus::start(
        IpcBusConfig::new()
            .with_sessions_root(root.path())
            .with_session_id("tui-session")
            .with_transport(TransportMode::Both)
            .with_channel_capacity(256),
    )
    .expect("start IPC bus");
    let client = IpcClient::new(TransportMode::Both).with_sessions_root(root.path());
    let clock = MockClock::new(1_000);
    let mut controller = test_controller(TuiMode::Watch, false);

    let assert_buffer = |controller: &TuiController, state: PetState| {
        let buffer = render_controller(controller, 80, 24);
        let layout = controller.watch_layout(Rect::new(0, 0, 80, 24));
        let reference = render_reference_sprite(
            state,
            controller.frame_index(),
            layout.tier,
            layout.mascot,
            80,
            24,
        );
        assert!(
            buffers_equal(&buffer, &reference),
            "buffer mismatch for {state:?}"
        );
    };

    assert_buffer(&controller, PetState::Idle);

    send_ipc_and_wait(
        &client,
        &mut controller,
        &bus,
        &clock,
        &event_with_alert(1, EventKind::AttentionNeeded, AlertKind::Input),
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
    );
    assert_buffer(
        &controller,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
    );

    send_ipc_and_wait(
        &client,
        &mut controller,
        &bus,
        &clock,
        &event(2, EventKind::TaskFailed),
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
    );
    assert_buffer(
        &controller,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
    );

    send_ipc_and_wait(
        &client,
        &mut controller,
        &bus,
        &clock,
        &event(3, EventKind::TaskStarted),
        PetState::Working,
    );
    assert_buffer(&controller, PetState::Working);

    send_ipc_and_wait(
        &client,
        &mut controller,
        &bus,
        &clock,
        &event(4, EventKind::TaskCompleted),
        PetState::Completed,
    );
    assert_buffer(&controller, PetState::Completed);

    clock.advance(150_000);
    assert!(controller.advance(&clock));
    assert_eq!(controller.state(), PetState::Idle);
    assert_buffer(&controller, PetState::Idle);

    send_ipc_and_wait(
        &client,
        &mut controller,
        &bus,
        &clock,
        &event(5, EventKind::TaskStarted),
        PetState::Working,
    );
    send_ipc_and_wait(
        &client,
        &mut controller,
        &bus,
        &clock,
        &event(6, EventKind::TaskCancelled),
        PetState::Idle,
    );
    assert_buffer(&controller, PetState::Idle);
}

#[test]
fn rapid_twenty_resizes_preserve_state_and_never_overlap() {
    let clock = MockClock::new(1_000);
    let mut controller = test_controller(TuiMode::Run, false);
    controller.apply_event(&event(1, EventKind::TaskStarted), &clock);
    clock.set(1_125);
    assert!(controller.advance(&clock));
    assert_eq!(controller.state(), PetState::Working);
    assert_eq!(controller.frame_index(), 1);
    controller.clear_dirty();

    let sizes = [
        (120_u16, 40_u16),
        (80, 24),
        (60, 20),
        (50, 14),
        (40, 12),
        (30, 10),
        (24, 10),
        (10, 6),
        (1, 1),
        (0, 0),
        (80, 24),
        (50, 14),
        (30, 10),
        (24, 10),
        (120, 40),
        (60, 20),
        (39, 22),
        (25, 8),
        (10, 6),
        (80, 24),
    ];
    for (index, (width, height)) in sizes.iter().enumerate() {
        let now = 1_125 + index as u64;
        controller.on_resize(*width, *height, now);
        let area = Rect::new(0, 0, *width, *height);
        let layout = controller.layout(area);
        assert!(layout.is_disjoint(), "overlap at {width}x{height}");
        let buffer = render_controller(&controller, *width, *height);
        if layout.tier != SpriteTier::Hidden {
            let reference = render_reference_sprite(
                PetState::Working,
                1,
                layout.tier,
                layout.mascot,
                *width,
                *height,
            );
            assert!(rects_equal_cells(&buffer, &reference, layout.mascot));
        }
    }

    let final_deadline = 1_125 + (sizes.len() as u64 - 1) + 30;
    clock.set(final_deadline);
    assert!(controller.advance(&clock));
    assert_eq!(controller.viewport(), Some((80, 24)));
    assert_eq!(controller.state(), PetState::Working);
    assert_eq!(controller.frame_index(), 1);
    assert!(controller.is_dirty());

    let final_buffer = render_controller(&controller, 80, 24);
    assert!(!final_buffer.content().iter().all(is_default_cell));
}

#[test]
fn transcript_is_bounded_scrollable_and_sanitizes_terminal_control_sequences() {
    let mut transcript = TranscriptBuffer::new(5);
    for index in 0..10 {
        transcript.push_line(&format!("line {index}"));
    }
    assert_eq!(transcript.len(), 5);
    assert_eq!(
        transcript.lines().collect::<Vec<_>>(),
        vec!["line 5", "line 6", "line 7", "line 8", "line 9"]
    );
    assert_eq!(
        transcript.visible_lines(3),
        vec!["line 7", "line 8", "line 9"]
    );
    transcript.scroll_up(1);
    assert_eq!(
        transcript.visible_lines(3),
        vec!["line 6", "line 7", "line 8"]
    );
    transcript.scroll_down(1);
    assert_eq!(
        transcript.visible_lines(3),
        vec!["line 7", "line 8", "line 9"]
    );
    transcript.scroll_to_top();
    assert_eq!(
        transcript.visible_lines(3),
        vec!["line 5", "line 6", "line 7"]
    );
    transcript.scroll_to_bottom();
    assert_eq!(transcript.visible_lines(0), Vec::<&str>::new());

    let mut streamed = TranscriptBuffer::new(16);
    streamed.push_delta("assistant", "hel");
    streamed.push_delta("assistant", "lo");
    assert_eq!(streamed.lines().collect::<Vec<_>>(), vec!["hello"]);
    streamed.push_delta("assistant", " world\nnext");
    assert_eq!(
        streamed.lines().collect::<Vec<_>>(),
        vec!["hello world", "next"]
    );
    streamed.push_line("\u{1b}[31mred\u{1b}[0m\t\u{1b}]0;title\u{7}ok\u{0}");
    assert_eq!(streamed.lines().last(), Some("red    ok"));

    let long = "x".repeat(MAX_TRANSCRIPT_LINE_CHARS + 100);
    streamed.push_line(&long);
    assert_eq!(
        streamed.lines().last().map(|line| line.chars().count()),
        Some(MAX_TRANSCRIPT_LINE_CHARS)
    );
    assert!(
        streamed
            .lines()
            .last()
            .is_some_and(|line| line.ends_with("..."))
    );
}

#[test]
fn input_bar_supports_editing_paste_history_and_capacity_limits() {
    let mut input = InputBar::with_history_capacity(3);
    assert!(input.insert_char('h'));
    assert!(input.insert_char('i'));
    assert_eq!(input.text(), "hi");
    assert!(input.move_left());
    assert!(input.insert_char('!'));
    assert_eq!(input.text(), "h!i");
    assert_eq!(input.cursor(), 2);
    assert!(input.backspace());
    assert_eq!(input.text(), "hi");
    assert!(input.delete());
    assert_eq!(input.text(), "h");

    assert!(input.insert_paste(" a\nb\tc\r"));
    assert_eq!(input.text(), "h a b c");
    assert!(!input.text().contains(['\n', '\r', '\t']));

    assert_eq!(input.take_input().as_deref(), Some("h a b c"));
    assert!(input.is_empty());
    assert_eq!(input.history_len(), 1);

    for entry in ["first", "second", "third", "fourth"] {
        input.push_history(entry);
    }
    assert_eq!(
        input.history_entries().collect::<Vec<_>>(),
        vec!["second", "third", "fourth"]
    );
    assert!(input.history_prev());
    assert_eq!(input.text(), "fourth");
    assert!(input.history_prev());
    assert_eq!(input.text(), "third");
    assert!(input.history_prev());
    assert_eq!(input.text(), "second");
    assert!(!input.history_prev());
    assert!(input.history_next());
    assert_eq!(input.text(), "third");
    assert!(input.history_next());
    assert_eq!(input.text(), "fourth");
    assert!(input.history_next());
    assert_eq!(input.text(), "");

    let mut capped = InputBar::new();
    for _ in 0..MAX_INPUT_CHARS + 100 {
        capped.insert_char('a');
    }
    assert_eq!(capped.char_count(), MAX_INPUT_CHARS);
}

#[test]
fn run_mode_handles_input_approvals_scrolling_and_quit_keys() {
    let mut controller = test_controller(TuiMode::Run, true);
    controller.push_transcript_line("line 1");
    controller.push_transcript_line("line 2");

    for character in "hello".chars() {
        let _ = controller
            .handle_key_event(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
    assert_eq!(controller.input().text(), "hello");
    assert_eq!(
        controller.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiIntent::SubmitPrompt("hello".to_owned())
    );
    assert!(controller.input().is_empty());

    let draft = "draft".to_owned();
    for character in draft.chars() {
        let _ = controller
            .handle_key_event(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
    assert_eq!(
        controller.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiIntent::Redraw
    );
    assert!(controller.input().is_empty());
    assert_eq!(
        controller.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiIntent::Quit
    );
    assert_eq!(
        controller.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        TuiIntent::Quit
    );

    for _ in 0..20 {
        controller.push_transcript_line("scroll line");
    }
    controller.clear_dirty();
    assert_eq!(
        controller.handle_key_event(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
        TuiIntent::Redraw
    );
    assert!(controller.transcript().scroll_offset() > 0);
    assert_eq!(
        controller.handle_key_event(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
        TuiIntent::Redraw
    );
    assert_eq!(controller.transcript().scroll_offset(), 0);

    controller.set_pending_approval(ApprovalPrompt {
        request_id: json!(99),
        method: "item/commandExecution/requestApproval".to_owned(),
        summary: "run command".to_owned(),
    });
    let approve =
        controller.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert_eq!(
        approve,
        TuiIntent::ResolveApproval {
            request_id: json!(99),
            approved: true
        }
    );
    assert!(controller.pending_approval().is_none());

    controller.set_pending_approval(ApprovalPrompt {
        request_id: json!(100),
        method: "item/fileChange/requestApproval".to_owned(),
        summary: "edit file".to_owned(),
    });
    let deny = controller.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        deny,
        TuiIntent::ResolveApproval {
            request_id: json!(100),
            approved: false
        }
    );
    assert!(controller.pending_approval().is_none());

    assert!(controller.handle_mouse(MouseEventKind::ScrollUp));
    assert!(controller.handle_mouse(MouseEventKind::ScrollDown));
}

#[test]
fn run_mode_renders_three_disjoint_bands_and_approval_controls() {
    let mut controller = test_controller(TuiMode::Run, true);
    controller.push_transcript_line("transcript line");
    for character in "prompt".chars() {
        let _ = controller
            .handle_key_event(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }
    let buffer = render_controller(&controller, 80, 24);
    let layout = controller.layout(Rect::new(0, 0, 80, 24));
    assert_eq!(layout.tier, SpriteTier::Standard);
    assert!(layout.is_disjoint());
    assert!(row_text(&buffer, layout.transcript.y).contains("transcript line"));
    assert!(row_text(&buffer, layout.input.y).starts_with("> prompt"));

    let reference = render_reference_sprite(PetState::Idle, 0, layout.tier, layout.mascot, 80, 24);
    assert!(rects_equal_cells(&buffer, &reference, layout.mascot));

    controller.set_pending_approval(ApprovalPrompt {
        request_id: json!(7),
        method: "approval".to_owned(),
        summary: "approve?".to_owned(),
    });
    let approval_buffer = render_controller(&controller, 80, 24);
    let input_row = row_text(&approval_buffer, layout.input.y);
    assert!(input_row.contains("[Y] Approve"));
    assert!(input_row.contains("[N] Deny"));
}

#[test]
fn watch_keys_quit_and_pasted_text_is_ignored_in_watch_mode() {
    let mut watch = test_controller(TuiMode::Watch, true);
    assert_eq!(
        watch.handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        TuiIntent::Quit
    );
    assert_eq!(
        watch.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        TuiIntent::Quit
    );
    assert_eq!(
        watch.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        TuiIntent::Quit
    );
    assert_eq!(watch.handle_paste("ignored"), TuiIntent::None);
}

#[test]
fn watch_runtime_lifecycle_cleans_session_descriptors() {
    let root = TestRoot::new("watch-lifecycle");
    let session_dir = root.path().join("watch-tui-session");
    let config = TuiSessionConfig {
        session_id: Some("watch-tui-session".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime =
        WatchRuntime::start(config.clone(), TuiRuntimeOptions::default()).expect("watch starts");
    assert!(session_dir.join("session.json").exists());
    assert!(root.path().join("latest.json").exists());
    let _ = runtime.step();
    runtime.shutdown();
    assert!(!session_dir.exists());
    assert!(!root.path().join("latest.json").exists());

    let runtime = WatchRuntime::start(config, TuiRuntimeOptions::default()).expect("watch starts");
    assert!(session_dir.join("session.json").exists());
    drop(runtime);
    assert!(!session_dir.exists());
    assert!(!root.path().join("latest.json").exists());
}

#[test]
fn terminal_restore_sequence_is_ordered_idempotent_and_has_no_full_clear() {
    let mut mode = TerminalMode {
        alternate_screen: true,
        raw_mode: true,
        cursor_hidden: true,
        mouse_capture: true,
        bracketed_paste: true,
        synchronized_output: true,
    };
    let bytes = restore_sequence(&mut mode);
    let text = String::from_utf8(bytes).expect("escape sequences are UTF-8");
    let order = [
        SHOW_CURSOR,
        RESET_SCROLL_MARGINS,
        RESET_SGR,
        DISABLE_MOUSE_CAPTURE,
        DISABLE_BRACKETED_PASTE,
        DISABLE_SYNCHRONIZED_OUTPUT,
        LEAVE_ALTERNATE_SCREEN,
    ];
    let positions = order
        .map(|sequence| text.find(sequence).expect("restore sequence present"))
        .to_vec();
    assert!(positions.windows(2).all(|window| window[0] < window[1]));
    assert!(
        !text.contains("\x1b[2J"),
        "restore must never clear scrollback"
    );
    assert_eq!(mode, TerminalMode::default());
    assert!(restore_sequence(&mut mode).is_empty());
    assert_eq!(SYNC_BEGIN, "\x1b[?2026h");
    assert_eq!(SYNC_END, "\x1b[?2026l");
    assert!(!SYNC_BEGIN.contains("2J"));
}

fn script_command(root: &Path, exit_code: i32, output_path: &Path) -> Command {
    #[cfg(windows)]
    let mut command = {
        let script = root.join("fake_codex.cmd");
        let contents = format!(
            "@echo off\r\n> \"%TERMIBBLE_TEST_OUT%\" echo %TERMIBBLE_SESSION%\r\n>> \"%TERMIBBLE_TEST_OUT%\" echo %TERMIBBLE_RUNTIME_DIR%\r\nexit /b {exit_code}\r\n"
        );
        fs::write(&script, contents).expect("write fake codex batch script");
        let mut command = Command::new("cmd");
        command.arg("/C").arg(script);
        command
    };
    #[cfg(unix)]
    let mut command = {
        let script = root.join("fake_codex.sh");
        let contents = format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$TERMIBBLE_SESSION\" \"$TERMIBBLE_RUNTIME_DIR\" > \"$TERMIBBLE_TEST_OUT\"\nexit {exit_code}\n"
        );
        fs::write(&script, contents).expect("write fake codex shell script");
        let mut command = Command::new("sh");
        command.arg(script);
        command
    };
    #[cfg(not(any(windows, unix)))]
    let mut command = Command::new("exit-helper");
    command.env("TERMIBBLE_TEST_OUT", output_path);
    command
}

#[test]
fn run_runtime_injects_session_env_and_propagates_child_exit_codes() {
    for exit_code in [0_i32, 7] {
        let root = TestRoot::new(&format!("run-exit-{exit_code}"));
        let output_path = root.path().join("child-env.txt");
        let session_id = format!("run-tui-{exit_code}");
        let config = TuiSessionConfig {
            session_id: Some(session_id.clone()),
            runtime_dir: Some(root.path().to_path_buf()),
            transport: TransportMode::Both,
            ..TuiSessionConfig::default()
        };
        let command = script_command(root.path(), exit_code, &output_path);
        let mut runtime =
            RunRuntime::start_with_command(config, None, command, TuiRuntimeOptions::default())
                .expect("run runtime starts");
        assert_eq!(runtime.session_id(), session_id);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && runtime.child_exit_code().is_none() {
            let _ = runtime.step();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(runtime.child_exit_code(), Some(exit_code));

        let contents = fs::read_to_string(&output_path).expect("child env output");
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], session_id);
        assert_eq!(
            lines[1],
            runtime.bus().paths().sessions_root().to_string_lossy()
        );

        if exit_code == 0 {
            assert_eq!(runtime.controller().state(), PetState::Idle);
        } else {
            assert_eq!(
                runtime.controller().state(),
                PetState::WaitingInput {
                    kind: AlertKind::Error
                }
            );
        }

        runtime.shutdown();
        assert!(!root.path().join(&session_id).exists());
        assert!(!root.path().join("latest.json").exists());
    }
}

#[test]
fn run_runtime_missing_executable_errors_without_leaving_session_files() {
    let root = TestRoot::new("run-missing");
    let session_id = "missing-run-session";
    let config = TuiSessionConfig {
        session_id: Some(session_id.to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let command = Command::new("termibble-definitely-missing-executable-xyz");
    let result =
        RunRuntime::start_with_command(config, None, command, TuiRuntimeOptions::default());
    assert!(result.is_err());
    assert!(!root.path().join(session_id).exists());
    assert!(!root.path().join("latest.json").exists());
}

#[test]
fn cli_watch_and_run_reject_non_tty_stdout_without_escape_output() {
    let root = TestRoot::new("cli-non-tty");
    for args in [vec!["watch"], vec!["run", "codex"]] {
        let output: Output = Command::new(env!("CARGO_BIN_EXE_termibble"))
            .args(&args)
            .env("TERMIBBLE_RUNTIME_DIR", root.path())
            .env_remove("TERMIBBLE_SESSION")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run termibble child");
        assert_eq!(output.status.code(), Some(1), "args {args:?}");
        assert!(output.stdout.is_empty(), "stdout must stay clean");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("terminal") || stderr.contains("TTY"));
        assert!(!stderr.contains('\u{1b}'));
    }
    assert_eq!(fs::read_dir(root.path()).expect("root dir").count(), 0);
}

#[test]
fn cli_emit_respects_termibble_session_environment_override() {
    let root = TestRoot::new("emit-session-env");
    let bus_a = IpcBus::start(
        IpcBusConfig::new()
            .with_sessions_root(root.path())
            .with_session_id("session-a")
            .with_transport(TransportMode::Both),
    )
    .expect("bus a");
    let bus_b = IpcBus::start(
        IpcBusConfig::new()
            .with_sessions_root(root.path())
            .with_session_id("session-b")
            .with_transport(TransportMode::Both),
    )
    .expect("bus b");

    let output = Command::new(env!("CARGO_BIN_EXE_termibble"))
        .args([
            "emit",
            "--agent",
            "codex",
            "--event",
            "task_started",
            "--agent-session",
            "env-target",
            "--seq",
            "1",
        ])
        .env("TERMIBBLE_RUNTIME_DIR", root.path())
        .env("TERMIBBLE_SESSION", "session-a")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run emit");
    assert!(output.status.success());
    assert!(output.stdout.is_empty());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut received = None;
    while Instant::now() < deadline && received.is_none() {
        received = bus_a.recv_timeout(Duration::from_millis(50)).ok();
    }
    assert!(received.is_some(), "session-a must receive event");
    assert!(bus_b.poll().is_none(), "latest session-b must be bypassed");

    let _ = bus_a; // dropped at end of test, cleaning session files
    let _ = bus_b;
}

#[test]
fn watch_runtime_counts_shutdown_without_stale_latest_pointer() {
    let root = TestRoot::new("watch-latest");
    let config = TuiSessionConfig {
        session_id: Some("watch-latest-session".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Jsonl,
        ..TuiSessionConfig::default()
    };
    let mut runtime =
        WatchRuntime::start(config, TuiRuntimeOptions::default()).expect("watch starts");
    assert!(runtime.bus().descriptor().tcp_addr.is_none());
    let _ = runtime.step_with_clock(&MockClock::new(1_000));
    runtime.shutdown();
    assert!(!root.path().join("watch-latest-session").exists());
    assert!(!root.path().join("latest.json").exists());
}
