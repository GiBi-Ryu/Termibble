pub mod guard;
pub mod layout;
pub mod pty;

use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use portable_pty::CommandBuilder;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;

use crate::anim_scheduler::AnimScheduler;
use crate::cli::{ColorMode, DockMode};
use crate::core_state::{
    AgentSource, AlertKind, Clock, EventKind, NormalizedEvent, PetState, SystemClock,
};
use crate::ipc_bus::protocol::IpcError;
use crate::ipc_bus::session::SessionAgent;
use crate::ipc_bus::{IpcBus, IpcBusConfig, IpcStateBridge, TransportMode};
use crate::sprite_engine::capability::detect_color_tier;
use crate::sprite_engine::{ColorTier, EmberSprite, SpriteTier};

pub use guard::{
    DISABLE_BRACKETED_PASTE, DISABLE_MOUSE_CAPTURE, DISABLE_SYNCHRONIZED_OUTPUT,
    ENTER_ALTERNATE_SCREEN, HIDE_CURSOR, LEAVE_ALTERNATE_SCREEN, RESET_SCROLL_MARGINS, RESET_SGR,
    SHOW_CURSOR, SYNC_BEGIN, SYNC_END, TerminalGuard, TerminalMode, TerminalOptions,
    restore_active_terminal, restore_sequence, signal_requested, stdout_is_terminal,
    take_signal_request,
};
pub use layout::{
    DEFAULT_RESIZE_DEBOUNCE_MS, RESIZE_DEBOUNCE_MAX_MS, RESIZE_DEBOUNCE_MIN_MS,
    RUN_AUTO_RIGHT_MIN_COLS, RUN_MIN_CODEX_COLS, RUN_RIGHT_DOCK_PADDING, ResizeDebouncer,
    RunLayout, WatchLayout, rects_overlap, solve_run, solve_watch,
};
pub use pty::{
    BRACKETED_PASTE_BEGIN, BRACKETED_PASTE_END, DEFAULT_CODEX_PROGRAM, DEFAULT_WINDOWS_PATHEXT,
    PtySession, build_codex_command, command_builder_for_resolved, cursor_position_in,
    encode_key_event, encode_paste, is_detach_hotkey, render_vt_screen, resolve_executable,
    resolve_executable_with,
};

/// Maximum time the watch TUI waits for terminal input before checking
/// IPC/timers. 100 ms keeps alerts well under the 250 ms PRD budget while
/// keeping idle wakeups low (10/sec).
pub const DEFAULT_MAX_POLL_MS: u64 = 100;
/// Run mode polls quickly so PTY output and forwarded keys feel instant.
pub const RUN_MAX_POLL_MS: u64 = 16;
pub const CTRL_C_EXIT_CODE: i32 = 130;

#[derive(Debug, Clone)]
pub struct TuiSessionConfig {
    pub session_id: Option<String>,
    pub runtime_dir: Option<PathBuf>,
    pub transport: TransportMode,
    pub agent: SessionAgent,
    pub completion_duration_ms: u64,
    pub color_mode: ColorMode,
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
    force_compact: bool,
    resize: ResizeDebouncer,
    dirty: bool,
    max_poll_ms: u64,
    viewport: Option<(u16, u16)>,
}

impl TuiController {
    pub fn new(config: ControllerConfig) -> Self {
        Self {
            bridge: IpcStateBridge::with_completion_duration_ms(config.completion_duration_ms),
            scheduler: AnimScheduler::new(config.reduced_motion),
            color_tier: config.color_tier,
            force_compact: config.force_compact,
            resize: ResizeDebouncer::new(config.debounce_ms),
            dirty: true,
            max_poll_ms: config.max_poll_ms.max(1),
            viewport: None,
        }
    }

