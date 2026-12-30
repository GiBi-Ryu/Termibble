use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::tui_shell::TuiError;

pub const BRACKETED_PASTE_BEGIN: &[u8] = b"\x1b[200~";
pub const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";
pub const DEFAULT_CODEX_PROGRAM: &str = "codex";
pub const DEFAULT_WINDOWS_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
/// Bounded, in-memory VT100 scrollback kept by the PTY renderer.
pub const DEFAULT_VT_SCROLLBACK_LINES: usize = 5_000;
/// Lines moved per mouse-wheel notch when scrolling local scrollback.
pub const MOUSE_WHEEL_SCROLL_LINES: usize = 3;
const MAX_INPUT_TRACE_BYTES: usize = 8_192;

#[derive(Debug, Default)]
pub struct PtyCallbacks {
    responses: Vec<u8>,
    focus_reporting: bool,
}

impl PtyCallbacks {
    pub const fn focus_reporting(&self) -> bool {
        self.focus_reporting
    }
}

impl vt100::Callbacks for PtyCallbacks {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        intermediate: Option<u8>,
        _intermediate2: Option<u8>,
        params: &[&[u16]],
        final_char: char,
    ) {
        let first_param = params
            .first()
            .and_then(|values| values.first())
            .copied()
            .unwrap_or(0);
        match final_char {
            // Device Status Report: ConPTY/cmd and other CLIs block until the
            // host terminal answers cursor-position queries.
            'n' => match first_param {
                6 => {
                    let (row, col) = screen.cursor_position();
                    let reply =
                        format!("\x1b[{};{}R", row.saturating_add(1), col.saturating_add(1));
                    self.responses.extend_from_slice(reply.as_bytes());
                }
                5 => self.responses.extend_from_slice(b"\x1b[0n"),
                _ => {}
            },
            // Primary / secondary Device Attributes.
            'c' => {
                if intermediate == Some(b'>') {
                    self.responses.extend_from_slice(b"\x1b[>0;10;1c");
                } else {
                    self.responses.extend_from_slice(b"\x1b[?62;1;6c");
                }
            }
            // Window size report in characters.
            't' if first_param == 18 => {
                let (rows, cols) = screen.size();
                let reply = format!("\x1b[8;{};{}t", rows.get(), cols.get());
                self.responses.extend_from_slice(reply.as_bytes());
            }
            // Focus reporting (DECSET/DECRST ?1004).
            'h' if intermediate == Some(b'?') && first_param == 1004 => {
                self.focus_reporting = true;
            }
            'l' if intermediate == Some(b'?') && first_param == 1004 => {
                self.focus_reporting = false;
            }
            _ => {}
        }
    }
}

/// Cross-platform PTY session hosting an interactive CLI.
pub struct PtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Option<Box<dyn Write + Send>>,
    parser: vt100::Parser<PtyCallbacks>,
    reader_rx: Receiver<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
    exit_status: Option<portable_pty::ExitStatus>,
    input_trace: VecDeque<u8>,
    cols: u16,
    rows: u16,
}

