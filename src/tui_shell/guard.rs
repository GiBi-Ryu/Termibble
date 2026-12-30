use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};

pub const SHOW_CURSOR: &str = "\x1b[?25h";
pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const RESET_SCROLL_MARGINS: &str = "\x1b[r";
pub const RESET_SGR: &str = "\x1b[0m";
pub const DISABLE_MOUSE_CAPTURE: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l";
pub const ENABLE_MOUSE_CAPTURE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
pub const DISABLE_BRACKETED_PASTE: &str = "\x1b[?2004l";
pub const ENABLE_BRACKETED_PASTE: &str = "\x1b[?2004h";
pub const DISABLE_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";
pub const SYNC_BEGIN: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";
pub const ENTER_ALTERNATE_SCREEN: &str = "\x1b[?1049h";
pub const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalMode {
    pub alternate_screen: bool,
    pub raw_mode: bool,
    pub cursor_hidden: bool,
    pub mouse_capture: bool,
    pub bracketed_paste: bool,
    pub synchronized_output: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalOptions {
    pub mouse_capture: bool,
    pub bracketed_paste: bool,
    pub synchronized_output: bool,
}

static ACTIVE_MODE: Mutex<Option<TerminalMode>> = Mutex::new(None);
static GRAPHICS_CLEANUP: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static SIGNAL_REQUESTED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

pub fn stdout_is_terminal() -> bool {
    io::stdout().is_terminal()
}

/// Register the graphics-protocol teardown sequence for the current mascot
/// placement. `restore_active_terminal` writes it before leaving the alternate
/// screen, including from the panic hook.
pub fn set_graphics_cleanup(sequence: Vec<u8>) {
    if let Ok(mut cleanup) = GRAPHICS_CLEANUP.lock() {
        *cleanup = sequence;
    }
}

pub fn take_graphics_cleanup() -> Vec<u8> {
    match GRAPHICS_CLEANUP.lock() {
        Ok(mut cleanup) => std::mem::take(&mut *cleanup),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    }
}

/// Builds the deterministic terminal restoration byte sequence in the PRD's
/// required order and clears the mode flags so a second call is a no-op.
///
/// Order: show cursor, reset scroll margins, reset SGR, disable mouse capture /
/// bracketed paste / DEC 2026 sync output, leave alternate screen. Raw mode is
/// disabled by the caller after writing and flushing this sequence.
pub fn restore_sequence(mode: &mut TerminalMode) -> Vec<u8> {
    if *mode == TerminalMode::default() {
        return Vec::new();
    }
    let mut output = Vec::new();
    if mode.cursor_hidden || mode.alternate_screen || mode.raw_mode {
        output.extend_from_slice(SHOW_CURSOR.as_bytes());
    }
    output.extend_from_slice(RESET_SCROLL_MARGINS.as_bytes());
    output.extend_from_slice(RESET_SGR.as_bytes());
    // Always disarm mouse capture and bracketed paste on teardown, even if the
    // tracked mode flag was already cleared, so a crash/signal/early return can
    // never leave the host terminal stuck in an alternate input mode.
    output.extend_from_slice(DISABLE_MOUSE_CAPTURE.as_bytes());
    output.extend_from_slice(DISABLE_BRACKETED_PASTE.as_bytes());
    if mode.synchronized_output {
        output.extend_from_slice(DISABLE_SYNCHRONIZED_OUTPUT.as_bytes());
    }
    if mode.alternate_screen {
        output.extend_from_slice(LEAVE_ALTERNATE_SCREEN.as_bytes());
    }
    mode.alternate_screen = false;
    mode.raw_mode = false;
    mode.cursor_hidden = false;
    mode.mouse_capture = false;
    mode.bracketed_paste = false;
    mode.synchronized_output = false;
    output
}

pub fn restore_sequence_bytes(mode: &mut TerminalMode) -> Vec<u8> {
    restore_sequence(mode)
}

pub struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    pub fn enter(options: TerminalOptions) -> io::Result<Self> {
        if !io::stdout().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "stdout is not an interactive terminal",
            ));
        }

        let mut active = ACTIVE_MODE
            .lock()
            .map_err(|_| io::Error::other("terminal state lock is poisoned"))?;
        if active.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a terminal guard is already active",
            ));
        }

        install_panic_hook_once();
        install_signal_handlers_once();
        SIGNAL_REQUESTED.store(false, Ordering::SeqCst);
        let _ = take_graphics_cleanup();

        let mut mode = TerminalMode {
            alternate_screen: true,
            raw_mode: true,
            cursor_hidden: true,
            mouse_capture: options.mouse_capture,
            bracketed_paste: options.bracketed_paste,
            synchronized_output: options.synchronized_output,
        };

        crossterm::terminal::enable_raw_mode()?;
        let mut enter_bytes = Vec::new();
        enter_bytes.extend_from_slice(ENTER_ALTERNATE_SCREEN.as_bytes());
        enter_bytes.extend_from_slice(HIDE_CURSOR.as_bytes());
        if options.mouse_capture {
            enter_bytes.extend_from_slice(ENABLE_MOUSE_CAPTURE.as_bytes());
        }
        if options.bracketed_paste {
            enter_bytes.extend_from_slice(ENABLE_BRACKETED_PASTE.as_bytes());
        }

        let write_result = (|| -> io::Result<()> {
            let mut stdout = io::stdout().lock();
            stdout.write_all(&enter_bytes)?;
            stdout.flush()
        })();
        if let Err(error) = write_result {
            let mut cleanup_mode = mode;
            let cleanup = restore_sequence(&mut cleanup_mode);
            let _ = io::stdout().write_all(&cleanup);
            let _ = io::stdout().flush();
            let _ = crossterm::terminal::disable_raw_mode();
            return Err(error);
        }

        mode.raw_mode = true;
        *active = Some(mode);
        Ok(Self { active: true })
    }

    pub fn restore(&mut self) {
        if self.active {
            self.active = false;
            restore_active_terminal();
        }
    }

    pub const fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

