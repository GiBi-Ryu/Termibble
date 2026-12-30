pub mod guard;
pub mod input_bar;
pub mod layout;
pub mod transcript;

use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::{Value, json};

use crate::agent_adapters::codex_rpc::{CodexRpcProcess, CodexRpcUiEvent};
use crate::anim_scheduler::AnimScheduler;
use crate::cli::ColorMode;
use crate::core_state::{Clock, NormalizedEvent, PetState, SystemClock};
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
pub use input_bar::{
    APPROVAL_CONTROLS, ApprovalPrompt, DEFAULT_HISTORY_CAPACITY, InputBar, MAX_INPUT_CHARS,
    render_input_bar,
};
pub use layout::{
    DEFAULT_RESIZE_DEBOUNCE_MS, INPUT_BAND_HEIGHT, LayoutRects, RESIZE_DEBOUNCE_MAX_MS,
    RESIZE_DEBOUNCE_MIN_MS, ResizeDebouncer, WatchLayout, rects_overlap, solve, solve_watch,
};
pub use transcript::{
    DEFAULT_TRANSCRIPT_CAPACITY, MAX_TRANSCRIPT_LINE_CHARS, TranscriptBuffer, sanitize_text,
};

/// Maximum time the TUI waits for terminal input before checking IPC/timers.
/// 100 ms keeps alerts well under the 250 ms PRD budget while keeping idle
/// wakeups low (10/sec) for the <0.5% idle CPU budget.
pub const DEFAULT_MAX_POLL_MS: u64 = 100;
pub const CTRL_C_EXIT_CODE: i32 = 130;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    Watch,
    Run,
}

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
}

impl Default for TuiRuntimeOptions {
    fn default() -> Self {
        Self {
            mouse_capture: false,
            bracketed_paste: true,
            synchronized_output: false,
            debounce_ms: DEFAULT_RESIZE_DEBOUNCE_MS,
            max_poll_ms: DEFAULT_MAX_POLL_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerConfig {
    pub mode: TuiMode,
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
    NotATerminal,
}

impl fmt::Display for TuiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ipc(error) => write!(formatter, "IPC error: {error}"),
            Self::Io(error) => write!(formatter, "terminal I/O error: {error}"),
            Self::NotATerminal => formatter.write_str("an interactive terminal (TTY) is required"),
        }
    }
}

