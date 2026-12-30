pub mod graphics;
pub mod guard;
pub mod layout;
pub mod pty;
pub mod rollout;

use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use portable_pty::CommandBuilder;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;

use crate::anim_scheduler::AnimScheduler;
use crate::cli::{ColorMode, DockMode, RendererMode};
use crate::core_state::{
    AgentSource, AlertKind, Clock, EventKind, NormalizedEvent, PetState, SystemClock,
};
use crate::ipc_bus::protocol::IpcError;
use crate::ipc_bus::session::SessionAgent;
use crate::ipc_bus::{IpcBus, IpcBusConfig, IpcStateBridge, TransportMode};
use crate::sprite_engine::capability::{
    GraphicsProtocol, detect_color_tier, detect_graphics_protocol,
};
use crate::sprite_engine::{ColorTier, EmberSprite, SpriteTier};

pub use graphics::GraphicsPresenter;
pub use guard::{
    DISABLE_BRACKETED_PASTE, DISABLE_MOUSE_CAPTURE, DISABLE_SYNCHRONIZED_OUTPUT,
    ENTER_ALTERNATE_SCREEN, HIDE_CURSOR, LEAVE_ALTERNATE_SCREEN, RESET_SCROLL_MARGINS, RESET_SGR,
    SHOW_CURSOR, SYNC_BEGIN, SYNC_END, TerminalGuard, TerminalMode, TerminalOptions,
    restore_active_terminal, restore_sequence, set_graphics_cleanup, signal_requested,
    stdout_is_terminal, take_graphics_cleanup, take_signal_request,
};
pub use layout::{
    DEFAULT_RESIZE_DEBOUNCE_MS, GRAPHICS_COMPACT_CELLS, GRAPHICS_STANDARD_CELLS,
    RESIZE_DEBOUNCE_MAX_MS, RESIZE_DEBOUNCE_MIN_MS, RUN_AUTO_RIGHT_MIN_COLS, RUN_MIN_CODEX_COLS,
    RUN_RIGHT_DOCK_PADDING, ResizeDebouncer, RunLayout, WatchLayout, rects_overlap, solve_run,
    solve_run_for, solve_watch, solve_watch_for,
};
pub use pty::{
    BRACKETED_PASTE_BEGIN, BRACKETED_PASTE_END, DEFAULT_CODEX_PROGRAM, DEFAULT_VT_SCROLLBACK_LINES,
    DEFAULT_WINDOWS_PATHEXT, MOUSE_WHEEL_SCROLL_LINES, PtySession, build_codex_command,
    command_builder_for_resolved, cursor_position_in, encode_key_event, encode_mouse_event,
    encode_paste, encode_paste_for, is_detach_hotkey, render_vt_screen, resolve_executable,
    resolve_executable_with,
};
pub use rollout::{CodexRolloutWatcher, RolloutActivity};

/// Maximum time the watch TUI waits for terminal input before checking
/// IPC/timers. 100 ms keeps alerts well under the 250 ms PRD budget while
/// keeping idle wakeups low (10/sec).
pub const DEFAULT_MAX_POLL_MS: u64 = 100;
/// Run mode polls quickly so PTY output and forwarded keys feel instant.
pub const RUN_MAX_POLL_MS: u64 = 16;
pub const CTRL_C_EXIT_CODE: i32 = 130;
pub const DEMO_CYCLE_INTERVAL_MS: u64 = 3_000;

#[derive(Debug, Clone)]
pub struct TuiSessionConfig {
    pub session_id: Option<String>,
    pub runtime_dir: Option<PathBuf>,
    pub transport: TransportMode,
    pub agent: SessionAgent,
    pub completion_duration_ms: u64,
    pub color_mode: ColorMode,
    pub renderer: RendererMode,
    pub force_compact: bool,
    pub reduced_motion: bool,
}

impl Default for TuiSessionConfig {
    fn default() -> Self {
        Self {
            session_id: None,
            runtime_dir: None,
            transport: TransportMode::Both,
            agent: SessionAgent::Any,
            completion_duration_ms: crate::core_state::DEFAULT_COMPLETION_DURATION_MS,
            color_mode: ColorMode::Auto,
            // Deterministic half-block default for tests; `main` always sets
            // the resolved CLI/config renderer (Auto in normal use).
            renderer: RendererMode::HalfBlock,
            force_compact: false,
            reduced_motion: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiRuntimeOptions {
    pub mouse_capture: bool,
    pub bracketed_paste: bool,
    pub synchronized_output: bool,
    pub debounce_ms: u64,
    pub max_poll_ms: u64,
    pub dock: DockMode,
}

impl Default for TuiRuntimeOptions {
    fn default() -> Self {
        Self {
            mouse_capture: false,
            bracketed_paste: true,
            synchronized_output: false,
            debounce_ms: DEFAULT_RESIZE_DEBOUNCE_MS,
            max_poll_ms: DEFAULT_MAX_POLL_MS,
            dock: DockMode::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerConfig {
    pub completion_duration_ms: u64,
    pub color_tier: ColorTier,
    pub graphics_protocol: GraphicsProtocol,
    pub force_compact: bool,
    pub reduced_motion: bool,
    pub debounce_ms: u64,
    pub max_poll_ms: u64,
}

#[derive(Debug)]
pub enum TuiError {
    Ipc(IpcError),
    Io(io::Error),
    Pty(String),
    NotATerminal,
}

impl fmt::Display for TuiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ipc(error) => write!(formatter, "IPC error: {error}"),
            Self::Io(error) => write!(formatter, "terminal I/O error: {error}"),
            Self::Pty(message) => write!(formatter, "PTY error: {message}"),
            Self::NotATerminal => formatter.write_str("an interactive terminal (TTY) is required"),
        }
    }
}

impl Error for TuiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Ipc(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Pty(_) | Self::NotATerminal => None,
        }
    }
}

impl From<IpcError> for TuiError {
    fn from(error: IpcError) -> Self {
        Self::Ipc(error)
    }
}

impl From<io::Error> for TuiError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug)]
pub struct TuiController {
    bridge: IpcStateBridge,
    scheduler: AnimScheduler,
    color_tier: ColorTier,
    graphics: GraphicsPresenter,
    force_compact: bool,
    resize: ResizeDebouncer,
    dirty: bool,
    max_poll_ms: u64,
    viewport: Option<(u16, u16)>,
    last_ipc_event_ms: Option<u64>,
}

