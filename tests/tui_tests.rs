use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier};
use serde_json::json;

use termibble::cli::{DockMode, RendererMode};
use termibble::core_state::{
    AgentSource, AlertKind, EventKind, MockClock, NormalizedEvent, PetState,
};
use termibble::ipc_bus::{IpcBus, IpcBusConfig, IpcClient, TransportMode};
use termibble::sprite_engine::capability::GraphicsProtocol;
use termibble::sprite_engine::graphics::clear_rect_sequence;
use termibble::sprite_engine::{ColorTier, EmberSprite, SpriteTier, select_tier};
use termibble::tui_shell::{
    CodexRolloutWatcher, ControllerConfig, DEFAULT_VT_SCROLLBACK_LINES, DISABLE_BRACKETED_PASTE,
    DISABLE_MOUSE_CAPTURE, DISABLE_SYNCHRONIZED_OUTPUT, LEAVE_ALTERNATE_SCREEN,
    MOUSE_WHEEL_SCROLL_LINES, RESET_SCROLL_MARGINS, RESET_SGR, ResizeDebouncer, RunRuntime,
    SHOW_CURSOR, SYNC_BEGIN, SYNC_END, TerminalMode, TuiController, TuiRuntimeOptions,
    TuiSessionConfig, WatchRuntime, command_builder_for_resolved, cursor_position_in,
    encode_key_event, encode_paste, encode_paste_for, is_detach_hotkey, render_vt_screen,
    resolve_executable_with, restore_sequence, solve_run, solve_run_for, solve_watch,
    solve_watch_for, watch_terminal_options,
};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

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
        graphics_protocol: GraphicsProtocol::HalfBlock,
        force_compact: false,
        reduced_motion,
        debounce_ms: 30,
        max_poll_ms: 25,
    })
}