impl PtySession {
    pub fn spawn(command: CommandBuilder, cols: u16, rows: u16) -> Result<Self, TuiError> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| TuiError::Pty(format!("failed to open PTY: {error}")))?;

        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| TuiError::Pty(format!("failed to spawn PTY child: {error}")))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| TuiError::Pty(format!("failed to clone PTY reader: {error}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| TuiError::Pty(format!("failed to take PTY writer: {error}")))?;
        let master = pair.master;

        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("termibble-pty-reader".to_owned())
            .spawn(move || {
                let mut buffer = [0_u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            if sender.send(buffer[..count].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|error| {
                TuiError::Pty(format!("failed to start PTY reader thread: {error}"))
            })?;

        Ok(Self {
            master,
            writer: Some(writer),
            parser: vt100::Parser::new_with_callbacks(
                NonZeroU16::new(rows).expect("rows clamped above zero"),
                NonZeroU16::new(cols).expect("cols clamped above zero"),
                DEFAULT_VT_SCROLLBACK_LINES,
                PtyCallbacks::default(),
            ),
            reader_rx: receiver,
            child,
            exit_status: None,
            input_trace: VecDeque::new(),
            cols,
            rows,
        })
    }

    /// Drain pending PTY output into the VT100 screen. Returns true when the
    /// screen was updated.
    pub fn drain_output(&mut self) -> bool {
        let mut changed = false;
        for _ in 0..64 {
            match self.reader_rx.try_recv() {
                Ok(chunk) => {
                    if !chunk.is_empty() {
                        self.parser.process(&chunk);
                        changed = true;
                    }
                }
                Err(_) => break,
            }
        }
        let replies = std::mem::take(&mut self.parser.callbacks_mut().responses);
        if !replies.is_empty()
            && let Some(writer) = self.writer.as_mut()
        {
            let _ = writer.write_all(&replies);
            let _ = writer.flush();
        }
        changed
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub fn screen_mut(&mut self) -> &mut vt100::Screen {
        self.parser.screen_mut()
    }

    pub fn focus_reporting(&self) -> bool {
        self.parser.callbacks().focus_reporting()
    }

    pub fn scrollback(&self) -> usize {
        self.parser.screen().scrollback()
    }

    pub fn scrollback_len(&self) -> usize {
        self.parser.screen().scrollback_len()
    }

    pub fn set_scrollback(&mut self, rows: usize) {
        self.parser.screen_mut().set_scrollback(rows);
    }

    /// Move the local VT100 scrollback offset by `delta` lines, clamping to
    /// the available history. Returns true when the offset changed.
    pub fn scroll_by(&mut self, delta: isize) -> bool {
        let current = self.parser.screen().scrollback();
        let len = self.parser.screen().scrollback_len();
        let next = if delta >= 0 {
            current.saturating_add(delta as usize).min(len)
        } else {
            current.saturating_sub(delta.unsigned_abs())
        };
        if next == current {
            return false;
        }
        self.parser.screen_mut().set_scrollback(next);
        true
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TuiError> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.cols == cols && self.rows == rows {
            return Ok(());
        }
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| TuiError::Pty(format!("failed to resize PTY: {error}")))?;
        let rows_nonzero = NonZeroU16::new(rows).expect("rows clamped above zero");
        let cols_nonzero = NonZeroU16::new(cols).expect("cols clamped above zero");
        self.parser.set_size(rows_nonzero, cols_nonzero);
        self.cols = cols;
        self.rows = rows;
        Ok(())
    }

    pub fn write_input(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        writer.write_all(bytes)?;
        writer.flush()?;
        self.record_input(bytes);
        Ok(())
    }

    fn record_input(&mut self, bytes: &[u8]) {
        self.input_trace.extend(bytes.iter().copied());
        while self.input_trace.len() > MAX_INPUT_TRACE_BYTES {
            self.input_trace.pop_front();
        }
    }

    /// Bounded trace of user input written to the PTY (keyboard, paste, mouse).
    /// Primarily used by deterministic integration tests.
    pub fn take_input_trace(&mut self) -> Vec<u8> {
        self.input_trace.drain(..).collect()
    }

    pub fn try_wait(&mut self) -> Option<portable_pty::ExitStatus> {
        if let Some(status) = &self.exit_status {
            return Some(status.clone());
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.exit_status = Some(status.clone());
                // Release the master write handle as soon as the child exits
                // so the reader thread sees EOF and cannot linger on ConPTY.
                self.writer = None;
                Some(status)
            }
            Ok(None) => None,
            Err(_) => {
                let status = portable_pty::ExitStatus::with_exit_code(1);
                self.exit_status = Some(status.clone());
                self.writer = None;
                Some(status)
            }
        }
    }

    pub fn kill(&mut self) {
        if self.exit_status.is_none() {
            let _ = self.child.kill();
        }
        self.writer = None;
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Render a `vt100::Screen` into a ratatui buffer area, preserving colors,
/// modifiers, wide Unicode cells, and explicit blanks with background colors.
pub fn render_vt_screen(screen: &vt100::Screen, area: Rect, buffer: &mut Buffer) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (screen_rows, screen_cols) = {
        let (rows, cols) = screen.size();
        (rows.get(), cols.get())
    };
    let rows = area.height.min(screen_rows);
    let cols = area.width.min(screen_cols);

    for row in 0..rows {
        let mut col = 0;
        while col < cols {
            let Some(cell) = screen.cell(row, col) else {
                col += 1;
                continue;
            };
            if cell.is_wide_continuation() {
                col += 1;
                continue;
            }
            let x = area.x.saturating_add(col);
            let y = area.y.saturating_add(row);
            let style = convert_style(cell);
            if cell.is_wide() {
                let contents = if cell.contents().is_empty() {
                    " "
                } else {
                    cell.contents()
                };
                if col.saturating_add(1) < cols {
                    buffer.set_stringn(x, y, contents, 2, style);
                } else {
                    buffer[Position::new(x, y)].set_symbol(" ").set_style(style);
                }
                col = col.saturating_add(2);
            } else {
                let contents = cell.contents();
                let symbol = if contents.is_empty() { " " } else { contents };
                buffer[Position::new(x, y)]
                    .set_symbol(symbol)
                    .set_style(style);
                col += 1;
            }
        }
    }
}

pub fn cursor_position_in(screen: &vt100::Screen, area: Rect) -> Option<(u16, u16)> {
    if screen.hide_cursor() || screen.scrollback() > 0 || area.width == 0 || area.height == 0 {
        return None;
    }
    let (row, col) = screen.cursor_position();
    if col < area.width && row < area.height {
        Some((area.x.saturating_add(col), area.y.saturating_add(row)))
    } else {
        None
    }
}

fn convert_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default()
        .fg(convert_color(cell.fgcolor()))
        .bg(convert_color(cell.bgcolor()));
    let mut modifiers = Modifier::empty();
    if cell.bold() {
        modifiers |= Modifier::BOLD;
    }
    if cell.dim() {
        modifiers |= Modifier::DIM;
    }
    if cell.italic() {
        modifiers |= Modifier::ITALIC;
    }
    if cell.underline() {
        modifiers |= Modifier::UNDERLINED;
    }
    if cell.inverse() {
        modifiers |= Modifier::REVERSED;
    }
    if !modifiers.is_empty() {
        style = style.add_modifier(modifiers);
    }
    style
}

fn convert_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
    }
}