impl TuiController {
    pub fn new(config: ControllerConfig) -> Self {
        Self {
            bridge: IpcStateBridge::with_completion_duration_ms(config.completion_duration_ms),
            scheduler: AnimScheduler::new(config.reduced_motion),
            color_tier: config.color_tier,
            graphics: GraphicsPresenter::new(config.graphics_protocol),
            force_compact: config.force_compact,
            resize: ResizeDebouncer::new(config.debounce_ms),
            dirty: true,
            max_poll_ms: config.max_poll_ms.max(1),
            viewport: None,
            last_ipc_event_ms: None,
        }
    }

    pub fn for_session(session: &TuiSessionConfig, options: &TuiRuntimeOptions) -> Self {
        let color_tier = detect_color_tier(session.color_mode);
        let graphics_protocol = detect_graphics_protocol(session.renderer);
        Self::new(ControllerConfig {
            completion_duration_ms: session.completion_duration_ms,
            color_tier,
            graphics_protocol,
            force_compact: session.force_compact,
            reduced_motion: session.reduced_motion,
            debounce_ms: options.debounce_ms,
            max_poll_ms: options.max_poll_ms,
        })
    }

    pub const fn state(&self) -> PetState {
        self.bridge.state()
    }

    pub const fn frame_index(&self) -> usize {
        self.scheduler.frame_index()
    }

    pub const fn color_tier(&self) -> ColorTier {
        self.color_tier
    }

    pub const fn graphics_protocol(&self) -> GraphicsProtocol {
        self.graphics.protocol()
    }

    pub fn graphics_active(&self) -> bool {
        self.graphics.uses_graphics()
    }

    pub const fn force_compact(&self) -> bool {
        self.force_compact
    }

    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub const fn viewport(&self) -> Option<(u16, u16)> {
        self.viewport
    }

    pub fn reset_viewport(&mut self, cols: u16, rows: u16) {
        self.viewport = Some((cols, rows));
        self.resize.reset(cols, rows);
        self.dirty = true;
    }

    pub fn on_resize(&mut self, cols: u16, rows: u16, now_ms: u64) {
        self.resize.on_resize(cols, rows, now_ms);
    }