    pub fn for_session(session: &TuiSessionConfig, options: &TuiRuntimeOptions) -> Self {
        let color_tier = detect_color_tier(session.color_mode);
        Self::new(ControllerConfig {
            completion_duration_ms: session.completion_duration_ms,
            color_tier,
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
        let _updates = self.bridge.poll(bus, clock);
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
        solve_watch(area, self.force_compact)
    }

    pub fn run_layout(&self, area: Rect, dock: DockMode) -> RunLayout {
        solve_run(area, dock, self.force_compact)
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
        if let Some(sprite) = EmberSprite::new(
            self.bridge.state(),
            self.scheduler.frame_index(),
            tier,
            self.color_tier,
        ) {
            frame.render_widget(&sprite, area);
        }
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

pub struct WatchRuntime {
    bus: IpcBus,
    controller: TuiController,
    clock: SystemClock,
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

    pub fn now_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    pub fn step(&mut self) -> bool {
        self.controller.step(&self.bus, &self.clock)
    }

    pub fn step_with_clock(&mut self, clock: &dyn Clock) -> bool {
        self.controller.step(&self.bus, clock)
    }

    pub fn shutdown(&mut self) {
        if !self.shutdown_done {
            self.shutdown_done = true;
            self.bus.shutdown();
        }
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
    child_exit_code: Option<i32>,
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
        Self::start_with_command_builder(config, startup_cwd, command, options)
    }

    pub fn start_with_command_builder(
        config: TuiSessionConfig,
        startup_cwd: Option<&Path>,
        mut command: CommandBuilder,
        options: TuiRuntimeOptions,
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
        let initial_layout = solve_run(
            Rect::new(0, 0, initial_cols, initial_rows),
            options.dock,
            config.force_compact,
        );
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

        let mut controller = TuiController::for_session(&config, &options);
        controller.reset_viewport(initial_cols, initial_rows);
        Ok(Self {
            bus,
            pty,
            controller,
            clock: SystemClock::new(),
            dock: options.dock,
            child_exit_code: None,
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

    pub fn reset_viewport(&mut self, cols: u16, rows: u16) -> Result<(), TuiError> {
        self.controller.reset_viewport(cols, rows);
        let layout = solve_run(
            Rect::new(0, 0, cols, rows),
            self.dock,
            self.controller.force_compact(),
        );
        self.pty
            .resize(layout.codex.width.max(1), layout.codex.height.max(1))?;
        self.controller.mark_dirty();
        Ok(())
    }

    fn sync_pty_size(&mut self) -> Result<bool, TuiError> {
        let Some((cols, rows)) = self.controller.viewport() else {
            return Ok(false);
        };
        let layout = solve_run(
            Rect::new(0, 0, cols, rows),
            self.dock,
            self.controller.force_compact(),
        );
        let target = (layout.codex.width.max(1), layout.codex.height.max(1));
        if self.pty.size() == target {
            return Ok(false);
        }
        self.pty.resize(target.0, target.1)?;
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
        if is_detach_hotkey(&key) {
            return Ok(true);
        }
        if let Some(bytes) = encode_key_event(&key) {
            self.pty.write_input(&bytes)?;
            self.pty.drain_output();
            self.controller.mark_dirty();
        }
        Ok(false)
    }

    pub fn handle_paste(&mut self, text: &str) -> Result<(), TuiError> {
        let bytes = encode_paste(text);
        self.pty.write_input(&bytes)?;
        self.pty.drain_output();
        self.controller.mark_dirty();
        Ok(())
    }

    pub fn step_with_clock(&mut self, clock: &dyn Clock) -> bool {
        let mut changed = self.controller.apply_ipc_from_bus(&self.bus, clock);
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

    pub fn step(&mut self) -> bool {
        let clock = SystemClock::new();
        self.step_with_clock(&clock)
    }

    pub fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let layout = solve_run(area, self.dock, self.controller.force_compact());
        if layout.codex.width > 0 && layout.codex.height > 0 {
            render_vt_screen(self.pty.screen(), layout.codex, frame.buffer_mut());
            if let Some((cursor_x, cursor_y)) = cursor_position_in(self.pty.screen(), layout.codex)
            {
                frame.set_cursor_position((cursor_x, cursor_y));
            }
        }
        self.controller
            .render_mascot(frame, layout.mascot, layout.tier);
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

fn draw_watch(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    controller: &TuiController,
    synchronized: bool,
) -> io::Result<()> {
    begin_frame(terminal, synchronized)?;
    let draw_result = terminal
        .draw(|frame| controller.render_watch(frame))
        .map(|_| ());
    end_frame(terminal, synchronized);
    draw_result
}

fn draw_run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    runtime: &RunRuntime,
    synchronized: bool,
) -> io::Result<()> {
    begin_frame(terminal, synchronized)?;
    let draw_result = terminal.draw(|frame| runtime.render(frame)).map(|_| ());
    end_frame(terminal, synchronized);
    draw_result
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

pub fn run_watch_tui(
    runtime: &mut WatchRuntime,
    options: TuiRuntimeOptions,
) -> Result<i32, TuiError> {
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
                    runtime.controller(),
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
                        let now_ms = runtime.now_ms();
                        runtime.controller_mut().on_resize(cols, rows, now_ms);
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

    drop(terminal);
    guard.restore();
    loop_result?;
    Ok(exit_code)
}

pub fn run_codex_tui(
    runtime: &mut RunRuntime,
    options: TuiRuntimeOptions,
) -> Result<i32, TuiError> {
    let (mut guard, mut terminal) = enter_terminal(options)?;
    let initial = terminal.size()?;
    runtime.reset_viewport(initial.width, initial.height)?;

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
                    Event::Paste(text) => runtime.handle_paste(&text)?,
                    Event::Resize(cols, rows) => {
                        let now_ms = runtime.now_ms();
                        runtime.controller_mut().on_resize(cols, rows, now_ms);
                    }
                    _ => {}
                }
            }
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

    drop(terminal);
    guard.restore();
    loop_result?;
    Ok(exit_code)
}