impl Error for TuiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Ipc(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::NotATerminal => None,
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

#[derive(Debug, Clone, PartialEq)]
pub enum TuiIntent {
    None,
    Redraw,
    Quit,
    SubmitPrompt(String),
    ResolveApproval { request_id: Value, approved: bool },
}

#[derive(Debug)]
pub struct TuiController {
    mode: TuiMode,
    bridge: IpcStateBridge,
    scheduler: AnimScheduler,
    transcript: TranscriptBuffer,
    input: InputBar,
    color_tier: ColorTier,
    force_compact: bool,
    resize: ResizeDebouncer,
    pending_approval: Option<ApprovalPrompt>,
    dirty: bool,
    max_poll_ms: u64,
    viewport: Option<(u16, u16)>,
}

impl TuiController {
    pub fn new(config: ControllerConfig) -> Self {
        Self {
            mode: config.mode,
            bridge: IpcStateBridge::with_completion_duration_ms(config.completion_duration_ms),
            scheduler: AnimScheduler::new(config.reduced_motion),
            transcript: TranscriptBuffer::default(),
            input: InputBar::new(),
            color_tier: config.color_tier,
            force_compact: config.force_compact,
            resize: ResizeDebouncer::new(config.debounce_ms),
            pending_approval: None,
            dirty: true,
            max_poll_ms: config.max_poll_ms.max(1),
            viewport: None,
        }
    }

    pub fn for_session(
        mode: TuiMode,
        session: &TuiSessionConfig,
        options: &TuiRuntimeOptions,
    ) -> Self {
        let color_tier = detect_color_tier(session.color_mode);
        Self::new(ControllerConfig {
            mode,
            completion_duration_ms: session.completion_duration_ms,
            color_tier,
            force_compact: session.force_compact,
            reduced_motion: session.reduced_motion,
            debounce_ms: options.debounce_ms,
            max_poll_ms: options.max_poll_ms,
        })
    }

    pub const fn mode(&self) -> TuiMode {
        self.mode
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

    pub fn transcript(&self) -> &TranscriptBuffer {
        &self.transcript
    }

    pub fn input(&self) -> &InputBar {
        &self.input
    }

    pub fn pending_approval(&self) -> Option<&ApprovalPrompt> {
        self.pending_approval.as_ref()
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

    pub fn push_transcript_line(&mut self, line: &str) {
        self.transcript.push_line(line);
        self.dirty = true;
    }

    pub fn push_transcript_delta(&mut self, stream: &str, text: &str) {
        self.transcript.push_delta(stream, text);
        self.dirty = true;
    }

    pub fn scroll_transcript_up(&mut self, lines: usize) -> bool {
        let before = self.transcript.scroll_offset();
        self.transcript.scroll_up(lines);
        let changed = self.transcript.scroll_offset() != before;
        if changed {
            self.dirty = true;
        }
        changed
    }

    pub fn scroll_transcript_down(&mut self, lines: usize) -> bool {
        let before = self.transcript.scroll_offset();
        self.transcript.scroll_down(lines);
        let changed = self.transcript.scroll_offset() != before;
        if changed {
            self.dirty = true;
        }
        changed
    }

    pub fn set_pending_approval(&mut self, approval: ApprovalPrompt) {
        self.pending_approval = Some(approval);
        self.dirty = true;
    }

    pub fn clear_pending_approval(&mut self) -> Option<ApprovalPrompt> {
        let approval = self.pending_approval.take();
        if approval.is_some() {
            self.dirty = true;
        }
        approval
    }

    pub fn handle_mouse(&mut self, kind: MouseEventKind) -> bool {
        match kind {
            MouseEventKind::ScrollUp => self.scroll_transcript_up(3),
            MouseEventKind::ScrollDown => self.scroll_transcript_down(3),
            _ => false,
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> TuiIntent {
        if self.mode != TuiMode::Run || self.pending_approval.is_some() {
            return TuiIntent::None;
        }
        if self.input.insert_paste(text) {
            self.dirty = true;
            TuiIntent::Redraw
        } else {
            TuiIntent::None
        }
    }

    pub fn handle_key_event(&mut self, key: KeyEvent) -> TuiIntent {
        if key.kind == KeyEventKind::Release {
            return TuiIntent::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            return TuiIntent::Quit;
        }

        match self.mode {
            TuiMode::Watch => match key.code {
                KeyCode::Char('q' | 'Q') | KeyCode::Esc => TuiIntent::Quit,
                _ => TuiIntent::None,
            },
            TuiMode::Run => self.handle_run_key(key, ctrl, alt),
        }
    }

    fn handle_run_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) -> TuiIntent {
        if ctrl && matches!(key.code, KeyCode::Char('q' | 'Q')) {
            return TuiIntent::Quit;
        }

        if self.pending_approval.is_some() {
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    if let Some(approval) = self.pending_approval.take() {
                        self.dirty = true;
                        return TuiIntent::ResolveApproval {
                            request_id: approval.request_id,
                            approved: true,
                        };
                    }
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    if let Some(approval) = self.pending_approval.take() {
                        self.dirty = true;
                        return TuiIntent::ResolveApproval {
                            request_id: approval.request_id,
                            approved: false,
                        };
                    }
                }
                _ => {}
            }
            return TuiIntent::None;
        }

        if ctrl && matches!(key.code, KeyCode::Home) {
            self.transcript.scroll_to_top();
            self.dirty = true;
            return TuiIntent::Redraw;
        }
        if ctrl && matches!(key.code, KeyCode::End) {
            self.transcript.scroll_to_bottom();
            self.dirty = true;
            return TuiIntent::Redraw;
        }

        match key.code {
            KeyCode::Esc => {
                if self.input.clear() {
                    self.dirty = true;
                    TuiIntent::Redraw
                } else {
                    TuiIntent::Quit
                }
            }
            KeyCode::Enter => match self.input.take_input() {
                Some(prompt) => {
                    self.dirty = true;
                    TuiIntent::SubmitPrompt(prompt)
                }
                None => TuiIntent::None,
            },
            KeyCode::PageUp => {
                if self.scroll_transcript_up(10) {
                    TuiIntent::Redraw
                } else {
                    TuiIntent::None
                }
            }
            KeyCode::PageDown => {
                if self.scroll_transcript_down(10) {
                    TuiIntent::Redraw
                } else {
                    TuiIntent::None
                }
            }
            KeyCode::Up => {
                if self.input.history_prev() {
                    self.dirty = true;
                    TuiIntent::Redraw
                } else {
                    TuiIntent::None
                }
            }
            KeyCode::Down => {
                if self.input.history_next() {
                    self.dirty = true;
                    TuiIntent::Redraw
                } else {
                    TuiIntent::None
                }
            }
            KeyCode::Left => {
                let changed = self.input.move_left();
                self.redraw_if(changed)
            }
            KeyCode::Right => {
                let changed = self.input.move_right();
                self.redraw_if(changed)
            }
            KeyCode::Home => {
                let changed = self.input.move_home();
                self.redraw_if(changed)
            }
            KeyCode::End => {
                let changed = self.input.move_end();
                self.redraw_if(changed)
            }
            KeyCode::Backspace => {
                let changed = self.input.backspace();
                self.redraw_if(changed)
            }
            KeyCode::Delete => {
                let changed = self.input.delete();
                self.redraw_if(changed)
            }
            KeyCode::Char(character) if !ctrl && !alt => {
                let changed = self.input.insert_char(character);
                self.redraw_if(changed)
            }
            _ => TuiIntent::None,
        }
    }

    fn redraw_if(&mut self, changed: bool) -> TuiIntent {
        if changed {
            self.dirty = true;
            TuiIntent::Redraw
        } else {
            TuiIntent::None
        }
    }

    pub fn layout(&self, area: Rect) -> LayoutRects {
        solve(area, self.force_compact, self.mode == TuiMode::Run)
    }

    pub fn watch_layout(&self, area: Rect) -> WatchLayout {
        solve_watch(area, self.force_compact)
    }

    pub fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        match self.mode {
            TuiMode::Watch => {
                let layout = self.watch_layout(area);
                self.render_mascot(frame, layout.mascot, layout.tier);
            }
            TuiMode::Run => {
                let layout = self.layout(area);
                render_transcript(frame, layout.transcript, &self.transcript);
                self.render_mascot(frame, layout.mascot, layout.tier);
                render_input_bar(
                    frame,
                    layout.input,
                    &self.input,
                    self.pending_approval.as_ref(),
                    self.color_tier,
                );
            }
        }
    }

    fn render_mascot(&self, frame: &mut ratatui::Frame<'_>, area: Rect, tier: SpriteTier) {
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

fn render_transcript(frame: &mut ratatui::Frame<'_>, area: Rect, transcript: &TranscriptBuffer) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = Style::default();
    let visible = transcript.visible_lines(area.height as usize);
    for (row, line) in visible.into_iter().enumerate() {
        let Ok(row) = u16::try_from(row) else {
            break;
        };
        let y = area.y.saturating_add(row);
        if y >= area.y.saturating_add(area.height) {
            break;
        }
        frame
            .buffer_mut()
            .set_stringn(area.x, y, line, area.width as usize, style);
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
        let controller = TuiController::for_session(TuiMode::Watch, &config, &options);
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
    process: CodexRpcProcess,
    controller: TuiController,
    clock: SystemClock,
    thread_id: Option<String>,
    next_request_id: u64,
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
        let mut command = Command::new("codex");
        command.arg("app-server");
        command.args(extra_args);
        Self::start_with_command(config, startup_cwd, command, options)
    }

    pub fn start_with_command(
        config: TuiSessionConfig,
        startup_cwd: Option<&Path>,
        mut command: Command,
        options: TuiRuntimeOptions,
    ) -> Result<Self, TuiError> {
        let mut bus_config = ipc_config_for_session(&config);
        bus_config = bus_config.with_agent(SessionAgent::Codex);
        let bus = IpcBus::start(bus_config)?;

        command.env("TERMIBBLE_SESSION", bus.session_id());
        command.env("TERMIBBLE_RUNTIME_DIR", bus.paths().sessions_root());
        let process = CodexRpcProcess::spawn(command).map_err(TuiError::Ipc)?;

        // Best-effort startup handshake. Test/fake children may exit immediately,
        // in which case a broken pipe here is harmless and surfaced via ChildExited.
        let _ = process.send_initialize(json!(1));
        let _ = process.send_initialized();
        let cwd_text = startup_cwd.map(|path| path.to_string_lossy().into_owned());
        let _ = process.send_thread_start(json!(2), cwd_text.as_deref());

        let controller = TuiController::for_session(TuiMode::Run, &config, &options);
        Ok(Self {
            bus,
            process,
            controller,
            clock: SystemClock::new(),
            thread_id: None,
            next_request_id: 3,
            child_exit_code: None,
            shutdown_done: false,
        })
    }

    pub fn bus(&self) -> &IpcBus {
        &self.bus
    }

    pub fn process(&self) -> &CodexRpcProcess {
        &self.process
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

    pub fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub const fn child_exit_code(&self) -> Option<i32> {
        self.child_exit_code
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    pub fn step_with_clock(&mut self, clock: &dyn Clock) -> bool {
        let mut changed = self.controller.apply_ipc_from_bus(&self.bus, clock);
        for event in self.process.drain() {
            changed |= self.controller.apply_event(&event, clock);
        }
        for ui_event in self.process.drain_ui() {
            match ui_event {
                CodexRpcUiEvent::TranscriptDelta { stream, text } => {
                    self.controller.push_transcript_delta(&stream, &text);
                    changed = true;
                }
                CodexRpcUiEvent::TranscriptLine(line) => {
                    self.controller.push_transcript_line(&line);
                    changed = true;
                }
                CodexRpcUiEvent::ApprovalRequest {
                    request_id,
                    method,
                    summary,
                } => {
                    self.controller
                        .push_transcript_line(&format!("[approval] {summary}"));
                    self.controller.set_pending_approval(ApprovalPrompt {
                        request_id,
                        method,
                        summary,
                    });
                    changed = true;
                }
                CodexRpcUiEvent::SessionIdChanged(session_id) => {
                    self.thread_id = Some(session_id);
                }
                CodexRpcUiEvent::ChildExited { code, success } => {
                    self.child_exit_code = Some(code.unwrap_or(if success { 0 } else { 1 }));
                    changed = true;
                }
            }
        }
        if self.child_exit_code.is_none() && !self.process.is_running() {
            self.child_exit_code = Some(self.process.exit_code().unwrap_or(1));
            changed = true;
        }
        changed |= self.controller.advance(clock);
        changed
    }

    pub fn step(&mut self) -> bool {
        // Avoid borrowing self.clock and self mutably at the same time.
        let clock = SystemClock::new();
        self.step_with_clock(&clock)
    }

    pub fn submit_prompt(&mut self, prompt: &str) -> Result<(), TuiError> {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Ok(());
        }
        let thread_id = self
            .thread_id
            .clone()
            .unwrap_or_else(|| self.process.session_id());
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.process
            .send_turn_start(Value::from(request_id), &thread_id, prompt)
            .map_err(TuiError::Ipc)?;
        self.controller.push_transcript_line(&format!("> {prompt}"));
        Ok(())
    }

    pub fn resolve_approval(&mut self, request_id: &Value, approved: bool) -> Result<(), TuiError> {
        let decision = if approved { "approved" } else { "denied" };
        self.process
            .respond(request_id.clone(), json!({ "decision": decision }))
            .map_err(TuiError::Ipc)
    }

    pub fn shutdown(&mut self) {
        if !self.shutdown_done {
            self.shutdown_done = true;
            self.process.shutdown();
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

fn draw_controller(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    controller: &TuiController,
    synchronized: bool,
) -> io::Result<()> {
    if synchronized {
        terminal.backend_mut().write_all(SYNC_BEGIN.as_bytes())?;
        terminal.backend_mut().flush()?;
    }
    let draw_result = terminal.draw(|frame| controller.render(frame)).map(|_| ());
    if synchronized {
        let _ = terminal.backend_mut().write_all(SYNC_END.as_bytes());
        let _ = terminal.backend_mut().flush();
    }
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

fn map_terminal_event(controller: &mut TuiController, event: Event, now_ms: u64) -> TuiIntent {
    match event {
        Event::Key(key) => controller.handle_key_event(key),
        Event::Resize(cols, rows) => {
            controller.on_resize(cols, rows, now_ms);
            TuiIntent::Redraw
        }
        Event::Paste(text) => controller.handle_paste(&text),
        Event::Mouse(mouse) => {
            if controller.handle_mouse(mouse.kind) {
                TuiIntent::Redraw
            } else {
                TuiIntent::None
            }
        }
        _ => TuiIntent::None,
    }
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
                draw_controller(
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
                let now_ms = runtime.now_ms();
                if map_terminal_event(runtime.controller_mut(), event, now_ms) == TuiIntent::Quit {
                    quit = true;
                    break;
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
    runtime
        .controller_mut()
        .reset_viewport(initial.width, initial.height);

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
                draw_controller(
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
                let now_ms = runtime.now_ms();
                let intent = map_terminal_event(runtime.controller_mut(), event, now_ms);
                match intent {
                    TuiIntent::Quit => {
                        quit = true;
                        break;
                    }
                    TuiIntent::SubmitPrompt(prompt) => {
                        if let Err(error) = runtime.submit_prompt(&prompt) {
                            runtime
                                .controller_mut()
                                .push_transcript_line(&format!("[error] {error}"));
                        }
                    }
                    TuiIntent::ResolveApproval {
                        request_id,
                        approved,
                    } => {
                        if let Err(error) = runtime.resolve_approval(&request_id, approved) {
                            runtime
                                .controller_mut()
                                .push_transcript_line(&format!("[error] {error}"));
                        }
                    }
                    TuiIntent::Redraw | TuiIntent::None => {}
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