    pub fn apply_event(&mut self, event: &NormalizedEvent, clock: &dyn Clock) -> bool {
        let before = self.bridge.state();
        let _ = self.bridge.apply_event(event, clock);
        let after = self.bridge.state();
        if after != before {
            let _ = self.scheduler.sync_state(after, clock.now_unix_ms());
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn apply_ipc_from_bus(&mut self, bus: &IpcBus, clock: &dyn Clock) -> bool {
        let before = self.bridge.state();
        let updates = self.bridge.poll(bus, clock);
        if !updates.is_empty() {
            self.last_ipc_event_ms = Some(clock.now_unix_ms());
        }
        let after = self.bridge.state();
        if after != before {
            let _ = self.scheduler.sync_state(after, clock.now_unix_ms());
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn advance(&mut self, clock: &dyn Clock) -> bool {
        let now_ms = clock.now_unix_ms();
        let mut changed = false;

        if let Some((cols, rows)) = self.resize.poll(now_ms) {
            self.viewport = Some((cols, rows));
            self.dirty = true;
            changed = true;
        }

        let before = self.bridge.state();
        let _ = self.bridge.machine_mut().tick_at(now_ms);
        let after = self.bridge.state();
        if after != before {
            let _ = self.scheduler.sync_state(after, now_ms);
            self.dirty = true;
            changed = true;
        }

        if self.scheduler.tick(after, now_ms).should_redraw() {
            self.dirty = true;
            changed = true;
        }
        changed
    }

    pub fn step(&mut self, bus: &IpcBus, clock: &dyn Clock) -> bool {
        let mut changed = self.apply_ipc_from_bus(bus, clock);
        changed |= self.advance(clock);
        changed
    }

    pub fn next_wakeup_delay_ms(&self, now_ms: u64) -> u64 {
        let mut delay = self.max_poll_ms;
        if let Some(animation) = self.scheduler.next_wakeup_delay_ms(now_ms) {
            delay = delay.min(animation);
        }
        if let Some(deadline) = self.bridge.machine().completion_deadline_ms() {
            delay = delay.min(deadline.saturating_sub(now_ms));
        }
        if let Some(deadline) = self.resize.next_wakeup_ms() {
            delay = delay.min(deadline.saturating_sub(now_ms));
        }
        delay.max(1)
    }

    pub fn handle_watch_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q' | 'Q') if !ctrl => true,
            KeyCode::Esc => true,
            KeyCode::Char('c' | 'C') if ctrl => true,
            _ => false,
        }
    }

    pub fn watch_layout(&self, area: Rect) -> WatchLayout {
        solve_watch_for(area, self.force_compact, self.graphics_active())
    }

    pub fn run_layout(&self, area: Rect, dock: DockMode) -> RunLayout {
        solve_run_for(area, dock, self.force_compact, self.graphics_active())
    }

    pub fn render_watch(&self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let layout = self.watch_layout(area);
        self.render_mascot(frame, layout.mascot, layout.tier);
    }

    pub fn render_mascot(&self, frame: &mut ratatui::Frame<'_>, area: Rect, tier: SpriteTier) {
        if tier == SpriteTier::Hidden || area.width == 0 || area.height == 0 {
            return;
        }
        if self.graphics_active() && GraphicsPresenter::is_graphics_tier(tier) {
            // Real pixel graphics are emitted directly after Ratatui's diff
            // flush; leaving these cells blank prevents text clobbering.
            return;
        }
        if let Some(sprite) = EmberSprite::new(
            self.bridge.state(),
            self.scheduler.frame_index(),
            tier,
            self.color_tier,
        ) {
            frame.render_widget(&sprite, area);
        }
    }

    pub fn present_watch_graphics(&mut self, area: Rect) -> Vec<u8> {
        let layout = self.watch_layout(area);
        self.present_graphics_for_layout(layout.tier, layout.mascot)
    }

    pub fn present_run_graphics(&mut self, tier: SpriteTier, mascot: Rect) -> Vec<u8> {
        self.present_graphics_for_layout(tier, mascot)
    }

    fn present_graphics_for_layout(&mut self, tier: SpriteTier, mascot: Rect) -> Vec<u8> {
        self.graphics.present(
            self.bridge.state(),
            self.scheduler.frame_index(),
            tier,
            mascot,
        )
    }

    pub fn clear_graphics(&mut self) -> Vec<u8> {
        self.graphics.clear()
    }

    pub const fn last_ipc_event_ms(&self) -> Option<u64> {
        self.last_ipc_event_ms
    }
}

fn ipc_config_for_session(config: &TuiSessionConfig) -> IpcBusConfig {
    let mut bus_config = IpcBusConfig::new()
        .with_transport(config.transport)
        .with_agent(config.agent);
    if let Some(session_id) = &config.session_id {
        bus_config = bus_config.with_session_id(session_id.clone());
    }
    if let Some(runtime_dir) = &config.runtime_dir {
        bus_config = bus_config.with_sessions_root(runtime_dir.clone());
    }
    bus_config
}

/// Local in-pane text selection used while the child has not enabled mouse
/// reporting. Coordinates are `(column, row)` relative to `pty_rect`'s
/// visible vt100 screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextSelection {
    anchor: (u16, u16),
    cursor: (u16, u16),
}

impl TextSelection {
    fn ordered(self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.cursor.1, self.cursor.0) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    fn is_empty(self) -> bool {
        self.anchor == self.cursor
    }
}

fn rect_contains_cell(rect: Rect, column: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && column >= rect.x
        && column < rect.right()
        && row >= rect.y
        && row < rect.bottom()
}

fn pty_cell(rect: Rect, column: u16, row: u16) -> (u16, u16) {
    let max_col = rect.width.saturating_sub(1);
    let max_row = rect.height.saturating_sub(1);
    (
        column.saturating_sub(rect.x).min(max_col),
        row.saturating_sub(rect.y).min(max_row),
    )
}

fn pty_cell_clamped(rect: Rect, column: u16, row: u16) -> (u16, u16) {
    if rect.width == 0 || rect.height == 0 {
        return (0, 0);
    }
    let last_col = rect.right().saturating_sub(1);
    let last_row = rect.bottom().saturating_sub(1);
    (
        column.clamp(rect.x, last_col).saturating_sub(rect.x),
        row.clamp(rect.y, last_row).saturating_sub(rect.y),
    )
}

fn is_copy_shortcut(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('c' | 'C'))
}

fn is_paste_shortcut(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('v' | 'V'))
}

fn is_shift_page_scroll(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
}

#[cfg(windows)]
fn read_system_clipboard() -> Option<String> {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;

    type Handle = *mut c_void;
    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> Handle;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(handle: Handle) -> *mut c_void;
        fn GlobalUnlock(handle: Handle) -> i32;
        fn GlobalSize(handle: Handle) -> usize;
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: only dropped after a successful OpenClipboard call.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    // SAFETY: the clipboard is closed by ClipboardGuard, the global-memory
    // handle is locked only while reading, and the slice length comes from
    // GlobalSize in UTF-16 code units.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let _guard = ClipboardGuard;
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return None;
        }
        let pointer = GlobalLock(handle).cast::<u16>();
        if pointer.is_null() {
            return None;
        }
        let width = GlobalSize(handle) / std::mem::size_of::<u16>();
        let units = std::slice::from_raw_parts(pointer, width);
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        let text = OsString::from_wide(&units[..end])
            .to_string_lossy()
            .into_owned();
        let _ = GlobalUnlock(handle);
        Some(text)
    }
}