/// Encode a crossterm key event into the byte sequence expected by an
/// interactive xterm/ConPTY child. `KeyEventKind::Release` is ignored so
/// Windows press/repeat/release sequences never double-type.
pub fn encode_key_event(key: &KeyEvent) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let modifiers = key.modifiers;
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    let shift = modifiers.contains(KeyModifiers::SHIFT);

    match key.code {
        KeyCode::Char(character) => {
            let mut bytes = Vec::with_capacity(5);
            if ctrl && let Some(control) = control_byte(character) {
                if alt {
                    bytes.push(0x1b);
                }
                bytes.push(control);
                return Some(bytes);
            }
            if alt {
                bytes.push(0x1b);
            }
            let mut encoded = [0_u8; 4];
            bytes.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
            Some(bytes)
        }
        KeyCode::Enter => {
            let mut bytes = Vec::with_capacity(2);
            if alt {
                bytes.push(0x1b);
                bytes.push(b'\r');
            } else if shift {
                bytes.push(b'\n');
            } else {
                bytes.push(b'\r');
            }
            Some(bytes)
        }
        KeyCode::Tab => {
            if shift {
                Some(b"\x1b[Z".to_vec())
            } else {
                Some(b"\t".to_vec())
            }
        }
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => {
            let mut bytes = Vec::with_capacity(2);
            if alt {
                bytes.push(0x1b);
            }
            bytes.push(if ctrl { 0x08 } else { 0x7f });
            Some(bytes)
        }
        KeyCode::Esc => Some(if alt {
            b"\x1b\x1b".to_vec()
        } else {
            b"\x1b".to_vec()
        }),
        KeyCode::Up => Some(csi_final(b'A', modifiers)),
        KeyCode::Down => Some(csi_final(b'B', modifiers)),
        KeyCode::Right => Some(csi_final(b'C', modifiers)),
        KeyCode::Left => Some(csi_final(b'D', modifiers)),
        KeyCode::Home => Some(csi_final(b'H', modifiers)),
        KeyCode::End => Some(csi_final(b'F', modifiers)),
        KeyCode::PageUp => Some(csi_tilde(5, modifiers)),
        KeyCode::PageDown => Some(csi_tilde(6, modifiers)),
        KeyCode::Insert => Some(csi_tilde(2, modifiers)),
        KeyCode::Delete => Some(csi_tilde(3, modifiers)),
        KeyCode::F(number) => Some(encode_function_key(number, modifiers)),
        KeyCode::Null => Some(vec![0x00]),
        _ => None,
    }
}

pub fn encode_paste(text: &str) -> Vec<u8> {
    encode_paste_for(text, true)
}

