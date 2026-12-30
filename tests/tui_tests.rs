use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use portable_pty::CommandBuilder;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier};

use termibble::cli::DockMode;
use termibble::core_state::{
    AgentSource, AlertKind, EventKind, MockClock, NormalizedEvent, PetState,
};
use termibble::ipc_bus::{IpcBus, IpcBusConfig, IpcClient, TransportMode};
use termibble::sprite_engine::{ColorTier, EmberSprite, SpriteTier, select_tier};
use termibble::tui_shell::{
    ControllerConfig, DISABLE_BRACKETED_PASTE, DISABLE_MOUSE_CAPTURE, DISABLE_SYNCHRONIZED_OUTPUT,
    LEAVE_ALTERNATE_SCREEN, RESET_SCROLL_MARGINS, RESET_SGR, ResizeDebouncer, RunRuntime,
    SHOW_CURSOR, SYNC_BEGIN, SYNC_END, TerminalMode, TuiController, TuiRuntimeOptions,
    TuiSessionConfig, WatchRuntime, command_builder_for_resolved, cursor_position_in,
    encode_key_event, encode_paste, is_detach_hotkey, render_vt_screen, resolve_executable_with,
    restore_sequence, solve_run, solve_watch,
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

fn test_controller(reduced_motion: bool) -> TuiController {
    TuiController::new(ControllerConfig {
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

fn render_watch(controller: &TuiController, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend terminal");
    terminal
        .draw(|frame| controller.render_watch(frame))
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

#[test]
fn dock_layout_is_disjoint_across_auto_right_bottom_top_and_all_sizes() {
    let sizes = [
        (0_u16, 0_u16),
        (1, 1),
        (10, 6),
        (24, 10),
        (25, 8),
        (30, 10),
        (39, 22),
        (40, 12),
        (40, 14),
        (50, 14),
        (59, 23),
        (60, 20),
        (60, 24),
        (79, 24),
        (80, 24),
        (99, 24),
        (100, 15),
        (100, 16),
        (100, 24),
        (120, 40),
        (140, 60),
        (180, 50),
    ];

    for (width, height) in sizes {
        let area = Rect::new(3, 2, width, height);
        for dock in [
            DockMode::Auto,
            DockMode::Right,
            DockMode::Bottom,
            DockMode::Top,
        ] {
            for force_compact in [false, true] {
                let layout = solve_run(area, dock, force_compact);
                assert!(
                    layout.is_disjoint(),
                    "overlap for {width}x{height} dock={dock:?} compact={force_compact}"
                );
                assert!(
                    layout.covers_area(),
                    "layout must cover area for {width}x{height} dock={dock:?}"
                );
                for rect in [layout.codex, layout.mascot] {
                    assert!(rect.x >= area.x);
                    assert!(rect.y >= area.y);
                    assert!(rect.right() <= area.right());
                    assert!(rect.bottom() <= area.bottom());
                }

                if layout.tier == SpriteTier::Hidden {
                    assert_eq!(layout.mascot.width, 0);
                    assert_eq!(layout.mascot.height, 0);
                    assert_eq!(layout.codex, area);
                    continue;
                }

                match dock {
                    DockMode::Right => {
                        assert_eq!(layout.mascot.right(), area.right());
                        assert_eq!(layout.mascot.bottom(), area.bottom());
                        assert_eq!(layout.mascot.height, layout.tier.cell_dimensions().1);
                        assert_eq!(layout.mascot.width, layout.tier.cell_dimensions().0 + 2);
                        assert_eq!(layout.codex.x, area.x);
                        assert_eq!(layout.codex.right(), layout.mascot.x);
                        assert!(layout.codex.width >= 24);
                    }
                    DockMode::Bottom => {
                        assert_eq!(layout.mascot.bottom(), area.bottom());
                        assert_eq!(layout.mascot.x, area.x);
                        assert_eq!(layout.mascot.width, area.width);
                        assert_eq!(layout.codex.bottom(), layout.mascot.y);
                    }
                    DockMode::Top => {
                        assert_eq!(layout.mascot.y, area.y);
                        assert_eq!(layout.mascot.x, area.x);
                        assert_eq!(layout.mascot.width, area.width);
                        assert_eq!(layout.codex.y, layout.mascot.bottom());
                    }
                    DockMode::Auto => {}
                }
            }
        }

        let watch = solve_watch(area, false);
        assert_eq!(watch.tier, select_tier(width, height, false));
        if watch.tier != SpriteTier::Hidden && width > 0 && height > 0 {
            assert_eq!(watch.mascot.bottom(), area.bottom());
            assert_eq!(watch.mascot.x, area.x);
            assert!(watch.mascot.right() <= area.right());
        }
    }
}

#[test]
fn auto_dock_prefers_right_standard_on_wide_terminals_and_compact_bottom_on_narrow() {
    let wide_area = Rect::new(0, 0, 100, 24);
    let wide = solve_run(wide_area, DockMode::Auto, false);
    assert_eq!(wide.tier, SpriteTier::Standard);
    assert_eq!(wide.mascot, Rect::new(58, 8, 42, 16));
    assert_eq!(wide.codex, Rect::new(0, 0, 58, 24));
    assert!(wide.is_disjoint());

    let narrow = solve_run(Rect::new(0, 0, 99, 24), DockMode::Auto, false);
    assert_eq!(narrow.tier, SpriteTier::Compact);
    assert_eq!(narrow.mascot.height, 11);
    assert_eq!(narrow.codex.height, 13);
    assert_eq!(narrow.mascot.bottom(), 24);
    assert!(narrow.is_disjoint());

    let compact_flag = solve_run(Rect::new(0, 0, 120, 40), DockMode::Auto, true);
    assert_eq!(compact_flag.tier, SpriteTier::Compact);
    assert_eq!(compact_flag.codex.height, 29);

    let tiny = solve_run(Rect::new(0, 0, 24, 10), DockMode::Auto, false);
    assert_eq!(tiny.tier, SpriteTier::Hidden);
    assert_eq!(tiny.codex, Rect::new(0, 0, 24, 10));
    assert_eq!(tiny.mascot, Rect::new(0, 0, 0, 0));

    let explicit_right_narrow = solve_run(Rect::new(0, 0, 60, 20), DockMode::Right, false);
    assert_eq!(explicit_right_narrow.tier, SpriteTier::Compact);
    assert_eq!(explicit_right_narrow.codex.width, 30);
    assert!(explicit_right_narrow.is_disjoint());

    let bottom = solve_run(Rect::new(0, 0, 80, 24), DockMode::Bottom, false);
    assert_eq!(bottom.tier, SpriteTier::Standard);
    assert_eq!(bottom.codex.height, 8);
    assert_eq!(bottom.mascot.height, 16);

    let top = solve_run(Rect::new(0, 0, 80, 24), DockMode::Top, false);
    assert_eq!(top.tier, SpriteTier::Standard);
    assert_eq!(top.mascot.y, 0);
    assert_eq!(top.codex.y, 16);
    assert_eq!(top.codex.height, 8);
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
fn watch_controller_renders_all_states_tiers_and_shared_waiting_frames() {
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
            let mut controller = test_controller(true);
            apply_state(&mut controller, state, &clock);
            let buffer = render_watch(&controller, width, height);
            let area = Rect::new(0, 0, width, height);
            let layout = controller.watch_layout(area);
            assert_eq!(layout.tier, expected_tier);
            if expected_tier == SpriteTier::Hidden {
                assert!(buffer.content().iter().all(is_default_cell));
            } else {
                let reference =
                    render_reference_sprite(state, 0, expected_tier, layout.mascot, width, height);
                assert!(
                    buffers_equal(&buffer, &reference),
                    "watch render mismatch for {state:?} at {width}x{height}"
                );
            }
        }
    }

    let mut input_controller = test_controller(true);
    apply_state(
        &mut input_controller,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        &clock,
    );
    let mut error_controller = test_controller(true);
    apply_state(
        &mut error_controller,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        &clock,
    );
    assert!(buffers_equal(
        &render_watch(&input_controller, 80, 24),
        &render_watch(&error_controller, 80, 24)
    ));
}

#[test]
fn watch_keys_quit_on_q_esc_and_ctrl_c_and_ignore_release() {
    let mut controller = test_controller(false);
    assert!(controller.handle_watch_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
    assert!(controller.handle_watch_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(controller.handle_watch_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    assert!(!controller.handle_watch_key(KeyEvent::new_with_kind(
        KeyCode::Char('q'),
        KeyModifiers::NONE,
        KeyEventKind::Release
    )));
    assert!(!controller.handle_watch_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)));
}

#[test]
fn working_animation_redraws_only_mascot_cells_on_schedule() {
    let clock = MockClock::new(1_000);
    let mut controller = test_controller(false);
    apply_state(&mut controller, PetState::Working, &clock);
    controller.clear_dirty();

    let area = Rect::new(0, 0, 80, 24);
    let layout = controller.watch_layout(area);
    let first = render_watch(&controller, 80, 24);
    assert_eq!(controller.frame_index(), 0);

    let timer = MockClock::new(1_000);
    timer.advance(124);
    assert!(!controller.advance(&timer));
    assert_eq!(controller.frame_index(), 0);
    timer.advance(1);
    assert!(controller.advance(&timer));
    assert_eq!(controller.frame_index(), 1);
    assert!(controller.is_dirty());
    controller.clear_dirty();

    let second = render_watch(&controller, 80, 24);
    assert!(!buffers_equal(&first, &second));
    for y in 0..24_u16 {
        for x in 0..80_u16 {
            let position = Position::new(x, y);
            if !layout.mascot.contains(position) {
                assert!(is_default_cell(&second[position]));
            }
        }
    }
}

#[test]
fn completed_auto_expiry_and_resize_debounce_update_controller_state() {
    let mut controller = test_controller(false);
    let clock = MockClock::new(1_000);
    apply_state(&mut controller, PetState::Completed, &clock);
    controller.clear_dirty();

    clock.advance(149_999);
    let _ = controller.advance(&clock);
    assert_eq!(controller.state(), PetState::Completed);
    clock.advance(1);
    assert!(controller.advance(&clock));
    assert_eq!(controller.state(), PetState::Idle);

    controller.on_resize(60, 20, 10_000);
    assert_eq!(controller.viewport(), None);
    let _ = controller.advance(&MockClock::new(10_029));
    assert_eq!(controller.viewport(), None);
    let _ = controller.advance(&MockClock::new(10_030));
    assert_eq!(controller.viewport(), Some((60, 20)));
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
    let mut controller = test_controller(false);

    let assert_buffer = |controller: &TuiController, state: PetState| {
        let buffer = render_watch(controller, 80, 24);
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
    let mut controller = test_controller(false);
    apply_state(&mut controller, PetState::Working, &clock);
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
        let layout = controller.watch_layout(area);
        assert_eq!(layout.tier, select_tier(*width, *height, false));
        let buffer = render_watch(&controller, *width, *height);
        if layout.tier != SpriteTier::Hidden {
            let reference = render_reference_sprite(
                PetState::Working,
                controller.frame_index(),
                layout.tier,
                layout.mascot,
                *width,
                *height,
            );
            assert!(rects_equal_cells(&buffer, &reference, layout.mascot));
        }
    }

    let final_deadline = 1_125 + (sizes.len() as u64 - 1) + 30;
    let clock = MockClock::new(final_deadline);
    assert!(controller.advance(&clock));
    assert_eq!(controller.viewport(), Some((80, 24)));
    assert_eq!(controller.state(), PetState::Working);
    clock.advance(1);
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

#[test]
fn encode_key_event_forwards_all_required_keys_and_ignores_release() {
    let key = |code: KeyCode, modifiers: KeyModifiers| KeyEvent::new(code, modifiers);
    let press = |code: KeyCode, modifiers: KeyModifiers| {
        KeyEvent::new_with_kind(code, modifiers, KeyEventKind::Press)
    };
    let repeat = |code: KeyCode, modifiers: KeyModifiers| {
        KeyEvent::new_with_kind(code, modifiers, KeyEventKind::Repeat)
    };
    let release = |code: KeyCode, modifiers: KeyModifiers| {
        KeyEvent::new_with_kind(code, modifiers, KeyEventKind::Release)
    };

    // Windows press/repeat/release streams must never double-type.
    for code in [KeyCode::Char('a'), KeyCode::Enter, KeyCode::Char('c')] {
        assert_eq!(encode_key_event(&release(code, KeyModifiers::NONE)), None);
    }
    assert_eq!(
        encode_key_event(&repeat(KeyCode::Char('a'), KeyModifiers::NONE)),
        Some(b"a".to_vec())
    );

    for (character, expected) in ('a'..='z')
        .map(|c| (c, (c as u8) - b'a' + 1))
        .collect::<Vec<_>>()
    {
        assert_eq!(
            encode_key_event(&press(KeyCode::Char(character), KeyModifiers::CONTROL)),
            Some(vec![expected])
        );
    }
    assert_eq!(
        encode_key_event(&press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(vec![0x03])
    );
    assert_eq!(
        encode_key_event(&press(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Some(vec![0x04])
    );
    assert_eq!(
        encode_key_event(&press(KeyCode::Char('C'), KeyModifiers::CONTROL)),
        Some(vec![0x03])
    );

    // Ctrl+C and q stay with Codex; only Ctrl+Shift+Q detaches.
    assert!(!is_detach_hotkey(&press(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL
    )));
    assert!(!is_detach_hotkey(&press(
        KeyCode::Char('q'),
        KeyModifiers::NONE
    )));
    assert!(is_detach_hotkey(&press(
        KeyCode::Char('q'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));
    assert!(!is_detach_hotkey(&release(
        KeyCode::Char('Q'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));

    let cases: Vec<(KeyEvent, Vec<u8>)> = vec![
        (key(KeyCode::Char('x'), KeyModifiers::NONE), b"x".to_vec()),
        (
            key(KeyCode::Char('x'), KeyModifiers::ALT),
            b"\x1bx".to_vec(),
        ),
        (key(KeyCode::Enter, KeyModifiers::NONE), b"\r".to_vec()),
        (key(KeyCode::Enter, KeyModifiers::SHIFT), b"\n".to_vec()),
        (key(KeyCode::Enter, KeyModifiers::ALT), b"\x1b\r".to_vec()),
        (key(KeyCode::Tab, KeyModifiers::NONE), b"\t".to_vec()),
        (
            key(KeyCode::BackTab, KeyModifiers::SHIFT),
            b"\x1b[Z".to_vec(),
        ),
        (key(KeyCode::Backspace, KeyModifiers::NONE), vec![0x7f]),
        (
            key(KeyCode::Delete, KeyModifiers::NONE),
            b"\x1b[3~".to_vec(),
        ),
        (key(KeyCode::Esc, KeyModifiers::NONE), b"\x1b".to_vec()),
        (key(KeyCode::Up, KeyModifiers::NONE), b"\x1b[A".to_vec()),
        (key(KeyCode::Down, KeyModifiers::NONE), b"\x1b[B".to_vec()),
        (key(KeyCode::Right, KeyModifiers::NONE), b"\x1b[C".to_vec()),
        (key(KeyCode::Left, KeyModifiers::NONE), b"\x1b[D".to_vec()),
        (key(KeyCode::Home, KeyModifiers::NONE), b"\x1b[H".to_vec()),
        (key(KeyCode::End, KeyModifiers::NONE), b"\x1b[F".to_vec()),
        (
            key(KeyCode::PageUp, KeyModifiers::NONE),
            b"\x1b[5~".to_vec(),
        ),
        (
            key(KeyCode::PageDown, KeyModifiers::NONE),
            b"\x1b[6~".to_vec(),
        ),
        (
            key(KeyCode::Left, KeyModifiers::CONTROL),
            b"\x1b[1;5D".to_vec(),
        ),
        (
            key(KeyCode::Right, KeyModifiers::ALT),
            b"\x1b[1;3C".to_vec(),
        ),
        (key(KeyCode::Up, KeyModifiers::SHIFT), b"\x1b[1;2A".to_vec()),
        (key(KeyCode::F(1), KeyModifiers::NONE), b"\x1bOP".to_vec()),
        (
            key(KeyCode::F(12), KeyModifiers::NONE),
            b"\x1b[24~".to_vec(),
        ),
    ];
    for (event, expected) in cases {
        assert_eq!(
            encode_key_event(&event),
            Some(expected),
            "unexpected encoding for {event:?}"
        );
    }

    let pasted = encode_paste("hello\nworld");
    assert_eq!(pasted, b"\x1b[200~hello\nworld\x1b[201~".to_vec());
}

#[test]
fn vt_renderer_preserves_colors_modifiers_wide_unicode_and_cursor() {
    let mut parser = vt100::Parser::new(
        std::num::NonZeroU16::new(4).unwrap(),
        std::num::NonZeroU16::new(20).unwrap(),
        0,
    );
    parser.process(
        b"\x1b[2J\x1b[H\x1b[1;38;2;248;73;15mR\x1b[0m\x1b[38;5;202m2\x1b[0m\x1b[31m1\x1b[0m\
          \x1b[2;1H\x1b[1;3;4;7mA\x1b[0m\x1b[2m\x1b[2;2HD\x1b[0m\
          \x1b[3;1H\xe7\x8b\x90\xe7\x8b\x90box\xe2\x94\x80\
          \x1b[?25h\x1b[2;5H",
    );
    assert!(!parser.screen().alternate_screen());
    let area = Rect::new(3, 1, 20, 4);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 24, 6));
    render_vt_screen(parser.screen(), area, &mut buffer);

    let cell0 = &buffer[Position::new(3, 1)];
    assert_eq!(cell0.symbol(), "R");
    assert_eq!(cell0.fg, Color::Rgb(0xF8, 0x49, 0x0F));
    assert_eq!(cell0.modifier, Modifier::BOLD);
    let cell1 = &buffer[Position::new(4, 1)];
    assert_eq!(cell1.symbol(), "2");
    assert_eq!(cell1.fg, Color::Indexed(202));
    let cell2 = &buffer[Position::new(5, 1)];
    assert_eq!(cell2.symbol(), "1");
    assert_eq!(cell2.fg, Color::Indexed(1));

    let styled = &buffer[Position::new(3, 2)];
    assert_eq!(styled.symbol(), "A");
    assert!(styled.modifier.contains(Modifier::BOLD));
    assert!(styled.modifier.contains(Modifier::ITALIC));
    assert!(styled.modifier.contains(Modifier::UNDERLINED));
    assert!(styled.modifier.contains(Modifier::REVERSED));
    let dimmed = &buffer[Position::new(4, 2)];
    assert_eq!(dimmed.symbol(), "D");
    assert!(dimmed.modifier.contains(Modifier::DIM));

    let wide = &buffer[Position::new(3, 3)];
    assert_eq!(wide.symbol(), "\u{72d0}");
    assert_eq!(buffer[Position::new(4, 3)].symbol(), " ");
    assert_eq!(buffer[Position::new(5, 3)].symbol(), "\u{72d0}");
    assert_eq!(buffer[Position::new(7, 3)].symbol(), "b");
    assert_eq!(buffer[Position::new(10, 3)].symbol(), "\u{2500}");

    assert_eq!(
        cursor_position_in(parser.screen(), area),
        Some((3 + 4, 1 + 1))
    );
    parser.process(b"\x1b[?25l");
    assert_eq!(cursor_position_in(parser.screen(), area), None);

    parser.process(b"\x1b[?1049hALT\x1b[?1049l");
    assert!(!parser.screen().alternate_screen());
}

fn shell_command(script: &str) -> CommandBuilder {
    #[cfg(windows)]
    {
        let mut command = CommandBuilder::new("cmd.exe");
        command.arg("/V:ON");
        command.arg("/D");
        command.arg("/C");
        command.arg(script);
        command
    }
    #[cfg(unix)]
    {
        let mut command = CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg(script);
        command
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = script;
        CommandBuilder::new("exit-helper")
    }
}

fn read_line_command() -> CommandBuilder {
    #[cfg(windows)]
    {
        shell_command("set /p LINE= & echo GOT:!LINE!")
    }
    #[cfg(unix)]
    {
        shell_command("IFS= read -r line; printf 'GOT:%s\\n' \"$line\"")
    }
    #[cfg(not(any(windows, unix)))]
    {
        CommandBuilder::new("read-helper")
    }
}

#[test]
fn pty_runtime_forwards_key_input_to_child_and_renders_output() {
    let started = Instant::now();
    let root = TestRoot::new("pty-input");
    let config = TuiSessionConfig {
        session_id: Some("pty-input-session".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(
        config,
        None,
        read_line_command(),
        TuiRuntimeOptions::default(),
    )
    .expect("PTY runtime starts");
    runtime.reset_viewport(100, 24).expect("viewport resize");

    for character in "hello".chars() {
        let detach = runtime
            .handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
            .expect("forward character");
        assert!(!detach);
    }
    let detach = runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .expect("forward enter");
    assert!(!detach);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_output = false;
    while Instant::now() < deadline {
        let _ = runtime.step();
        if runtime.screen_contents().contains("GOT:hello") {
            saw_output = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_output,
        "child did not echo forwarded input; screen: {:?}",
        runtime.screen_contents()
    );
    assert!(runtime.handle_paste("pasted").is_ok());

    runtime.shutdown();
    assert!(!root.path().join("pty-input-session").exists());
    assert!(!root.path().join("latest.json").exists());
    assert!(started.elapsed() < Duration::from_secs(10));
}

fn script_command(root: &Path, exit_code: i32, output_path: &Path) -> CommandBuilder {
    #[cfg(windows)]
    let mut command = {
        let script = root.join("fake_codex.cmd");
        let contents = format!(
            "@echo off\r\n> \"%TERMIBBLE_TEST_OUT%\" echo %TERMIBBLE_SESSION%\r\n>> \"%TERMIBBLE_TEST_OUT%\" echo %TERMIBBLE_RUNTIME_DIR%\r\nexit /b {exit_code}\r\n"
        );
        fs::write(&script, contents).expect("write fake codex batch script");
        let mut command = CommandBuilder::new("cmd.exe");
        command.arg("/D");
        command.arg("/C");
        command.arg(script.as_os_str());
        command
    };
    #[cfg(unix)]
    let mut command = {
        let script = root.join("fake_codex.sh");
        let contents = format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$TERMIBBLE_SESSION\" \"$TERMIBBLE_RUNTIME_DIR\" > \"$TERMIBBLE_TEST_OUT\"\nexit {exit_code}\n"
        );
        fs::write(&script, contents).expect("write fake codex shell script");
        let mut command = CommandBuilder::new("sh");
        command.arg(script.as_os_str());
        command
    };
    #[cfg(not(any(windows, unix)))]
    let mut command = CommandBuilder::new("exit-helper");
    command.env("TERMIBBLE_TEST_OUT", output_path.as_os_str());
    command
}

#[test]
fn run_runtime_injects_session_env_and_propagates_child_exit_codes() {
    let started = Instant::now();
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
        let mut runtime = RunRuntime::start_with_command_builder(
            config,
            None,
            command,
            TuiRuntimeOptions::default(),
        )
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
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn run_runtime_debounced_resize_updates_pty_and_parser_dimensions() {
    let started = Instant::now();
    let root = TestRoot::new("pty-resize");
    let config = TuiSessionConfig {
        session_id: Some("pty-resize-session".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    #[cfg(windows)]
    let command = shell_command("set /p LINE=");
    #[cfg(unix)]
    let command = shell_command("IFS= read -r line");
    #[cfg(not(any(windows, unix)))]
    let command = CommandBuilder::new("sleep-helper");
    let options = TuiRuntimeOptions {
        dock: DockMode::Auto,
        ..TuiRuntimeOptions::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(config, None, command, options)
        .expect("runtime starts");

    runtime.reset_viewport(120, 40).expect("wide reset");
    assert_eq!(runtime.pty_size(), (78, 40));
    runtime.reset_viewport(80, 24).expect("narrow reset");
    assert_eq!(runtime.pty_size(), (80, 13));
    runtime.reset_viewport(24, 10).expect("hidden reset");
    assert_eq!(runtime.pty_size(), (24, 10));
    runtime.reset_viewport(100, 24).expect("auto right reset");
    assert_eq!(runtime.pty_size(), (58, 24));

    runtime.controller_mut().on_resize(80, 24, 1_000);
    let _ = runtime.step_with_clock(&MockClock::new(1_015));
    assert_eq!(runtime.controller().viewport(), Some((100, 24)));
    assert_eq!(runtime.pty_size(), (58, 24));
    let _ = runtime.step_with_clock(&MockClock::new(1_030));
    assert_eq!(runtime.controller().viewport(), Some((80, 24)));
    assert_eq!(runtime.pty_size(), (80, 13));

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn run_runtime_missing_executable_errors_without_leaving_session_files() {
    let started = Instant::now();
    let root = TestRoot::new("run-missing");
    let session_id = "missing-run-session";
    let config = TuiSessionConfig {
        session_id: Some(session_id.to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let command = CommandBuilder::new("termibble-definitely-missing-executable-xyz");
    let result =
        RunRuntime::start_with_command_builder(config, None, command, TuiRuntimeOptions::default());
    assert!(result.is_err());
    assert!(!root.path().join(session_id).exists());
    assert!(!root.path().join("latest.json").exists());
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn resolve_executable_honors_windows_pathext_and_cmd_wrapping() {
    let root = TestRoot::new("resolve-exe");
    fs::write(root.path().join("codex.cmd"), b"@echo off\r\n").expect("write cmd shim");
    fs::write(root.path().join("codex.exe"), b"MZ").expect("write exe");
    let path = OsString::from(root.path().as_os_str());
    let resolved =
        resolve_executable_with("codex", Some(path.as_os_str()), Some(".EXE;.CMD"), true)
            .expect("resolves codex");
    assert!(resolved.is_file());
    assert!(
        resolved
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("codex.exe"))
            || resolved
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("codex.cmd"))
    );
    assert!(
        resolve_executable_with(
            "codex",
            Some(OsString::from("Z:\\definitely-missing").as_os_str()),
            Some(".EXE;.CMD"),
            true
        )
        .is_none()
    );

    #[cfg(windows)]
    {
        let cmd_path = root.path().join("codex.cmd");
        let builder =
            command_builder_for_resolved(&cmd_path, &["--model".to_owned(), "x".to_owned()]);
        let argv = builder.get_argv();
        let program = argv[0].to_string_lossy().to_ascii_lowercase();
        assert!(program.ends_with("cmd.exe"), "program was {program}");
        assert!(argv.iter().any(|arg| arg == "/C"));
        assert!(argv.iter().any(|arg| Path::new(arg).ends_with("codex.cmd")));
        assert!(argv.iter().any(|arg| arg == "--model"));
    }
}

fn run_cli_with_stdin(args: &[&str], root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_termibble"))
        .args(args)
        .env("TERMIBBLE_RUNTIME_DIR", root)
        .env_remove("TERMIBBLE_SESSION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run termibble child")
}

#[test]
fn cli_watch_and_run_reject_non_tty_stdout_without_escape_output() {
    let root = TestRoot::new("cli-non-tty");
    for args in [vec!["watch"], vec!["run", "codex"]] {
        let output = run_cli_with_stdin(&args, root.path());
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

    let _ = bus_a;
    let _ = bus_b;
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