#[cfg(target_os = "macos")]
fn read_system_clipboard() -> Option<String> {
    let output = std::process::Command::new("pbpaste").output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn read_system_clipboard() -> Option<String> {
    None
}

pub struct WatchRuntime {
    bus: IpcBus,
    controller: TuiController,
    clock: SystemClock,
    demo: bool,
    demo_step: usize,
    demo_seq: u64,
    demo_next_ms: Option<u64>,
    shutdown_done: bool,
}

impl WatchRuntime {
    pub fn start(config: TuiSessionConfig, options: TuiRuntimeOptions) -> Result<Self, TuiError> {
        let bus_config = ipc_config_for_session(&config);
        let bus = IpcBus::start(bus_config)?;
        let controller = TuiController::for_session(&config, &options);
        Ok(Self {
            bus,
            controller,
            clock: SystemClock::new(),
            demo: false,
            demo_step: 0,
            demo_seq: 0,
            demo_next_ms: None,
            shutdown_done: false,
        })
    }

    /// Cycle Idle -> Working -> WaitingInput -> Error -> Completed -> Idle
    /// every 3 s for visual verification without an agent.
    pub fn enable_demo(&mut self) {
        self.demo = true;
        self.demo_step = 0;
        self.demo_seq = 0;
        self.demo_next_ms = None;
    }

    pub const fn demo_enabled(&self) -> bool {
        self.demo
    }

    pub fn bus(&self) -> &IpcBus {
        &self.bus
    }

    pub fn controller(&self) -> &TuiController {
        &self.controller
    }

    pub fn controller_mut(&mut self) -> &mut TuiController {
        &mut self.controller
    }

    pub fn session_id(&self) -> &str {
        self.bus.session_id()
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    pub fn step(&mut self) -> bool {
        let clock = SystemClock::new();
        self.step_with_clock(&clock)
    }

    pub fn step_with_clock(&mut self, clock: &dyn Clock) -> bool {
        let mut changed = false;
        if self.demo {
            let now_ms = clock.now_unix_ms();
            let mut next_ms = self
                .demo_next_ms
                .unwrap_or_else(|| now_ms.saturating_add(DEMO_CYCLE_INTERVAL_MS));
            let mut fired = false;
            while now_ms >= next_ms {
                if self.apply_demo_event(clock) {
                    changed = true;
                }
                next_ms = next_ms.saturating_add(DEMO_CYCLE_INTERVAL_MS);
                fired = true;
            }
            self.demo_next_ms = Some(next_ms);
            if fired {
                self.controller.mark_dirty();
            }
        }
        changed |= self.controller.step(&self.bus, clock);
        changed
    }

    fn apply_demo_event(&mut self, clock: &dyn Clock) -> bool {
        let (kind, alert) = match self.demo_step % 5 {
            0 => (EventKind::TaskStarted, None),
            1 => (EventKind::AttentionNeeded, Some(AlertKind::Input)),
            2 => (EventKind::TaskFailed, Some(AlertKind::Error)),
            3 => (EventKind::TaskCompleted, None),
            _ => (EventKind::TaskCancelled, None),
        };
        self.demo_step = self.demo_step.saturating_add(1);
        self.demo_seq = self.demo_seq.saturating_add(1).max(1);
        let mut event =
            NormalizedEvent::new("termibble-demo", self.demo_seq, AgentSource::Codex, kind);
        if let Some(alert) = alert {
            event = event.with_alert_kind(alert);
        }
        self.controller.apply_event(&event, clock)
    }

    pub fn shutdown(&mut self) {
        if !self.shutdown_done {
            self.shutdown_done = true;
            self.bus.shutdown();
        }
    }

    pub fn clear_graphics(&mut self) -> Vec<u8> {
        self.controller.clear_graphics()
    }
}

impl Drop for WatchRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct RunRuntime {
    bus: IpcBus,
    pty: PtySession,
    controller: TuiController,
    clock: SystemClock,
    dock: DockMode,
    rollout: CodexRolloutWatcher,
    rollout_seq: u64,
    child_exit_code: Option<i32>,
    selection: Option<TextSelection>,
    host_output: Vec<u8>,
    shutdown_done: bool,
}

impl RunRuntime {
    pub fn start_default(
        config: TuiSessionConfig,
        startup_cwd: Option<&Path>,
        extra_args: &[String],
        options: TuiRuntimeOptions,
    ) -> Result<Self, TuiError> {
        let command = build_codex_command(extra_args, startup_cwd)?;
        Self::start_with_command_builder_and_rollout(
            config,
            startup_cwd,
            command,
            options,
            CodexRolloutWatcher::new(startup_cwd),
        )
    }

    pub fn start_with_command_builder(
        config: TuiSessionConfig,
        startup_cwd: Option<&Path>,
        command: CommandBuilder,
        options: TuiRuntimeOptions,
    ) -> Result<Self, TuiError> {
        Self::start_with_command_builder_and_rollout(
            config,
            startup_cwd,
            command,
            options,
            CodexRolloutWatcher::disabled(),
        )
    }

    pub fn start_with_command_builder_and_rollout(
        config: TuiSessionConfig,
        startup_cwd: Option<&Path>,
        mut command: CommandBuilder,
        options: TuiRuntimeOptions,
        rollout: CodexRolloutWatcher,
    ) -> Result<Self, TuiError> {
        let mut bus_config = ipc_config_for_session(&config);
        bus_config = bus_config.with_agent(SessionAgent::Codex);
        let mut bus = IpcBus::start(bus_config)?;

        command.env("TERMIBBLE_SESSION", bus.session_id());
        command.env("TERMIBBLE_RUNTIME_DIR", bus.paths().sessions_root());
        if let Some(cwd) = startup_cwd {
            command.cwd(cwd);
        }
        if command.get_env("TERM").is_none() {
            command.env("TERM", "xterm-256color");
        }

        let (initial_cols, initial_rows) = crossterm::terminal::size().unwrap_or((100, 30));
        let mut controller = TuiController::for_session(&config, &options);
        let initial_layout =
            controller.run_layout(Rect::new(0, 0, initial_cols, initial_rows), options.dock);
        let pty = match PtySession::spawn(
            command,
            initial_layout.codex.width.max(1),
            initial_layout.codex.height.max(1),
        ) {
            Ok(pty) => pty,
            Err(error) => {
                bus.shutdown();
                return Err(error);
            }
        };

        controller.reset_viewport(initial_cols, initial_rows);
        Ok(Self {
            bus,
            pty,
            controller,
            clock: SystemClock::new(),
            dock: options.dock,
            rollout,
            rollout_seq: 0,
            child_exit_code: None,
            selection: None,
            host_output: Vec::new(),
            shutdown_done: false,
        })
    }

    pub fn bus(&self) -> &IpcBus {
        &self.bus
    }

    pub fn controller(&self) -> &TuiController {
        &self.controller
    }

    pub fn controller_mut(&mut self) -> &mut TuiController {
        &mut self.controller
    }

    pub fn session_id(&self) -> &str {
        self.bus.session_id()
    }

    pub const fn child_exit_code(&self) -> Option<i32> {
        self.child_exit_code
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    pub fn pty_size(&self) -> (u16, u16) {
        self.pty.size()
    }

    pub fn screen_contents(&self) -> String {
        self.pty.screen().contents()
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.pty.screen()
    }

    pub fn scrollback(&self) -> usize {
        self.pty.scrollback()
    }

    pub fn take_pty_input_trace(&mut self) -> Vec<u8> {
        self.pty.take_input_trace()
    }

    pub fn take_host_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.host_output)
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn reset_viewport(&mut self, cols: u16, rows: u16) -> Result<(), TuiError> {
        self.selection = None;
        self.controller.reset_viewport(cols, rows);
        let layout = self
            .controller
            .run_layout(Rect::new(0, 0, cols, rows), self.dock);
        self.pty
            .resize(layout.codex.width.max(1), layout.codex.height.max(1))?;
        self.controller.mark_dirty();
        Ok(())
    }

    fn sync_pty_size(&mut self) -> Result<bool, TuiError> {
        let Some((cols, rows)) = self.controller.viewport() else {
            return Ok(false);
        };
        let layout = self
            .controller
            .run_layout(Rect::new(0, 0, cols, rows), self.dock);
        let target = (layout.codex.width.max(1), layout.codex.height.max(1));
        if self.pty.size() == target {
            return Ok(false);
        }
        self.pty.resize(target.0, target.1)?;
        self.selection = None;
        self.controller.mark_dirty();
        Ok(true)
    }

    fn apply_exit_event(&mut self, success: bool, code: i32, clock: &dyn Clock) {
        if self.child_exit_code.is_some() {
            return;
        }
        self.child_exit_code = Some(if success { 0 } else { code.max(1) });
        let kind = if success {
            EventKind::SessionEnded
        } else {
            EventKind::TaskFailed
        };
        let mut event =
            NormalizedEvent::new(self.bus.session_id(), u64::MAX, AgentSource::Codex, kind);
        if !success {
            event = event.with_alert_kind(AlertKind::Error);
        }
        let _ = self.controller.apply_event(&event, clock);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Result<bool, TuiError> {
        if key.kind == KeyEventKind::Release {
            return Ok(false);
        }
        if is_detach_hotkey(&key) {
            return Ok(true);
        }
        if is_copy_shortcut(&key) {
            self.copy_current_selection();
            return Ok(false);
        }
        if is_paste_shortcut(&key) {
            self.paste_system_clipboard()?;
            return Ok(false);
        }
        if is_shift_page_scroll(&key)
            && self.pty.screen().mouse_protocol_mode() == vt100::MouseProtocolMode::None
        {
            if !self.pty.screen().alternate_screen() {
                let page = isize::try_from(self.pty.size().1.max(1)).unwrap_or(isize::MAX);
                let delta = if key.code == KeyCode::PageUp {
                    page
                } else {
                    -page
                };
                if self.pty.scroll_by(delta) {
                    self.controller.mark_dirty();
                }
                return Ok(false);
            }
            // In the alternate screen without local scrollback, forward an
            // explicit Shift+PgUp/PgDn as plain PageUp/PageDown. Mouse wheel
            // events never synthesize Up/Down or page keys.
            let mut plain = key;
            plain.modifiers = KeyModifiers::NONE;
            if let Some(bytes) = encode_key_event(&plain) {
                self.pty.write_input(&bytes)?;
                self.pty.drain_output();
                self.controller.mark_dirty();
            }
            return Ok(false);
        }
        let Some(bytes) = encode_key_event(&key) else {
            return Ok(false);
        };
        if !is_shift_page_scroll(&key) && self.pty.scrollback() > 0 {
            self.pty.set_scrollback(0);
            self.controller.mark_dirty();
        }
        self.pty.write_input(&bytes)?;
        self.pty.drain_output();
        self.controller.mark_dirty();
        Ok(false)
    }

    pub fn handle_paste(&mut self, text: &str) -> Result<(), TuiError> {
        if self.pty.scrollback() > 0 {
            self.pty.set_scrollback(0);
        }
        let bracketed = self.pty.screen().bracketed_paste();
        let bytes = encode_paste_for(text, bracketed);
        self.pty.write_input(&bytes)?;
        self.pty.drain_output();
        self.controller.mark_dirty();
        Ok(())
    }

    /// Route a mouse event using `area` as the outer terminal frame.
    ///
    /// - Inside `pty_rect` with child mouse reporting enabled: translate to
    ///   1-based `pty_rect`-relative coordinates and forward using the child's
    ///   requested protocol/encoding.
    /// - Inside `pty_rect` without child mouse reporting: use the wheel for
    ///   local VT100 scrollback (normal screen only) and left-drag for local
    ///   text selection/copy.
    /// - Outside `pty_rect` (including `mascot_rect`): never forward to the
    ///   PTY and never alter Ember's layout or frames.
    pub fn handle_mouse_event(&mut self, mouse: MouseEvent, area: Rect) -> Result<(), TuiError> {
        let layout = self.controller.run_layout(area, self.dock);
        let pty_rect = layout.codex;
        let in_pty = rect_contains_cell(pty_rect, mouse.column, mouse.row);
        let mode = self.pty.screen().mouse_protocol_mode();

        if mode != vt100::MouseProtocolMode::None {
            self.selection = None;
            if !in_pty {
                return Ok(());
            }
            if self.pty.scrollback() > 0 {
                self.pty.set_scrollback(0);
            }
            let encoding = self.pty.screen().mouse_protocol_encoding();
            if let Some(bytes) =
                encode_mouse_event(&mouse, mode, encoding, (pty_rect.x, pty_rect.y))
            {
                self.pty.write_input(&bytes)?;
                self.pty.drain_output();
                self.controller.mark_dirty();
            }
            return Ok(());
        }

        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if !in_pty {
                    return Ok(());
                }
                self.selection = None;
                if self.pty.screen().alternate_screen() {
                    // The alternate screen has no local scrollback and wheel
                    // input must never become Up/Down prompt-history keys.
                    return Ok(());
                }
                let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    MOUSE_WHEEL_SCROLL_LINES as isize
                } else {
                    -(MOUSE_WHEEL_SCROLL_LINES as isize)
                };
                if self.pty.scroll_by(delta) {
                    self.controller.mark_dirty();
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !in_pty {
                    self.selection = None;
                    return Ok(());
                }
                let cell = pty_cell(pty_rect, mouse.column, mouse.row);
                self.selection = Some(TextSelection {
                    anchor: cell,
                    cursor: cell,
                });
                self.controller.mark_dirty();
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.selection.is_some() {
                    let cell = pty_cell_clamped(pty_rect, mouse.column, mouse.row);
                    if let Some(selection) = self.selection.as_mut()
                        && selection.cursor != cell
                    {
                        selection.cursor = cell;
                        self.controller.mark_dirty();
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(mut selection) = self.selection.take() {
                    selection.cursor = pty_cell_clamped(pty_rect, mouse.column, mouse.row);
                    if selection.is_empty() {
                        self.controller.mark_dirty();
                    } else {
                        let text = self.selection_text(selection);
                        self.queue_clipboard_copy(&text);
                        self.selection = Some(selection);
                        self.controller.mark_dirty();
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) if in_pty => {
                self.paste_system_clipboard()?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn handle_focus_event(&mut self, focused: bool) -> Result<(), TuiError> {
        if !self.pty.focus_reporting() {
            return Ok(());
        }
        let sequence: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
        self.pty.write_input(sequence)?;
        self.pty.drain_output();
        Ok(())
    }

    fn selection_text(&self, selection: TextSelection) -> String {
        let (start, end) = selection.ordered();
        let screen = self.pty.screen();
        let (screen_rows, screen_cols) = {
            let (rows, cols) = screen.size();
            (rows.get(), cols.get())
        };
        if screen_rows == 0 || screen_cols == 0 {
            return String::new();
        }
        let max_row = screen_rows.saturating_sub(1);
        let max_col = screen_cols.saturating_sub(1);
        let start_row = start.1.min(max_row);
        let end_row = end.1.min(max_row);
        let mut lines = Vec::new();
        for row in start_row..=end_row {
            let first_col = if row == start_row { start.0 } else { 0 }.min(max_col);
            let last_col = if row == end_row { end.0 } else { max_col }.min(max_col);
            let mut line = String::new();
            for col in first_col..=last_col {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let contents = cell.contents();
                if contents.is_empty() {
                    line.push(' ');
                } else {
                    line.push_str(contents);
                }
            }
            lines.push(line.trim_end().to_owned());
        }
        lines.join("\n")
    }

    fn queue_clipboard_copy(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let encoded = crate::sprite_engine::graphics::base64_encode(text.as_bytes());
        self.host_output
            .extend_from_slice(format!("\x1b]52;c;{encoded}\x07").as_bytes());
    }

    fn copy_current_selection(&mut self) -> bool {
        let Some(selection) = self.selection else {
            return false;
        };
        if selection.is_empty() {
            return false;
        }
        let text = self.selection_text(selection);
        if text.is_empty() {
            return false;
        }
        self.queue_clipboard_copy(&text);
        true
    }

    fn paste_system_clipboard(&mut self) -> Result<bool, TuiError> {
        let Some(text) = read_system_clipboard() else {
            return Ok(false);
        };
        self.handle_paste(&text)?;
        Ok(true)
    }

    pub fn step_with_clock(&mut self, clock: &dyn Clock) -> bool {
        let now_ms = clock.now_unix_ms();
        let mut changed = self.controller.apply_ipc_from_bus(&self.bus, clock);
        let hooks_recent = self
            .controller
            .last_ipc_event_ms()
            .is_some_and(|last| now_ms.saturating_sub(last) < 2_000);
        if !hooks_recent {
            for activity in self.rollout.poll(now_ms) {
                if self.apply_rollout_activity(activity, clock) {
                    changed = true;
                }
            }
        }
        changed |= self.controller.advance(clock);

        if self.pty.drain_output() {
            changed = true;
            self.controller.mark_dirty();
        }
        match self.sync_pty_size() {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(_) => {
                self.apply_exit_event(false, 1, clock);
                changed = true;
            }
        }
        if self.child_exit_code.is_none()
            && let Some(status) = self.pty.try_wait()
        {
            let code = i32::try_from(status.exit_code()).unwrap_or(1);
            self.apply_exit_event(status.success(), code, clock);
            changed = true;
        }
        changed
    }

    fn apply_rollout_activity(&mut self, activity: RolloutActivity, clock: &dyn Clock) -> bool {
        let kind = match activity {
            RolloutActivity::Working => EventKind::ActivityHeartbeat,
            RolloutActivity::Completed => EventKind::TaskCompleted,
            RolloutActivity::Cancelled => EventKind::TaskCancelled,
        };
        self.rollout_seq = self.rollout_seq.saturating_add(1);
        let event = NormalizedEvent::new(
            "codex-rollout-fallback",
            self.rollout_seq,
            AgentSource::Codex,
            kind,
        );
        self.controller.apply_event(&event, clock)
    }

    pub fn step(&mut self) -> bool {
        let clock = SystemClock::new();
        self.step_with_clock(&clock)
    }

    pub fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let layout = self.controller.run_layout(area, self.dock);
        if layout.codex.width > 0 && layout.codex.height > 0 {
            render_vt_screen(self.pty.screen(), layout.codex, frame.buffer_mut());
            self.render_selection(layout.codex, frame.buffer_mut());
            if let Some((cursor_x, cursor_y)) = cursor_position_in(self.pty.screen(), layout.codex)
            {
                frame.set_cursor_position((cursor_x, cursor_y));
            }
        }
        self.controller
            .render_mascot(frame, layout.mascot, layout.tier);
    }

    fn render_selection(&self, area: Rect, buffer: &mut Buffer) {
        let Some(selection) = self.selection else {
            return;
        };
        if self.pty.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
            || area.width == 0
            || area.height == 0
        {
            return;
        }
        let (start, end) = selection.ordered();
        let max_row = area.height.saturating_sub(1);
        let max_col = area.width.saturating_sub(1);
        if start.1 > max_row {
            return;
        }
        let end_row = end.1.min(max_row);
        for row in start.1..=end_row {
            let first_col = if row == start.1 {
                start.0.min(max_col)
            } else {
                0
            };
            let last_col = if row == end_row {
                end.0.min(max_col)
            } else {
                max_col
            };
            for col in first_col..=last_col {
                let position =
                    Position::new(area.x.saturating_add(col), area.y.saturating_add(row));
                buffer[position].modifier.insert(Modifier::REVERSED);
            }
        }
    }

    pub fn present_graphics(&mut self, area: Rect) -> Vec<u8> {
        let layout = self.controller.run_layout(area, self.dock);
        self.controller
            .present_run_graphics(layout.tier, layout.mascot)
    }

    pub fn clear_graphics(&mut self) -> Vec<u8> {
        self.controller.clear_graphics()
    }

    pub fn shutdown(&mut self) {
        if !self.shutdown_done {
            self.shutdown_done = true;
            self.pty.kill();
            self.bus.shutdown();
        }
    }
}

impl Drop for RunRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn enter_terminal(
    options: TuiRuntimeOptions,
) -> Result<(TerminalGuard, Terminal<CrosstermBackend<io::Stdout>>), TuiError> {
    let guard = TerminalGuard::enter(TerminalOptions {
        mouse_capture: options.mouse_capture,
        bracketed_paste: options.bracketed_paste,
        synchronized_output: options.synchronized_output,
    })?;
    let terminal = match Terminal::new(CrosstermBackend::new(io::stdout())) {
        Ok(terminal) => terminal,
        Err(error) => {
            drop(guard);
            return Err(TuiError::Io(error));
        }
    };
    Ok((guard, terminal))
}

fn begin_frame(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    synchronized: bool,
) -> io::Result<()> {
    if synchronized {
        terminal.backend_mut().write_all(SYNC_BEGIN.as_bytes())?;
        terminal.backend_mut().flush()?;
    }
    Ok(())
}

fn end_frame(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, synchronized: bool) {
    if synchronized {
        let _ = terminal.backend_mut().write_all(SYNC_END.as_bytes());
        let _ = terminal.backend_mut().flush();
    }
}

fn write_terminal_bytes(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    bytes: &[u8],
) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    terminal.backend_mut().write_all(bytes)?;
    terminal.backend_mut().flush()
}

fn draw_watch(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    controller: &mut TuiController,
    synchronized: bool,
) -> io::Result<()> {
    begin_frame(terminal, synchronized)?;
    terminal.draw(|frame| controller.render_watch(frame))?;
    let size = terminal.size()?;
    let graphics = controller.present_watch_graphics(Rect::new(0, 0, size.width, size.height));
    if !graphics.is_empty() {
        terminal.backend_mut().write_all(&graphics)?;
    }
    end_frame(terminal, synchronized);
    terminal.backend_mut().flush()
}

fn draw_run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    runtime: &mut RunRuntime,
    synchronized: bool,
) -> io::Result<()> {
    begin_frame(terminal, synchronized)?;
    terminal.draw(|frame| runtime.render(frame))?;
    let size = terminal.size()?;
    let graphics = runtime.present_graphics(Rect::new(0, 0, size.width, size.height));
    if !graphics.is_empty() {
        terminal.backend_mut().write_all(&graphics)?;
    }
    end_frame(terminal, synchronized);
    terminal.backend_mut().flush()
}

fn poll_terminal_events(timeout: Duration) -> io::Result<Vec<Event>> {
    let mut events = Vec::new();
    if event::poll(timeout)? {
        loop {
            events.push(event::read()?);
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
    Ok(events)
}

/// `watch` is a passive mascot display: it must never grab the terminal mouse
/// so native Windows Terminal clicks, selection, and pane focus keep working.
pub fn watch_terminal_options(options: TuiRuntimeOptions) -> TuiRuntimeOptions {
    TuiRuntimeOptions {
        mouse_capture: false,
        ..options
    }
}

pub fn run_watch_tui(
    runtime: &mut WatchRuntime,
    options: TuiRuntimeOptions,
) -> Result<i32, TuiError> {
    let options = watch_terminal_options(options);
    let (mut guard, mut terminal) = enter_terminal(options)?;
    let initial = terminal.size()?;
    runtime
        .controller_mut()
        .reset_viewport(initial.width, initial.height);

    let mut exit_code = 0;
    let loop_result = (|| -> Result<(), TuiError> {
        loop {
            let _ = runtime.step();
            if take_signal_request() {
                exit_code = CTRL_C_EXIT_CODE;
                break;
            }
            if runtime.controller().is_dirty() {
                draw_watch(
                    &mut terminal,
                    runtime.controller_mut(),
                    options.synchronized_output,
                )?;
                runtime.controller_mut().clear_dirty();
            }

            let timeout_ms = runtime.controller().next_wakeup_delay_ms(runtime.now_ms());
            let events = poll_terminal_events(Duration::from_millis(timeout_ms))?;
            let mut quit = false;
            for event in events {
                match event {
                    Event::Key(key) => {
                        if runtime.controller_mut().handle_watch_key(key) {
                            quit = true;
                            break;
                        }
                    }
                    Event::Resize(cols, rows) => {
                        let clear = runtime.clear_graphics();
                        write_terminal_bytes(&mut terminal, &clear)?;
                        let now_ms = runtime.now_ms();
                        runtime.controller_mut().on_resize(cols, rows, now_ms);
                        runtime.controller_mut().mark_dirty();
                    }
                    _ => {}
                }
            }
            if quit {
                exit_code = 0;
                break;
            }
        }
        Ok(())
    })();

    let clear = runtime.clear_graphics();
    let _ = write_terminal_bytes(&mut terminal, &clear);
    drop(terminal);
    guard.restore();
    loop_result?;
    Ok(exit_code)
}

pub fn run_codex_tui(
    runtime: &mut RunRuntime,
    options: TuiRuntimeOptions,
) -> Result<i32, TuiError> {
    // Run mode captures host mouse events so wheel input can be routed to the
    // child protocol or local scrollback instead of leaking Up/Down arrows,
    // and so clicks/drags reach mouse-aware editors and Codex's TUI.
    let options = TuiRuntimeOptions {
        mouse_capture: true,
        ..options
    };
    let (mut guard, mut terminal) = enter_terminal(options)?;
    let initial = terminal.size()?;
    runtime.reset_viewport(initial.width, initial.height)?;
    let mut area = Rect::new(0, 0, initial.width, initial.height);

    let mut exit_code = 0;
    let loop_result = (|| -> Result<(), TuiError> {
        loop {
            let _ = runtime.step();
            if let Some(code) = runtime.child_exit_code() {
                exit_code = code;
                break;
            }
            if take_signal_request() {
                exit_code = CTRL_C_EXIT_CODE;
                break;
            }
            if runtime.controller().is_dirty() {
                draw_run(&mut terminal, runtime, options.synchronized_output)?;
                runtime.controller_mut().clear_dirty();
            }

            let timeout_ms = runtime
                .controller()
                .next_wakeup_delay_ms(runtime.now_ms())
                .min(RUN_MAX_POLL_MS);
            let events = poll_terminal_events(Duration::from_millis(timeout_ms))?;
            let mut detach = false;
            for event in events {
                match event {
                    Event::Key(key) => {
                        if runtime.handle_key(key)? {
                            detach = true;
                            break;
                        }
                    }
                    Event::Mouse(mouse) => runtime.handle_mouse_event(mouse, area)?,
                    Event::FocusGained => runtime.handle_focus_event(true)?,
                    Event::FocusLost => runtime.handle_focus_event(false)?,
                    Event::Paste(text) => runtime.handle_paste(&text)?,
                    Event::Resize(cols, rows) => {
                        area = Rect::new(0, 0, cols, rows);
                        runtime.clear_selection();
                        let clear = runtime.clear_graphics();
                        write_terminal_bytes(&mut terminal, &clear)?;
                        let now_ms = runtime.now_ms();
                        runtime.controller_mut().on_resize(cols, rows, now_ms);
                        runtime.controller_mut().mark_dirty();
                    }
                }
            }
            let host_output = runtime.take_host_output();
            write_terminal_bytes(&mut terminal, &host_output)?;
            if detach {
                exit_code = 0;
                break;
            }
            // Pump the PTY immediately after input so Codex echoes without
            // waiting for the next poll interval.
            let _ = runtime.step();
        }
        Ok(())
    })();

    let clear = runtime.clear_graphics();
    let _ = write_terminal_bytes(&mut terminal, &clear);
    drop(terminal);
    guard.restore();
    loop_result?;
    Ok(exit_code)
}