pub fn restore_active_terminal() {
    let mode = match ACTIVE_MODE.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    let graphics_cleanup = take_graphics_cleanup();
    let Some(mut mode) = mode else {
        if !graphics_cleanup.is_empty() {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(&graphics_cleanup);
            let _ = stdout.flush();
        }
        return;
    };
    let raw_mode = mode.raw_mode;
    let bytes = restore_sequence(&mut mode);
    {
        let mut stdout = io::stdout().lock();
        if !graphics_cleanup.is_empty() {
            let _ = stdout.write_all(&graphics_cleanup);
        }
        let _ = stdout.write_all(&bytes);
        let _ = stdout.flush();
    }
    if raw_mode {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn install_panic_hook_once() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_active_terminal();
            previous(info);
            let mut stderr = io::stderr().lock();
            let _ = stderr.flush();
        }));
    });
}

pub fn signal_requested() -> bool {
    SIGNAL_REQUESTED.load(Ordering::SeqCst)
}

pub fn take_signal_request() -> bool {
    SIGNAL_REQUESTED.swap(false, Ordering::SeqCst)
}

#[cfg(unix)]
fn install_signal_handlers_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        extern "C" fn handle_signal(_signal: i32) {
            SIGNAL_REQUESTED.store(true, Ordering::SeqCst);
        }
        unsafe extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        // SAFETY: the handler only performs an async-signal-safe atomic store.
        unsafe {
            let handler = handle_signal as usize;
            let _ = signal(1, handler); // SIGHUP
            let _ = signal(2, handler); // SIGINT
            let _ = signal(15, handler); // SIGTERM
        }
    });
}

#[cfg(windows)]
fn install_signal_handlers_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        unsafe extern "system" fn handle_ctrl(event: u32) -> i32 {
            match event {
                0 | 1 | 2 | 5 | 6 => {
                    SIGNAL_REQUESTED.store(true, Ordering::SeqCst);
                    1
                }
                _ => 0,
            }
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        // SAFETY: handler is valid for the process lifetime and only stores an atomic.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(handle_ctrl), 1);
        }
    });
}

#[cfg(not(any(unix, windows)))]
fn install_signal_handlers_once() {}