/// Encode pasted text, wrapping it in bracketed-paste markers only when the
/// child application has enabled bracketed paste mode (`CSI ? 2004 h`).
pub fn encode_paste_for(text: &str, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text.as_bytes().to_vec();
    }
    let mut bytes =
        Vec::with_capacity(BRACKETED_PASTE_BEGIN.len() + text.len() + BRACKETED_PASTE_END.len());
    bytes.extend_from_slice(BRACKETED_PASTE_BEGIN);
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(BRACKETED_PASTE_END);
    bytes
}

/// Encode a mouse event for the PTY child using its requested protocol mode
/// and encoding. Coordinates in `mouse` are terminal-relative; `pty_origin`
/// is the top-left cell of `pty_rect` within the outer terminal.
pub fn encode_mouse_event(
    mouse: &MouseEvent,
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
    pty_origin: (u16, u16),
) -> Option<Vec<u8>> {
    if mode == MouseProtocolMode::None {
        return None;
    }
    if mouse.column < pty_origin.0 || mouse.row < pty_origin.1 {
        return None;
    }
    let col = mouse.column - pty_origin.0 + 1;
    let row = mouse.row - pty_origin.1 + 1;

    let (button_code, release) = match mouse.kind {
        MouseEventKind::Down(button) => (button_number(button), false),
        MouseEventKind::Up(button) => (button_number(button), true),
        MouseEventKind::Drag(button) => (32 + button_number(button), false),
        MouseEventKind::Moved => {
            if mode != MouseProtocolMode::AnyMotion {
                return None;
            }
            (35, false)
        }
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
    };

    let modifier_bits = mouse_modifier_bits(mouse.modifiers);
    let code = button_code + modifier_bits;

    match encoding {
        MouseProtocolEncoding::Sgr => {
            let final_char = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{code};{col};{row}{final_char}").into_bytes())
        }
        MouseProtocolEncoding::Default | MouseProtocolEncoding::Utf8 => {
            let legacy_code = if release { 3 + modifier_bits } else { code };
            let mut bytes = vec![0x1b, b'[', b'M'];
            let code_point = u32::from(32 + legacy_code);
            match encoding {
                MouseProtocolEncoding::Default => {
                    bytes.push(u8::try_from(code_point).unwrap_or(u8::MAX));
                    bytes.push(
                        u8::try_from(u32::from(32_u16.saturating_add(col))).unwrap_or(u8::MAX),
                    );
                    bytes.push(
                        u8::try_from(u32::from(32_u16.saturating_add(row))).unwrap_or(u8::MAX),
                    );
                }
                MouseProtocolEncoding::Utf8 => {
                    for value in [
                        code_point,
                        u32::from(32_u16.saturating_add(col)),
                        u32::from(32_u16.saturating_add(row)),
                    ] {
                        let character = char::from_u32(value).unwrap_or('\u{fffd}');
                        let mut encoded = [0_u8; 4];
                        bytes.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
                    }
                }
                MouseProtocolEncoding::Sgr => unreachable!(),
            }
            Some(bytes)
        }
    }
}

fn button_number(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

fn mouse_modifier_bits(modifiers: KeyModifiers) -> u16 {
    let mut bits = 0_u16;
    if modifiers.contains(KeyModifiers::SHIFT) {
        bits += 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        bits += 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        bits += 16;
    }
    bits
}

/// Emergency detach hotkey that never collides with normal Codex shortcuts.
pub fn is_detach_hotkey(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('q' | 'Q'))
}