fn graphics_controller(protocol: GraphicsProtocol) -> TuiController {
    TuiController::new(ControllerConfig {
        completion_duration_ms: 150_000,
        color_tier: ColorTier::TrueColor,
        graphics_protocol: protocol,
        force_compact: false,
        reduced_motion: false,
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

fn row_text(buffer: &Buffer, rect: Rect, row: u16) -> String {
    let mut text = String::new();
    for x in rect.x..rect.right() {
        text.push_str(buffer[Position::new(x, rect.y + row)].symbol());
    }
    text.trim_end().to_owned()
}

fn rect_has_non_default_cell(buffer: &Buffer, rect: Rect) -> bool {
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            if !is_default_cell(&buffer[Position::new(x, y)]) {
                return true;
            }
        }
    }
    false
}

fn line_number(line: &str) -> u32 {
    line.trim()
        .strip_prefix("LINE-")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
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

    // Even when a mode flag was not recorded as active, teardown always
    // disarms mouse capture and bracketed paste on the host terminal.
    let mut plain = TerminalMode {
        alternate_screen: true,
        raw_mode: true,
        cursor_hidden: true,
        ..TerminalMode::default()
    };
    let plain_text =
        String::from_utf8(restore_sequence(&mut plain)).expect("restore bytes are valid UTF-8");
    assert!(plain_text.contains(DISABLE_MOUSE_CAPTURE));
    assert!(plain_text.contains(DISABLE_BRACKETED_PASTE));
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
    assert!(!is_detach_hotkey(&press(
        KeyCode::F(12),
        KeyModifiers::NONE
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
        (key(KeyCode::Tab, KeyModifiers::SHIFT), b"\x1b[Z".to_vec()),
        (
            key(KeyCode::BackTab, KeyModifiers::SHIFT),
            b"\x1b[Z".to_vec(),
        ),
        (key(KeyCode::Backspace, KeyModifiers::NONE), vec![0x7f]),
        (key(KeyCode::Backspace, KeyModifiers::CONTROL), vec![0x08]),
        (key(KeyCode::Char(' '), KeyModifiers::CONTROL), vec![0x00]),
        (key(KeyCode::Char('['), KeyModifiers::CONTROL), vec![0x1b]),
        (key(KeyCode::Char(']'), KeyModifiers::CONTROL), vec![0x1d]),
        (key(KeyCode::Char('\\'), KeyModifiers::CONTROL), vec![0x1c]),
        (key(KeyCode::Char('_'), KeyModifiers::CONTROL), vec![0x1f]),
        (
            key(KeyCode::Delete, KeyModifiers::NONE),
            b"\x1b[3~".to_vec(),
        ),
        (
            key(KeyCode::Insert, KeyModifiers::NONE),
            b"\x1b[2~".to_vec(),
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
            key(KeyCode::Right, KeyModifiers::CONTROL),
            b"\x1b[1;5C".to_vec(),
        ),
        (
            key(KeyCode::Right, KeyModifiers::ALT),
            b"\x1b[1;3C".to_vec(),
        ),
        (key(KeyCode::Up, KeyModifiers::SHIFT), b"\x1b[1;2A".to_vec()),
        (key(KeyCode::F(1), KeyModifiers::NONE), b"\x1bOP".to_vec()),
        (
            key(KeyCode::F(11), KeyModifiers::NONE),
            b"\x1b[23~".to_vec(),
        ),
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

fn output_and_wait_command(root: &Path, output: &[u8]) -> CommandBuilder {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    #[cfg(windows)]
    {
        let script = root.join(format!("emit-wait-{counter}.bat"));
        let mut contents = b"@echo off\r\n<nul set /p =".to_vec();
        contents.extend_from_slice(output);
        contents.extend_from_slice(b"\r\nset /p LINE=\r\n");
        fs::write(&script, contents).expect("write emit/wait batch script");
        let mut command = CommandBuilder::new("cmd.exe");
        command.arg("/D");
        command.arg("/C");
        command.arg(script.as_os_str());
        command
    }
    #[cfg(unix)]
    {
        let script = root.join(format!("emit-wait-{counter}.sh"));
        let mut contents = b"printf '".to_vec();
        contents.extend_from_slice(output);
        contents.extend_from_slice(b"'; IFS= read -r line\n");
        fs::write(&script, contents).expect("write emit/wait shell script");
        let mut command = CommandBuilder::new("sh");
        command.arg(script.as_os_str());
        command
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (root, output, counter);
        CommandBuilder::new("emit-wait-helper")
    }
}

fn numbered_lines_and_wait_command(root: &Path, count: usize) -> CommandBuilder {
    let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    #[cfg(windows)]
    {
        let script = root.join(format!("numbered-wait-{counter}.bat"));
        let contents = format!(
            "@echo off\r\nfor /L %%i in (1,1,{count}) do @echo LINE-%%i\r\nset /p LINE=\r\n"
        );
        fs::write(&script, contents).expect("write numbered batch script");
        let mut command = CommandBuilder::new("cmd.exe");
        command.arg("/D");
        command.arg("/C");
        command.arg(script.as_os_str());
        command
    }
    #[cfg(unix)]
    {
        let script = root.join(format!("numbered-wait-{counter}.sh"));
        let contents = format!(
            "i=1\nwhile [ \"$i\" -le {count} ]; do echo \"LINE-$i\"; i=$((i+1)); done\nIFS= read -r line\n"
        );
        fs::write(&script, contents).expect("write numbered shell script");
        let mut command = CommandBuilder::new("sh");
        command.arg(script.as_os_str());
        command
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (root, count, counter);
        CommandBuilder::new("numbered-wait-helper")
    }
}

fn sgr_mouse_wait_command(root: &Path) -> CommandBuilder {
    #[cfg(windows)]
    {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let script = root.join(format!("sgr-wait-{counter}.ps1"));
        let contents = r#"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class TermibbleConsoleMode {
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr GetStdHandle(int nStdHandle);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetConsoleMode(IntPtr hConsoleHandle, out uint lpMode);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetConsoleMode(IntPtr hConsoleHandle, uint dwMode);
}
"@
$handle = [TermibbleConsoleMode]::GetStdHandle(-10)
[uint32]$mode = 0
[void][TermibbleConsoleMode]::GetConsoleMode($handle, [ref]$mode)
[void][TermibbleConsoleMode]::SetConsoleMode($handle, $mode -bor 0x0200)
$bytes = [Text.Encoding]::ASCII.GetBytes(([char]27) + '[?1000h' + ([char]27) + '[?1006h')
$out = [Console]::OpenStandardOutput()
$out.Write($bytes, 0, $bytes.Length)
$out.Flush()
[Console]::In.ReadLine() | Out-Null
"#;
        fs::write(&script, contents).expect("write SGR wait PowerShell script");
        let mut command = CommandBuilder::new("powershell.exe");
        command.arg("-NoProfile");
        command.arg("-NonInteractive");
        command.arg("-ExecutionPolicy");
        command.arg("Bypass");
        command.arg("-File");
        command.arg(script.as_os_str());
        command
    }
    #[cfg(unix)]
    {
        let script = root.join("sgr-wait.sh");
        fs::write(
            &script,
            "printf '\\033[?1000h\\033[?1006h'; IFS= read -r line\n",
        )
        .expect("write SGR wait shell script");
        let mut command = CommandBuilder::new("sh");
        command.arg(script.as_os_str());
        command
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = root;
        CommandBuilder::new("sgr-helper")
    }
}

fn mouse_event(kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers,
    }
}

fn render_run(runtime: &RunRuntime, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend terminal");
    terminal
        .draw(|frame| runtime.render(frame))
        .expect("run render must succeed");
    terminal.backend().buffer().clone()
}

fn wait_for_screen(
    runtime: &mut RunRuntime,
    deadline: Duration,
    predicate: impl Fn(&RunRuntime) -> bool,
) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        let _ = runtime.step();
        if predicate(runtime) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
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

#[test]
fn mouse_wheel_never_emits_up_down_arrows_in_normal_or_alternate_screen() {
    let started = Instant::now();

    // Normal screen, child has not requested mouse reporting.
    let normal_root = TestRoot::new("wheel-normal");
    let normal_config = TuiSessionConfig {
        session_id: Some("wheel-normal".to_owned()),
        runtime_dir: Some(normal_root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut normal = RunRuntime::start_with_command_builder(
        normal_config,
        None,
        read_line_command(),
        TuiRuntimeOptions {
            dock: DockMode::Auto,
            ..TuiRuntimeOptions::default()
        },
    )
    .expect("normal runtime starts");
    normal.reset_viewport(100, 24).expect("normal viewport");
    assert_eq!(
        normal.screen().mouse_protocol_mode(),
        MouseProtocolMode::None
    );
    let normal_area = Rect::new(0, 0, 100, 24);
    let normal_layout = normal.controller().run_layout(normal_area, DockMode::Auto);
    let (normal_col, normal_row) = (normal_layout.codex.x + 2, normal_layout.codex.y + 2);
    normal
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollUp,
                normal_col,
                normal_row,
                KeyModifiers::NONE,
            ),
            normal_area,
        )
        .expect("scroll up");
    normal
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollDown,
                normal_col,
                normal_row,
                KeyModifiers::NONE,
            ),
            normal_area,
        )
        .expect("scroll down");
    let normal_trace = normal.take_pty_input_trace();
    assert!(
        normal_trace.is_empty(),
        "local wheel scrolling must not write to PTY: {normal_trace:?}"
    );
    assert!(
        !normal_trace
            .windows(3)
            .any(|window| window == b"\x1b[A" || window == b"\x1b[B")
    );
    normal.shutdown();

    // Alternate screen, child has not requested mouse reporting.
    let alt_root = TestRoot::new("wheel-alt");
    let alt_config = TuiSessionConfig {
        session_id: Some("wheel-alt".to_owned()),
        runtime_dir: Some(alt_root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut alternate = RunRuntime::start_with_command_builder(
        alt_config,
        None,
        output_and_wait_command(alt_root.path(), b"\x1b[?1049h"),
        TuiRuntimeOptions {
            dock: DockMode::Auto,
            ..TuiRuntimeOptions::default()
        },
    )
    .expect("alternate runtime starts");
    alternate
        .reset_viewport(80, 24)
        .expect("alternate viewport");
    assert!(
        wait_for_screen(&mut alternate, Duration::from_secs(5), |runtime| {
            runtime.screen().alternate_screen()
        }),
        "child did not enter alternate screen"
    );
    assert_eq!(
        alternate.screen().mouse_protocol_mode(),
        MouseProtocolMode::None
    );
    let alt_area = Rect::new(0, 0, 80, 24);
    let alt_layout = alternate.controller().run_layout(alt_area, DockMode::Auto);
    let (alt_col, alt_row) = (alt_layout.codex.x + 2, alt_layout.codex.y + 2);
    for kind in [
        MouseEventKind::ScrollUp,
        MouseEventKind::ScrollUp,
        MouseEventKind::ScrollDown,
    ] {
        alternate
            .handle_mouse_event(
                mouse_event(kind, alt_col, alt_row, KeyModifiers::NONE),
                alt_area,
            )
            .expect("alternate wheel");
    }
    assert!(
        alternate.take_pty_input_trace().is_empty(),
        "alternate-screen wheel must not emit Up/Down arrow keys"
    );

    // Explicit Shift+PgUp/PgDn in the alternate screen is the only page-key
    // route, and it forwards plain PageUp/PageDown rather than Up/Down.
    alternate
        .handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT))
        .expect("shift page up");
    assert_eq!(
        alternate.take_pty_input_trace(),
        b"\x1b[5~".to_vec(),
        "Shift+PgUp should forward PageUp in the alternate screen"
    );

    alternate.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn sgr_mouse_forwarding_uses_pty_relative_coordinates_and_ignores_mascot_rect() {
    let started = Instant::now();
    let root = TestRoot::new("sgr-mouse");
    let config = TuiSessionConfig {
        session_id: Some("sgr-mouse".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let options = TuiRuntimeOptions {
        dock: DockMode::Top,
        ..TuiRuntimeOptions::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(
        config,
        None,
        sgr_mouse_wait_command(root.path()),
        options,
    )
    .expect("SGR runtime starts");
    runtime.reset_viewport(80, 24).expect("SGR viewport");
    assert!(
        wait_for_screen(&mut runtime, Duration::from_secs(5), |runtime| {
            runtime.screen().mouse_protocol_mode() == MouseProtocolMode::PressRelease
                && runtime.screen().mouse_protocol_encoding() == MouseProtocolEncoding::Sgr
        }),
        "child did not enable SGR mouse reporting; mode={:?} encoding={:?}",
        runtime.screen().mouse_protocol_mode(),
        runtime.screen().mouse_protocol_encoding()
    );

    let area = Rect::new(0, 0, 80, 24);
    let layout = runtime.controller().run_layout(area, DockMode::Top);
    assert_eq!(layout.codex.y, 16, "top dock must offset pty_rect.y");
    let pty = layout.codex;
    assert!(pty.y > 0 && layout.is_disjoint());
    let col = pty.x + 4;
    let row = pty.y + 2;
    assert!(pty.x <= col && col < pty.right());
    assert!(pty.y <= row && row < pty.bottom());

    let cases = [
        (
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                col,
                row,
                KeyModifiers::NONE,
            ),
            "\x1b[<0;5;3M",
        ),
        (
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                col + 3,
                row + 2,
                KeyModifiers::NONE,
            ),
            "\x1b[<32;8;5M",
        ),
        (
            mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                col + 3,
                row + 2,
                KeyModifiers::NONE,
            ),
            "\x1b[<0;8;5m",
        ),
        (
            mouse_event(MouseEventKind::ScrollUp, col, row, KeyModifiers::NONE),
            "\x1b[<64;5;3M",
        ),
        (
            mouse_event(MouseEventKind::ScrollDown, col, row, KeyModifiers::NONE),
            "\x1b[<65;5;3M",
        ),
        (
            mouse_event(
                MouseEventKind::Down(MouseButton::Right),
                col,
                row,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            "\x1b[<22;5;3M",
        ),
        (
            mouse_event(
                MouseEventKind::Up(MouseButton::Right),
                col,
                row,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            "\x1b[<22;5;3m",
        ),
        (
            mouse_event(
                MouseEventKind::Down(MouseButton::Middle),
                col,
                row,
                KeyModifiers::ALT,
            ),
            "\x1b[<9;5;3M",
        ),
    ];
    for (event, expected) in cases {
        runtime
            .handle_mouse_event(event, area)
            .expect("forward mouse event");
        assert_eq!(
            runtime.take_pty_input_trace(),
            expected.as_bytes(),
            "unexpected encoding for {event:?}"
        );
    }

    // Moved is only forwarded for AnyMotion.
    runtime
        .handle_mouse_event(
            mouse_event(MouseEventKind::Moved, col, row, KeyModifiers::NONE),
            area,
        )
        .expect("moved in PressRelease");
    assert!(runtime.take_pty_input_trace().is_empty());

    // Clicks, drags, releases, and wheel inside mascot_rect never reach the PTY.
    let mascot_col = layout.mascot.x + 2;
    let mascot_row = layout.mascot.y + 2;
    assert!(
        mascot_col >= layout.mascot.x
            && mascot_col < layout.mascot.right()
            && mascot_row >= layout.mascot.y
            && mascot_row < layout.mascot.bottom()
    );
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
        MouseEventKind::Down(MouseButton::Right),
        MouseEventKind::ScrollUp,
        MouseEventKind::ScrollDown,
    ] {
        runtime
            .handle_mouse_event(
                mouse_event(kind, mascot_col, mascot_row, KeyModifiers::NONE),
                area,
            )
            .expect("mascot mouse event");
    }
    assert!(
        runtime.take_pty_input_trace().is_empty(),
        "mascot_rect mouse events must never be forwarded to the PTY"
    );

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn scrollback_scrolls_only_pty_rect_keeps_ember_pinned_and_typing_snaps_back() {
    let started = Instant::now();
    let root = TestRoot::new("scroll-pinned");
    let config = TuiSessionConfig {
        session_id: Some("scroll-pinned".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(
        config,
        None,
        numbered_lines_and_wait_command(root.path(), 150),
        TuiRuntimeOptions {
            dock: DockMode::Right,
            ..TuiRuntimeOptions::default()
        },
    )
    .expect("scroll runtime starts");
    runtime.reset_viewport(100, 24).expect("scroll viewport");
    assert_eq!(
        runtime.screen().scrollback_capacity(),
        DEFAULT_VT_SCROLLBACK_LINES
    );
    assert!(
        wait_for_screen(&mut runtime, Duration::from_secs(5), |runtime| {
            runtime.screen().scrollback_len() >= 100
        }),
        "child did not push >100 lines into scrollback; len={}",
        runtime.screen().scrollback_len()
    );

    let area = Rect::new(0, 0, 100, 24);
    let layout = runtime.controller().run_layout(area, DockMode::Right);
    assert!(layout.is_disjoint());

    let live = render_run(&runtime, 100, 24);
    assert!(
        rect_has_non_default_cell(&live, layout.mascot),
        "half-block Ember must be rendered in mascot_rect"
    );
    let live_top = row_text(&live, layout.codex, 0);
    let live_top_number = line_number(&live_top);
    assert!(live_top_number > 0, "unexpected live top row {live_top:?}");

    let pty_col = layout.codex.x + 1;
    let pty_row = layout.codex.y + 1;
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollUp,
                pty_col,
                pty_row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("scroll up");
    assert_eq!(
        runtime.scrollback(),
        MOUSE_WHEEL_SCROLL_LINES,
        "one wheel notch scrolls three local lines"
    );
    assert_eq!(
        cursor_position_in(runtime.screen(), layout.codex),
        None,
        "live cursor must hide while scrolled back"
    );

    let scrolled = render_run(&runtime, 100, 24);
    let scrolled_top = row_text(&scrolled, layout.codex, 0);
    let scrolled_top_number = line_number(&scrolled_top);
    assert!(
        scrolled_top_number > 0 && scrolled_top_number < live_top_number,
        "pty_rect should show earlier lines: live={live_top:?} scrolled={scrolled_top:?}"
    );
    assert!(
        rects_equal_cells(&live, &scrolled, layout.mascot),
        "Ember mascot cells must stay exactly pinned while pty_rect scrolls"
    );

    // Mouse wheel over Ember must not scroll pty_rect or alter Ember.
    let mascot_col = layout.mascot.x + 2;
    let mascot_row = layout.mascot.y + 2;
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollUp,
                mascot_col,
                mascot_row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("scroll over mascot");
    assert_eq!(runtime.scrollback(), MOUSE_WHEEL_SCROLL_LINES);
    assert!(rects_equal_cells(
        &live,
        &render_run(&runtime, 100, 24),
        layout.mascot
    ));

    // Offset clamps cleanly to available scrollback and back to live bottom.
    for _ in 0..200 {
        runtime
            .handle_mouse_event(
                mouse_event(
                    MouseEventKind::ScrollUp,
                    pty_col,
                    pty_row,
                    KeyModifiers::NONE,
                ),
                area,
            )
            .expect("clamp up");
    }
    assert_eq!(
        runtime.scrollback(),
        runtime.screen().scrollback_len(),
        "scrollback offset must clamp to available history"
    );
    for _ in 0..400 {
        runtime
            .handle_mouse_event(
                mouse_event(
                    MouseEventKind::ScrollDown,
                    pty_col,
                    pty_row,
                    KeyModifiers::NONE,
                ),
                area,
            )
            .expect("clamp down");
    }
    assert_eq!(runtime.scrollback(), 0);

    // Typing snaps immediately back to live bottom.
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollUp,
                pty_col,
                pty_row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("scroll before typing");
    assert!(runtime.scrollback() > 0);
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
        .expect("type key");
    assert_eq!(
        runtime.scrollback(),
        0,
        "typing must auto-snap scrollback to the live bottom"
    );
    assert!(
        rects_equal_cells(&live, &render_run(&runtime, 100, 24), layout.mascot),
        "Ember stays pinned after auto-snap"
    );

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn scrollback_never_reemits_or_moves_sixel_dock() {
    let started = Instant::now();
    let root = TestRoot::new("scroll-sixel");
    let config = TuiSessionConfig {
        session_id: Some("scroll-sixel".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        renderer: RendererMode::Sixel,
        ..TuiSessionConfig::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(
        config,
        None,
        numbered_lines_and_wait_command(root.path(), 150),
        TuiRuntimeOptions {
            dock: DockMode::Right,
            ..TuiRuntimeOptions::default()
        },
    )
    .expect("Sixel scroll runtime starts");
    runtime.reset_viewport(100, 24).expect("Sixel viewport");
    assert!(
        wait_for_screen(&mut runtime, Duration::from_secs(5), |runtime| {
            runtime.screen().scrollback_len() >= 100
        }),
        "child did not fill scrollback"
    );

    let area = Rect::new(0, 0, 100, 24);
    let layout_before = runtime.controller().run_layout(area, DockMode::Right);
    let first = runtime.present_graphics(area);
    assert!(
        contains_sixel_dcs(&first),
        "initial Ember frame should emit Sixel"
    );
    assert!(
        runtime.present_graphics(area).is_empty(),
        "unchanged Ember must not re-emit Sixel"
    );

    let pty_col = layout_before.codex.x + 1;
    let pty_row = layout_before.codex.y + 1;
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollUp,
                pty_col,
                pty_row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("scroll pty");
    assert!(runtime.scrollback() > 0);

    let layout_after = runtime.controller().run_layout(area, DockMode::Right);
    assert_eq!(layout_before.mascot, layout_after.mascot);
    assert_eq!(layout_before.tier, layout_after.tier);
    assert!(
        runtime.present_graphics(area).is_empty(),
        "scrolling pty_rect must never re-emit, clear, or shift Ember's Sixel dock"
    );

    let mascot_col = layout_before.mascot.x + 2;
    let mascot_row = layout_before.mascot.y + 2;
    let scrollback_before = runtime.scrollback();
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::ScrollUp,
                mascot_col,
                mascot_row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("scroll mascot");
    assert_eq!(runtime.scrollback(), scrollback_before);
    assert!(runtime.present_graphics(area).is_empty());

    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
        .expect("type key");
    assert_eq!(runtime.scrollback(), 0);
    assert!(
        runtime.present_graphics(area).is_empty(),
        "auto-snap back to live bottom must not disturb the pinned Sixel dock"
    );

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn local_drag_selection_copies_via_osc52_and_bracketed_paste_is_gated() {
    let started = Instant::now();
    let root = TestRoot::new("local-selection");
    let config = TuiSessionConfig {
        session_id: Some("local-selection".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(
        config,
        None,
        output_and_wait_command(root.path(), b"HELLO"),
        TuiRuntimeOptions {
            dock: DockMode::Top,
            ..TuiRuntimeOptions::default()
        },
    )
    .expect("selection runtime starts");
    runtime.reset_viewport(80, 24).expect("selection viewport");
    assert!(
        wait_for_screen(&mut runtime, Duration::from_secs(5), |runtime| {
            runtime.screen_contents().contains("HELLO")
        }),
        "child did not render HELLO"
    );
    assert_eq!(
        runtime.screen().mouse_protocol_mode(),
        MouseProtocolMode::None
    );

    let area = Rect::new(0, 0, 80, 24);
    let layout = runtime.controller().run_layout(area, DockMode::Top);
    let pty = layout.codex;
    let row = pty.y;
    let start_col = pty.x;
    let end_col = pty.x + 4;
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                start_col,
                row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("selection down");
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                end_col,
                row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("selection drag");
    let highlighted = render_run(&runtime, 80, 24);
    assert!(
        highlighted[Position::new(start_col, row)]
            .modifier
            .contains(Modifier::REVERSED)
    );
    runtime
        .handle_mouse_event(
            mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                end_col,
                row,
                KeyModifiers::NONE,
            ),
            area,
        )
        .expect("selection up");
    assert!(runtime.take_pty_input_trace().is_empty());
    assert_eq!(
        runtime.take_host_output(),
        b"\x1b]52;c;SEVMTE8=\x07".to_vec(),
        "mouse-up should copy selected text via OSC 52"
    );

    // Ctrl+Shift+C re-copies the active selection without typing into the child.
    runtime
        .handle_key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ))
        .expect("ctrl-shift-c");
    assert_eq!(
        runtime.take_host_output(),
        b"\x1b]52;c;SEVMTE8=\x07".to_vec()
    );
    assert!(runtime.take_pty_input_trace().is_empty());

    // Child did not enable bracketed paste: raw bytes are written.
    runtime.handle_paste("raw").expect("raw paste");
    assert_eq!(runtime.take_pty_input_trace(), b"raw".to_vec());
    runtime.shutdown();

    // Child enabled bracketed paste: wrap in CSI 200~ / CSI 201~.
    let bracket_root = TestRoot::new("bracket-paste");
    let bracket_config = TuiSessionConfig {
        session_id: Some("bracket-paste".to_owned()),
        runtime_dir: Some(bracket_root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut bracketed = RunRuntime::start_with_command_builder(
        bracket_config,
        None,
        output_and_wait_command(bracket_root.path(), b"\x1b[?2004h"),
        TuiRuntimeOptions::default(),
    )
    .expect("bracketed runtime starts");
    bracketed
        .reset_viewport(80, 24)
        .expect("bracketed viewport");
    assert!(
        wait_for_screen(&mut bracketed, Duration::from_secs(5), |runtime| {
            runtime.screen().bracketed_paste()
        }),
        "child did not enable bracketed paste"
    );
    bracketed.handle_paste("wrapped").expect("wrapped paste");
    assert_eq!(
        bracketed.take_pty_input_trace(),
        b"\x1b[200~wrapped\x1b[201~".to_vec()
    );
    bracketed.shutdown();

    assert_eq!(encode_paste_for("abc", false), b"abc".to_vec());
    assert_eq!(
        encode_paste_for("abc", true),
        b"\x1b[200~abc\x1b[201~".to_vec()
    );
    assert!(
        !watch_terminal_options(TuiRuntimeOptions {
            mouse_capture: true,
            ..TuiRuntimeOptions::default()
        })
        .mouse_capture
    );

    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn vt100_scrollback_is_bounded_and_renders_earlier_scrolled_lines() {
    let mut parser = vt100::Parser::new(
        std::num::NonZeroU16::new(4).unwrap(),
        std::num::NonZeroU16::new(10).unwrap(),
        DEFAULT_VT_SCROLLBACK_LINES,
    );
    for line in 1..=150 {
        parser.process(format!("LINE-{line}\r\n").as_bytes());
    }
    assert_eq!(
        parser.screen().scrollback_capacity(),
        DEFAULT_VT_SCROLLBACK_LINES
    );
    assert!(parser.screen().scrollback_len() >= 100);

    let live_area = Rect::new(1, 1, 10, 4);
    let mut live_buffer = Buffer::empty(Rect::new(0, 0, 12, 6));
    render_vt_screen(parser.screen(), live_area, &mut live_buffer);
    let live_top = row_text(&live_buffer, live_area, 0);

    parser.screen_mut().set_scrollback(3);
    let mut scrolled_buffer = Buffer::empty(Rect::new(0, 0, 12, 6));
    render_vt_screen(parser.screen(), live_area, &mut scrolled_buffer);
    let scrolled_top = row_text(&scrolled_buffer, live_area, 0);
    assert!(
        line_number(&scrolled_top) > 0 && line_number(&scrolled_top) < line_number(&live_top),
        "expected earlier lines: live={live_top:?} scrolled={scrolled_top:?}"
    );
    assert_eq!(cursor_position_in(parser.screen(), live_area), None);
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

#[test]
fn graphics_layout_uses_compact_dock_and_stays_disjoint() {
    let wide = solve_run_for(Rect::new(0, 0, 100, 24), DockMode::Auto, false, true);
    assert_eq!(wide.tier, SpriteTier::Standard);
    assert_eq!(wide.mascot, Rect::new(74, 12, 26, 12));
    assert_eq!(wide.codex, Rect::new(0, 0, 74, 24));
    assert!(wide.is_disjoint());
    assert!(wide.covers_area());

    let narrow = solve_run_for(Rect::new(0, 0, 80, 24), DockMode::Auto, false, true);
    assert_eq!(narrow.tier, SpriteTier::Compact);
    assert_eq!(narrow.mascot.height, 8);
    assert_eq!(narrow.codex.height, 16);
    assert!(narrow.is_disjoint());
    assert!(narrow.covers_area());

    let watch_standard = solve_watch_for(Rect::new(0, 0, 80, 24), false, true);
    assert_eq!(watch_standard.tier, SpriteTier::Standard);
    assert_eq!(watch_standard.mascot.height, 12);
    assert_eq!(watch_standard.mascot.bottom(), 24);

    let watch_compact = solve_watch_for(Rect::new(0, 0, 50, 14), false, true);
    assert_eq!(watch_compact.tier, SpriteTier::Compact);
    assert_eq!(watch_compact.mascot.height, 8);

    let sizes = [
        (0_u16, 0_u16),
        (1, 1),
        (10, 6),
        (24, 10),
        (25, 8),
        (30, 10),
        (40, 12),
        (50, 14),
        (60, 20),
        (80, 24),
        (99, 24),
        (100, 16),
        (100, 24),
        (120, 40),
        (180, 50),
    ];
    for (width, height) in sizes {
        let area = Rect::new(2, 1, width, height);
        for dock in [
            DockMode::Auto,
            DockMode::Right,
            DockMode::Bottom,
            DockMode::Top,
        ] {
            for force_compact in [false, true] {
                let layout = solve_run_for(area, dock, force_compact, true);
                assert!(
                    layout.is_disjoint(),
                    "graphics overlap at {width}x{height} dock={dock:?}"
                );
                assert!(
                    layout.covers_area(),
                    "graphics layout must cover area at {width}x{height} dock={dock:?}"
                );
            }
        }
    }
}

#[test]
fn graphics_controller_emits_sixel_only_on_changes_and_respects_halfblock() {
    let clock = MockClock::new(1_000);
    let mut controller = graphics_controller(GraphicsProtocol::Sixel);
    let area = Rect::new(0, 0, 80, 24);

    let blank = render_watch(&controller, 80, 24);
    assert!(
        blank.content().iter().all(is_default_cell),
        "graphics frames must leave Ratatui mascot cells blank"
    );

    let first = controller.present_watch_graphics(area);
    assert!(!first.is_empty());
    assert!(
        first
            .windows(b"\x1bP0;1;0q".len())
            .any(|window| window == b"\x1bP0;1;0q")
    );
    let second = controller.present_watch_graphics(area);
    assert!(
        second.is_empty(),
        "unchanged frame must emit zero graphics bytes (zero flicker/clobber)"
    );

    apply_state(&mut controller, PetState::Working, &clock);
    let changed = controller.present_watch_graphics(area);
    assert!(!changed.is_empty());
    assert!(
        changed
            .windows(b"\x1bP0;1;0q".len())
            .any(|window| window == b"\x1bP0;1;0q")
    );
    assert!(
        changed.contains(&b' '),
        "state switch must clear old image cells"
    );

    let cleaned = controller.clear_graphics();
    assert!(!cleaned.is_empty());
    assert!(cleaned.contains(&b' '));
    assert!(!controller.present_watch_graphics(area).is_empty());

    let standard_mascot = Rect::new(74, 12, 26, 12);
    let mut run_controller = graphics_controller(GraphicsProtocol::Sixel);
    let _ = run_controller.present_run_graphics(SpriteTier::Standard, standard_mascot);
    let downgraded =
        run_controller.present_run_graphics(SpriteTier::Minimal, Rect::new(0, 23, 80, 1));
    assert!(!downgraded.is_empty());
    assert!(
        !downgraded.windows(2).any(|window| window == b"\x1bP"),
        "Minimal tier must clear graphics rather than emit Sixel"
    );

    let mut halfblock = graphics_controller(GraphicsProtocol::HalfBlock);
    let rendered = render_watch(&halfblock, 80, 24);
    assert!(
        rendered.content().iter().any(|cell| !is_default_cell(cell)),
        "HalfBlock must render glyph cells"
    );
    assert!(halfblock.present_watch_graphics(area).is_empty());
    let _ = halfblock.clear_graphics();
}

#[test]
fn graphics_clear_sequences_erase_cells_and_delete_kitty_image() {
    let rect = Rect::new(3, 4, 10, 2);
    let sixel = clear_rect_sequence(GraphicsProtocol::Sixel, rect);
    assert!(sixel.starts_with(b"\x1b7"));
    assert!(sixel.ends_with(b"\x1b8"));
    assert!(
        sixel
            .windows(b"\x1b[5;4H".len())
            .any(|window| window == b"\x1b[5;4H")
    );
    assert!(
        sixel
            .windows(b"\x1b[6;4H".len())
            .any(|window| window == b"\x1b[6;4H")
    );
    assert!(sixel.windows(10).any(|window| window == b"          "));
    assert!(
        !sixel.windows(2).any(|window| window == b"\x1b_"),
        "Sixel teardown should only erase cells"
    );

    let kitty = clear_rect_sequence(GraphicsProtocol::Kitty, rect);
    assert!(
        kitty
            .windows(b"\x1b_Ga=d,d=I,i=7001".len())
            .any(|window| window == b"\x1b_Ga=d,d=I,i=7001")
    );
    assert!(kitty.windows(10).any(|window| window == b"          "));
}

#[test]
fn run_runtime_graphics_dock_resizes_pty_to_compact_pane() {
    let started = Instant::now();
    let root = TestRoot::new("pty-graphics-resize");
    let config = TuiSessionConfig {
        session_id: Some("pty-graphics-session".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        renderer: RendererMode::Sixel,
        ..TuiSessionConfig::default()
    };
    #[cfg(windows)]
    let command = shell_command("set /p LINE=");
    #[cfg(unix)]
    let command = shell_command("IFS= read -r line");
    #[cfg(not(any(windows, unix)))]
    let command = CommandBuilder::new("sleep-helper");
    let mut runtime =
        RunRuntime::start_with_command_builder(config, None, command, TuiRuntimeOptions::default())
            .expect("graphics runtime starts");

    runtime.reset_viewport(100, 24).expect("wide reset");
    assert_eq!(runtime.pty_size(), (74, 24));
    runtime.reset_viewport(80, 24).expect("narrow reset");
    assert_eq!(runtime.pty_size(), (80, 16));
    runtime.reset_viewport(120, 40).expect("right dock reset");
    assert_eq!(runtime.pty_size(), (94, 40));

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn cli_watch_sixel_starts_and_exits_cleanly_in_pty() {
    let started = Instant::now();
    let root = TestRoot::new("cli-watch-sixel");
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_termibble"));
    command.arg("watch");
    command.arg("--renderer");
    command.arg("sixel");
    command.arg("--runtime-dir");
    command.arg(root.path().as_os_str());
    command.env_remove("NO_COLOR");
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("WT_SESSION", "termibble-test");

    let system = native_pty_system();
    let pair = system
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open test PTY");
    let mut child = pair
        .slave
        .spawn_command(command)
        .expect("spawn termibble watch in PTY");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
    let mut writer = pair.master.take_writer().expect("take PTY writer");
    let (sender, receiver) = std::sync::mpsc::channel();
    let _reader_thread = thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if sender.send(buffer[..count].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut collected = Vec::new();
    let mut saw_alt_screen = false;
    let mut answered_dsr = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        while let Ok(chunk) = receiver.try_recv() {
            collected.extend_from_slice(&chunk);
            if !answered_dsr && collected.windows(4).any(|window| window == b"\x1b[6n") {
                answered_dsr = true;
                let _ = writer.write_all(b"\x1b[1;1R");
                let _ = writer.flush();
            }
        }
        if collected.windows(8).any(|window| window == b"\x1b[?1049h") {
            saw_alt_screen = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        saw_alt_screen,
        "watch --renderer sixel did not enter the TUI; output prefix: {:?}",
        String::from_utf8_lossy(&collected[..collected.len().min(400)])
    );

    writer.write_all(b"q").expect("send quit key");
    writer.flush().expect("flush quit key");
    let mut status = None;
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < exit_deadline {
        while let Ok(chunk) = receiver.try_recv() {
            collected.extend_from_slice(&chunk);
        }
        if let Ok(Some(exit_status)) = child.try_wait() {
            status = Some(exit_status);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    drop(writer);
    drop(pair.master);
    let status = status.expect("termibble watch must exit after q");
    assert!(status.success(), "watch exit status was {status:?}");
    for enable in [b"\x1b[?1000h".as_slice(), b"\x1b[?1002h", b"\x1b[?1003h"] {
        assert!(
            !collected
                .windows(enable.len())
                .any(|window| window == enable),
            "watch must never enable mouse capture; found {:?}",
            String::from_utf8_lossy(enable)
        );
    }
    assert!(started.elapsed() < Duration::from_secs(10));
}

fn run_emit_hook(root: &Path, payload: &str, session_env: Option<&str>, debug: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_termibble"));
    command.args(["emit", "--agent", "codex"]);
    command.env("TERMIBBLE_RUNTIME_DIR", root);
    match session_env {
        Some(session) => {
            command.env("TERMIBBLE_SESSION", session);
        }
        None => {
            command.env_remove("TERMIBBLE_SESSION");
        }
    }
    command.env_remove("CODEX_SESSION_ID");
    command.env_remove("CODEX_THREAD_ID");
    command.env_remove("GEMINI_SESSION_ID");
    if debug {
        command.env("TERMIBBLE_DEBUG", "1");
    } else {
        command.env_remove("TERMIBBLE_DEBUG");
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn termibble emit");
    child
        .stdin
        .take()
        .expect("emit stdin")
        .write_all(payload.as_bytes())
        .expect("write hook payload");
    child.wait_with_output().expect("wait termibble emit")
}

fn wait_run_state(runtime: &mut RunRuntime, clock: &MockClock, expected: PetState) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let _ = runtime.step_with_clock(clock);
        if runtime.controller().state() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for RunRuntime state {expected:?}, current {:?}",
        runtime.controller().state()
    );
}

fn wait_watch_state(runtime: &mut WatchRuntime, clock: &MockClock, expected: PetState) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let _ = runtime.step_with_clock(clock);
        if runtime.controller().state() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for WatchRuntime state {expected:?}, current {:?}",
        runtime.controller().state()
    );
}

fn contains_sixel_dcs(bytes: &[u8]) -> bool {
    bytes
        .windows(b"\x1bP0;1;0q".len())
        .any(|window| window == b"\x1bP0;1;0q")
}

#[test]
fn full_state_cycle_run_runtime_sixel_emit_env_and_latest_fallback() {
    let started = Instant::now();
    let root = TestRoot::new("full-cycle-run");
    let config = TuiSessionConfig {
        session_id: Some("run-cycle".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        renderer: RendererMode::Sixel,
        ..TuiSessionConfig::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder(
        config,
        None,
        read_line_command(),
        TuiRuntimeOptions::default(),
    )
    .expect("run runtime starts");
    runtime.reset_viewport(100, 24).expect("viewport");
    let clock = MockClock::new(1_000);
    runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);

    let area = Rect::new(0, 0, 100, 24);
    let idle_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&idle_gfx));
    assert!(
        runtime.present_graphics(area).is_empty(),
        "unchanged Idle frame must not re-emit Sixel"
    );

    // TERMIBBLE_SESSION explicitly targets the runtime.
    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"codex-live-1","seq":1}"#,
        Some("run-cycle"),
        false,
    );
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    wait_run_state(&mut runtime, &clock, PetState::Working);
    let working_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&working_gfx));
    assert_ne!(working_gfx, idle_gfx, "Sixel must change Idle -> Working");
    assert!(runtime.present_graphics(area).is_empty());

    // Animation advances inside WORKING and emits a different Sixel image.
    clock.advance(125);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let working_frame_two = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&working_frame_two));
    assert_ne!(working_frame_two, working_gfx);

    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"PermissionRequest","session_id":"codex-live-1","seq":2,"tool_name":"shell"}"#,
        Some("run-cycle"),
        false,
    );
    assert!(out.status.success());
    wait_run_state(
        &mut runtime,
        &clock,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
    );
    let waiting_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&waiting_gfx));
    assert_ne!(waiting_gfx, working_frame_two);
    clock.advance(333);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let waiting_frame_two = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&waiting_frame_two));
    assert_ne!(waiting_frame_two, waiting_gfx);

    // PreToolUse without prior UserPromptSubmit wakes WAITING_INPUT -> WORKING.
    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"pre_tool_use","session_id":"codex-live-1","seq":3}"#,
        Some("run-cycle"),
        false,
    );
    assert!(out.status.success());
    wait_run_state(&mut runtime, &clock, PetState::Working);
    let pre_tool_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&pre_tool_gfx));
    assert_ne!(pre_tool_gfx, waiting_frame_two);

    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"Stop","session_id":"codex-live-1","seq":4}"#,
        Some("run-cycle"),
        false,
    );
    assert!(out.status.success());
    wait_run_state(&mut runtime, &clock, PetState::Completed);
    let completed_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&completed_gfx));
    assert_ne!(completed_gfx, pre_tool_gfx);

    clock.advance(200);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let completed_frame_two = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&completed_frame_two));
    assert_ne!(completed_frame_two, completed_gfx);

    // 150 s COMPLETED timer expires back to IDLE.
    clock.advance(150_001);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);
    let idle_after_timer = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&idle_after_timer));
    assert_ne!(idle_after_timer, completed_frame_two);

    // Force latest.json to point at a dead session; emit with TERMIBBLE_SESSION
    // unset (and then stale) must scan live session.json descriptors.
    let stale_dir = root.path().join("stale-dead");
    fs::create_dir_all(&stale_dir).expect("stale dir");
    let stale_descriptor = json!({
        "v": 1,
        "session_id": "stale-dead",
        "pid": u32::MAX - 1,
        "tcp_addr": null,
        "jsonl_path": stale_dir.join("events.jsonl").to_string_lossy(),
        "agent": "codex",
        "started_at_ms": 1
    });
    fs::write(
        stale_dir.join("session.json"),
        serde_json::to_vec(&stale_descriptor).expect("stale descriptor"),
    )
    .expect("write stale descriptor");
    let stale_latest = json!({
        "v": 1,
        "session_id": "stale-dead",
        "session_json": stale_dir.join("session.json").to_string_lossy()
    });
    fs::write(
        root.path().join("latest.json"),
        serde_json::to_vec(&stale_latest).expect("stale latest"),
    )
    .expect("write stale latest");

    // Missing TERMIBBLE_SESSION -> latest.json stale -> live scan.
    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"codex-live-1","seq":5}"#,
        None,
        false,
    );
    assert!(out.status.success());
    wait_run_state(&mut runtime, &clock, PetState::Working);
    let after_scan_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&after_scan_gfx));

    // Stale TERMIBBLE_SESSION env -> retry latest/scan fallback.
    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"PermissionDenied","session_id":"codex-live-1","seq":6}"#,
        Some("stale-env-session"),
        false,
    );
    assert!(out.status.success());
    wait_run_state(
        &mut runtime,
        &clock,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
    );
    let error_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&error_gfx));
    assert_ne!(error_gfx, after_scan_gfx);
    clock.advance(333);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let error_frame_two = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&error_frame_two));
    assert_ne!(error_frame_two, error_gfx);

    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"interrupt","session_id":"codex-live-1","seq":7}"#,
        None,
        false,
    );
    assert!(out.status.success());
    wait_run_state(&mut runtime, &clock, PetState::Idle);
    let final_idle_gfx = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&final_idle_gfx));
    assert_ne!(final_idle_gfx, error_frame_two);
    clock.advance(750);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let final_idle_frame_two = runtime.present_graphics(area);
    assert!(contains_sixel_dcs(&final_idle_frame_two));
    assert_ne!(final_idle_frame_two, final_idle_gfx);

    runtime.shutdown();
    assert!(!root.path().join("run-cycle").exists());
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn full_state_cycle_watch_runtime_halfblock_and_frame_animation() {
    let started = Instant::now();
    let root = TestRoot::new("full-cycle-watch");
    let config = TuiSessionConfig {
        session_id: Some("watch-cycle".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime =
        WatchRuntime::start(config, TuiRuntimeOptions::default()).expect("watch starts");
    runtime.controller_mut().reset_viewport(80, 24);
    let clock = MockClock::new(2_000);
    runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);
    let idle = render_watch(runtime.controller(), 80, 24);
    assert!(idle.content().iter().any(|cell| !is_default_cell(cell)));

    // Missing TERMIBBLE_SESSION resolves via latest.json.
    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"codex-watch-1","seq":1}"#,
        None,
        false,
    );
    assert!(out.status.success());
    wait_watch_state(&mut runtime, &clock, PetState::Working);
    let working = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&idle, &working));

    clock.advance(125);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let working_frame_two = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&working, &working_frame_two));

    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"PermissionRequest","session_id":"codex-watch-1","seq":2}"#,
        Some("watch-cycle"),
        false,
    );
    assert!(out.status.success());
    wait_watch_state(
        &mut runtime,
        &clock,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
    );
    let waiting = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&waiting, &working_frame_two));
    clock.advance(333);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let waiting_frame_two = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&waiting, &waiting_frame_two));

    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"PermissionDenied","session_id":"codex-watch-1","seq":3}"#,
        Some("watch-cycle"),
        false,
    );
    assert!(out.status.success());
    wait_watch_state(
        &mut runtime,
        &clock,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
    );
    let error = render_watch(runtime.controller(), 80, 24);
    // ERROR shares the baked WAITING_INPUT frames.
    assert!(buffers_equal(&waiting, &error));
    clock.advance(333);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let error_frame_two = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&error, &error_frame_two));

    // PreToolUse alone wakes WAITING_INPUT(Error) -> WORKING.
    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"PreToolUse","session_id":"codex-watch-1","seq":4}"#,
        None,
        false,
    );
    assert!(out.status.success());
    wait_watch_state(&mut runtime, &clock, PetState::Working);
    let working_after_tool = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&error_frame_two, &working_after_tool));

    let out = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"Stop","session_id":"codex-watch-1","seq":5}"#,
        None,
        false,
    );
    assert!(out.status.success());
    wait_watch_state(&mut runtime, &clock, PetState::Completed);
    let completed = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&working_after_tool, &completed));

    clock.advance(200);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let completed_frame_two = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&completed, &completed_frame_two));

    clock.advance(150_001);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);
    let idle_after_timer = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&completed_frame_two, &idle_after_timer));
    clock.advance(750);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().frame_index(), 1);
    let idle_frame_two = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&idle_after_timer, &idle_frame_two));

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn watch_demo_cycles_idle_working_waiting_error_completed_every_three_seconds() {
    let root = TestRoot::new("watch-demo");
    let config = TuiSessionConfig {
        session_id: Some("demo-watch".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime =
        WatchRuntime::start(config, TuiRuntimeOptions::default()).expect("watch starts");
    runtime.enable_demo();
    assert!(runtime.demo_enabled());
    let clock = MockClock::new(0);
    runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);
    let idle = render_watch(runtime.controller(), 80, 24);

    clock.advance(2_999);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);
    clock.advance(1);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Working);
    let working = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&idle, &working));

    clock.advance(3_000);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(
        runtime.controller().state(),
        PetState::WaitingInput {
            kind: AlertKind::Input
        }
    );
    let waiting = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&working, &waiting));

    clock.advance(3_000);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(
        runtime.controller().state(),
        PetState::WaitingInput {
            kind: AlertKind::Error
        }
    );
    let error = render_watch(runtime.controller(), 80, 24);
    // Error shares the baked WAITING_INPUT frames.
    assert!(buffers_equal(&waiting, &error));

    clock.advance(3_000);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Completed);
    let completed = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&error, &completed));

    clock.advance(3_000);
    let _ = runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);
    let idle_again = render_watch(runtime.controller(), 80, 24);
    assert!(!buffers_equal(&completed, &idle_again));

    runtime.shutdown();
}