fn control_byte(character: char) -> Option<u8> {
    match character {
        'a'..='z' => Some((character as u8) - b'a' + 1),
        'A'..='Z' => Some((character as u8) - b'A' + 1),
        '@' | ' ' | '2' => Some(0x00),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

fn modifier_parameter(modifiers: KeyModifiers) -> u8 {
    let mut value = 1_u8;
    if modifiers.contains(KeyModifiers::SHIFT) {
        value += 1;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        value += 2;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        value += 4;
    }
    value
}

fn csi_final(final_byte: u8, modifiers: KeyModifiers) -> Vec<u8> {
    let parameter = modifier_parameter(modifiers);
    if parameter == 1 {
        vec![0x1b, b'[', final_byte]
    } else {
        format!("\x1b[1;{parameter}{}", final_byte as char).into_bytes()
    }
}

fn csi_tilde(code: u16, modifiers: KeyModifiers) -> Vec<u8> {
    let parameter = modifier_parameter(modifiers);
    if parameter == 1 {
        format!("\x1b[{code}~").into_bytes()
    } else {
        format!("\x1b[{code};{parameter}~").into_bytes()
    }
}

fn encode_function_key(number: u8, modifiers: KeyModifiers) -> Vec<u8> {
    let parameter = modifier_parameter(modifiers);
    match number {
        1..=4 => {
            let final_byte = b'P' + (number - 1);
            if parameter == 1 {
                vec![0x1b, b'O', final_byte]
            } else {
                format!("\x1b[1;{parameter}{}", final_byte as char).into_bytes()
            }
        }
        5 => csi_tilde(15, modifiers),
        6 => csi_tilde(17, modifiers),
        7 => csi_tilde(18, modifiers),
        8 => csi_tilde(19, modifiers),
        9 => csi_tilde(20, modifiers),
        10 => csi_tilde(21, modifiers),
        11 => csi_tilde(23, modifiers),
        12 => csi_tilde(24, modifiers),
        _ => Vec::new(),
    }
}

/// Resolve an executable using PATH and, on Windows, PATHEXT (`.cmd`/`.exe`).
pub fn resolve_executable(name: &str) -> Option<PathBuf> {
    resolve_executable_with(
        name,
        std::env::var_os("PATH").as_deref(),
        std::env::var("PATHEXT").ok().as_deref(),
        cfg!(windows),
    )
}

pub fn resolve_executable_with(
    name: &str,
    path_env: Option<&OsStr>,
    pathext: Option<&str>,
    windows: bool,
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let name_path = Path::new(name);
    if name_path.components().count() > 1 || name_path.is_absolute() {
        return is_runnable_file(name_path, windows).then(|| name_path.to_path_buf());
    }
    let path_env = path_env?;
    for entry in split_path_env(path_env, windows) {
        let directory = if windows {
            let text = entry.to_string_lossy();
            let trimmed = text.trim().trim_matches('"');
            if trimmed.is_empty() {
                continue;
            }
            PathBuf::from(trimmed)
        } else {
            if entry.as_os_str().is_empty() {
                continue;
            }
            entry
        };
        if windows {
            let direct = directory.join(name);
            if is_runnable_file(&direct, true) {
                return Some(direct);
            }
            let extensions = pathext.unwrap_or(DEFAULT_WINDOWS_PATHEXT);
            for extension in extensions.split(';') {
                let extension = extension.trim().trim_start_matches('.');
                if extension.is_empty() {
                    continue;
                }
                let candidate = directory.join(format!("{name}.{extension}"));
                if is_runnable_file(&candidate, true) {
                    return Some(candidate);
                }
            }
        } else {
            let candidate = directory.join(name);
            if is_runnable_file(&candidate, false) {
                return Some(candidate);
            }
        }
    }
    None
}

fn split_path_env(path_env: &OsStr, windows: bool) -> Vec<PathBuf> {
    if windows {
        path_env
            .to_string_lossy()
            .split(';')
            .map(PathBuf::from)
            .collect()
    } else {
        std::env::split_paths(path_env).collect()
    }
}

fn is_runnable_file(path: &Path, windows: bool) -> bool {
    if !path.is_file() {
        return false;
    }
    if windows {
        return true;
    }
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

/// Build a `CommandBuilder` for the real interactive Codex CLI. On Windows,
/// `.cmd`/`.bat` shims are launched through `cmd.exe /D /C` because
/// CreateProcessW cannot execute batch scripts directly.
pub fn build_codex_command(
    extra_args: &[String],
    cwd: Option<&Path>,
) -> Result<CommandBuilder, TuiError> {
    let resolved = resolve_executable(DEFAULT_CODEX_PROGRAM).ok_or_else(|| {
        TuiError::Pty(
            "codex executable not found on PATH (install OpenAI Codex CLI or add it to PATH)"
                .to_owned(),
        )
    })?;
    let mut builder = command_builder_for_resolved(&resolved, extra_args);
    if let Some(cwd) = cwd {
        builder.cwd(cwd);
    }
    if builder.get_env("TERM").is_none() {
        builder.env("TERM", "xterm-256color");
    }
    Ok(builder)
}

pub fn command_builder_for_resolved(resolved: &Path, extra_args: &[String]) -> CommandBuilder {
    #[cfg(windows)]
    {
        let extension = resolved
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if extension == "cmd" || extension == "bat" {
            let comspec =
                std::env::var_os("ComSpec").unwrap_or_else(|| std::ffi::OsString::from("cmd.exe"));
            let mut builder = CommandBuilder::new(comspec);
            builder.arg("/D");
            builder.arg("/C");
            builder.arg(resolved.as_os_str());
            for argument in extra_args {
                builder.arg(argument);
            }
            return builder;
        }
    }
    let mut builder = CommandBuilder::new(resolved.as_os_str());
    for argument in extra_args {
        builder.arg(argument);
    }
    builder
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers,
        }
    }

    #[test]
    fn encode_mouse_event_matches_sgr_and_legacy_protocols() {
        let origin = (3, 16);
        let down = mouse(
            MouseEventKind::Down(MouseButton::Left),
            7,
            18,
            KeyModifiers::NONE,
        );
        assert_eq!(
            encode_mouse_event(
                &down,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        assert_eq!(
            encode_mouse_event(
                &mouse(
                    MouseEventKind::Up(MouseButton::Left),
                    7,
                    18,
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                MouseProtocolMode::Press,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            Some(b"\x1b[<20;5;3m".to_vec())
        );
        assert_eq!(
            encode_mouse_event(
                &mouse(
                    MouseEventKind::Drag(MouseButton::Right),
                    7,
                    18,
                    KeyModifiers::ALT
                ),
                MouseProtocolMode::ButtonMotion,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            Some(b"\x1b[<42;5;3M".to_vec())
        );
        assert_eq!(
            encode_mouse_event(
                &mouse(MouseEventKind::ScrollDown, 7, 18, KeyModifiers::NONE),
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            Some(b"\x1b[<65;5;3M".to_vec())
        );

        // Moved requires AnyMotion.
        let moved = mouse(MouseEventKind::Moved, 7, 18, KeyModifiers::NONE);
        assert_eq!(
            encode_mouse_event(
                &moved,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            None
        );
        assert_eq!(
            encode_mouse_event(
                &moved,
                MouseProtocolMode::AnyMotion,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            Some(b"\x1b[<35;5;3M".to_vec())
        );

        assert_eq!(
            encode_mouse_event(
                &down,
                MouseProtocolMode::None,
                MouseProtocolEncoding::Sgr,
                origin
            ),
            None
        );

        // Legacy X10/default coordinates are 1-based + 32.
        let default_down = mouse(
            MouseEventKind::Down(MouseButton::Left),
            5,
            3,
            KeyModifiers::NONE,
        );
        assert_eq!(
            encode_mouse_event(
                &default_down,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Default,
                (0, 0)
            ),
            Some(vec![0x1b, b'[', b'M', 32, 38, 36])
        );
        assert_eq!(
            encode_mouse_event(
                &mouse(
                    MouseEventKind::Up(MouseButton::Left),
                    5,
                    3,
                    KeyModifiers::NONE
                ),
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Default,
                (0, 0)
            ),
            Some(vec![0x1b, b'[', b'M', 35, 38, 36])
        );
        assert_eq!(
            encode_mouse_event(
                &mouse(MouseEventKind::ScrollUp, 5, 3, KeyModifiers::NONE),
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Default,
                (0, 0)
            ),
            Some(vec![0x1b, b'[', b'M', 32 + 64, 38, 36])
        );

        // UTF-8 encoding emits multi-byte code points for coordinates > 95.
        let wide = mouse(
            MouseEventKind::Down(MouseButton::Left),
            200,
            1,
            KeyModifiers::NONE,
        );
        assert_eq!(
            encode_mouse_event(
                &wide,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Utf8,
                (0, 0)
            ),
            Some([0x1b, b'[', b'M', 32, 0xC3, 0xA9, 34].to_vec())
        );
    }

    #[test]
    fn paste_encoding_is_gated_by_bracketed_paste_mode() {
        assert_eq!(encode_paste_for("hello", false), b"hello".to_vec());
        assert_eq!(
            encode_paste_for("hello", true),
            b"\x1b[200~hello\x1b[201~".to_vec()
        );
    }

    #[test]
    fn callbacks_preserve_conpty_queries_and_track_focus_reporting() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(4).unwrap(),
            NonZeroU16::new(10).unwrap(),
            DEFAULT_VT_SCROLLBACK_LINES,
            PtyCallbacks::default(),
        );
        parser.process(b"\x1b[6n\x1b[c\x1b[>c\x1b[?1004h");
        let responses = std::mem::take(&mut parser.callbacks_mut().responses);
        assert_eq!(responses, b"\x1b[1;1R\x1b[?62;1;6c\x1b[>0;10;1c".to_vec());
        assert!(parser.callbacks().focus_reporting());
        parser.process(b"\x1b[?1004l");
        assert!(!parser.callbacks().focus_reporting());
    }
}