#[test]
fn rollout_watcher_fallback_drives_run_runtime_without_hooks() {
    let started = Instant::now();
    let root = TestRoot::new("rollout-fallback");
    let sessions_dir = root.path().join("codex-sessions");
    let day_dir = sessions_dir.join("2026").join("12").join("30");
    fs::create_dir_all(&day_dir).expect("rollout dir");
    let rollout_path = day_dir.join("rollout-test.jsonl");
    fs::write(
        &rollout_path,
        concat!(
            r#"{"type":"session_meta","payload":{"id":"rollout-1","cwd":"C:\\fake","base_instructions":"ignored"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
            "\n"
        ),
    )
    .expect("write rollout");
    let watcher = CodexRolloutWatcher::with_sessions_dir(Some(sessions_dir.clone()), None);
    let config = TuiSessionConfig {
        session_id: Some("rollout-run".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        completion_duration_ms: 60_000,
        ..TuiSessionConfig::default()
    };
    let mut runtime = RunRuntime::start_with_command_builder_and_rollout(
        config,
        None,
        read_line_command(),
        TuiRuntimeOptions::default(),
        watcher,
    )
    .expect("run runtime starts");
    runtime.reset_viewport(100, 24).expect("viewport");
    let clock = MockClock::new(1_000);
    runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Working);

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&rollout_path)
        .expect("open rollout append");
    writeln!(
        file,
        r#"{{"type":"response_item","payload":{{"type":"function_call","name":"shell","arguments":"{{}}"}}}}"#
    )
    .expect("append function_call");
    writeln!(
        file,
        r#"{{"type":"event_msg","payload":{{"type":"task_complete","last_agent_message":"done"}}}}"#
    )
    .expect("append task_complete");
    clock.advance(250);
    runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Completed);

    clock.advance(60_001);
    runtime.step_with_clock(&clock);
    assert_eq!(runtime.controller().state(), PetState::Idle);

    runtime.shutdown();
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn emit_debug_logs_structured_delivery_without_payload_secrets_and_stale_env_fallback() {
    let root = TestRoot::new("emit-debug-structured");
    let config = TuiSessionConfig {
        session_id: Some("debug-live".to_owned()),
        runtime_dir: Some(root.path().to_path_buf()),
        transport: TransportMode::Both,
        ..TuiSessionConfig::default()
    };
    let mut runtime =
        WatchRuntime::start(config, TuiRuntimeOptions::default()).expect("watch starts");
    runtime.controller_mut().reset_viewport(80, 24);
    let clock = MockClock::new(3_000);
    runtime.step_with_clock(&clock);

    let secret = "SECRET_PROMPT_NEVER_LOG_123";
    let payload = format!(
        r#"{{"hook_event_name":"UserPromptSubmit","session_id":"codex-debug","seq":1,"prompt":"{secret}"}}"#
    );
    let out = run_emit_hook(root.path(), &payload, Some("stale-env-session"), true);
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("termibble emit:"));
    assert!(stderr.contains("agent=codex"));
    assert!(stderr.contains("event=task_started"));
    assert!(stderr.contains("target_session=debug-live"));
    assert!(stderr.contains("SentTcp") || stderr.contains("SentJsonl"));
    assert!(!stderr.contains(secret), "debug must never log prompt text");
    wait_watch_state(&mut runtime, &clock, PetState::Working);

    let ignored = run_emit_hook(
        root.path(),
        r#"{"hook_event_name":"FutureUnknownEvent","session_id":"codex-debug"}"#,
        None,
        true,
    );
    assert!(ignored.status.success());
    assert!(ignored.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&ignored.stderr);
    assert!(stderr.contains("ignored=unrecognized hook event ignored"));
    assert!(stderr.contains("target_session=debug-live"));

    runtime.shutdown();
}
