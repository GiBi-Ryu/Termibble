use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::cli::{ColorMode, RendererMode};
use crate::core_state::{AgentSource, EventKind, NormalizedEvent, PetState};
use crate::install;
use crate::ipc_bus::protocol::validate_session_id;
use crate::ipc_bus::session::{
    SessionDescriptor, default_sessions_root, is_process_alive, load_descriptor_from_dir,
    normalize_root, read_latest_pointer,
};
use crate::ipc_bus::{EmitOutcome, IpcBus, IpcBusConfig, IpcClient, Transport, TransportMode};
use crate::sprite_engine::capability::{
    ColorTier, GraphicsProtocol, HostPlatform, TerminalEnv, detect_capabilities_with_env,
    detect_graphics_protocol_with_env,
};
use crate::sprite_engine::{
    PixelToken, SpriteTier, compact_grid, frame, frame_count, minimal_badge, native_grid,
    select_tier, standard_grid,
};

pub const DOCTOR_REPORT_VERSION: u8 = 1;
const MAX_HOOK_CONFIG_BYTES: u64 = 256 * 1024;
const HOOK_MARKER: &[u8] = b"termibble";
static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    pub id: String,
    pub status: CheckStatus,
    pub message: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DoctorSummary {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub version: u8,
    pub ok: bool,
    pub summary: DoctorSummary,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub const fn exit_code(&self) -> i32 {
        if self.ok { 0 } else { 1 }
    }

    pub fn check(&self, id: &str) -> Option<&DoctorCheck> {
        self.checks.iter().find(|check| check.id == id)
    }
}

#[derive(Debug, Clone)]
pub struct DoctorEnvironment {
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub terminal_size: Option<(u16, u16)>,
    pub terminal_env: TerminalEnv,
    pub utf8_locale: Option<bool>,
    pub color_mode: ColorMode,
    pub renderer_mode: RendererMode,
    pub force_compact: bool,
    pub sessions_root: PathBuf,
    pub home_dir: Option<PathBuf>,
    pub project_dir: Option<PathBuf>,
    pub current_exe: Option<PathBuf>,
    pub install_dir: Option<PathBuf>,
    pub path_env: Option<String>,
    pub pathext: Option<String>,
    pub selftest_temp_root: Option<PathBuf>,
}

impl DoctorEnvironment {
    pub fn from_process(
        runtime_dir: Option<PathBuf>,
        color_mode: ColorMode,
        renderer_mode: RendererMode,
        force_compact: bool,
    ) -> Self {
        let stdin_is_tty = io::stdin().is_terminal();
        let stdout_is_tty = io::stdout().is_terminal();
        let sessions_root = runtime_dir
            .map(normalize_root)
            .unwrap_or_else(default_sessions_root);
        Self {
            stdin_is_tty,
            stdout_is_tty,
            terminal_size: process_terminal_size(stdout_is_tty),
            terminal_env: TerminalEnv::from_process(),
            utf8_locale: process_utf8_locale(),
            color_mode,
            renderer_mode,
            force_compact,
            sessions_root,
            home_dir: process_home_dir(),
            project_dir: env::current_dir().ok(),
            current_exe: env::current_exe().ok(),
            install_dir: install::default_install_dir().ok(),
            path_env: env_case_insensitive("PATH"),
            pathext: env_case_insensitive("PATHEXT"),
            selftest_temp_root: Some(env::temp_dir()),
        }
    }
}

fn process_terminal_size(stdout_is_tty: bool) -> Option<(u16, u16)> {
    if stdout_is_tty
        && let Ok((cols, rows)) = crossterm::terminal::size()
        && cols > 0
        && rows > 0
    {
        return Some((cols, rows));
    }
    let cols = env::var("COLUMNS").ok()?.parse::<u16>().ok()?;
    let rows = env::var("LINES").ok()?.parse::<u16>().ok()?;
    (cols > 0 && rows > 0).then_some((cols, rows))
}

fn process_utf8_locale() -> Option<bool> {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(value) = env::var(key)
            && !value.trim().is_empty()
        {
            let lower = value.to_ascii_lowercase();
            return Some(lower.contains("utf-8") || lower.contains("utf8"));
        }
    }
    None
}

fn process_home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = env::var(key)
            && !value.trim().is_empty()
        {
            return Some(PathBuf::from(value));
        }
    }
    None
}

fn env_case_insensitive(target: &str) -> Option<String> {
    env::vars_os().find_map(|(key, value)| {
        if key.to_string_lossy().eq_ignore_ascii_case(target) {
            value.into_string().ok()
        } else {
            None
        }
    })
}

pub fn run_doctor(environment: &DoctorEnvironment) -> DoctorReport {
    let mut checks = Vec::new();

    checks.push(check_tty(environment));
    checks.push(check_terminal_size(environment));
    let capabilities =
        detect_capabilities_with_env(&environment.terminal_env, environment.color_mode);
    let graphics_protocol =
        detect_graphics_protocol_with_env(&environment.terminal_env, environment.renderer_mode);
    checks.push(check_color(capabilities.color_tier, graphics_protocol));
    checks.push(check_synchronized_output(capabilities.synchronized_output));
    checks.push(check_unicode(environment));
    checks.push(check_sprites());

    let (runtime_dir_check, permissions_check, sessions_check) = check_runtime(environment);
    checks.push(runtime_dir_check);
    checks.push(permissions_check);
    checks.push(sessions_check);
    checks.push(check_ipc_selftest(
        environment.selftest_temp_root.as_deref(),
    ));

    checks.push(check_agent(
        environment,
        "codex",
        "agent.codex",
        "Codex CLI",
    ));
    checks.push(check_agent(
        environment,
        "gemini",
        "agent.gemini",
        "Gemini CLI",
    ));
    checks.push(check_termibble_path(environment));
    checks.push(check_hooks(environment, true));
    checks.push(check_hooks(environment, false));

    let summary = summarize(&checks);
    DoctorReport {
        version: DOCTOR_REPORT_VERSION,
        ok: summary.fail == 0,
        summary,
        checks,
    }
}

fn summarize(checks: &[DoctorCheck]) -> DoctorSummary {
    let mut summary = DoctorSummary {
        pass: 0,
        warn: 0,
        fail: 0,
    };
    for check in checks {
        match check.status {
            CheckStatus::Pass => summary.pass += 1,
            CheckStatus::Warn => summary.warn += 1,
            CheckStatus::Fail => summary.fail += 1,
        }
    }
    summary
}

fn pass(id: &str, message: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        id: id.to_owned(),
        status: CheckStatus::Pass,
        message: message.into(),
        hint: None,
    }
}

fn warn(id: &str, message: impl Into<String>, hint: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        id: id.to_owned(),
        status: CheckStatus::Warn,
        message: message.into(),
        hint: Some(hint.into()),
    }
}

fn fail(id: &str, message: impl Into<String>, hint: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        id: id.to_owned(),
        status: CheckStatus::Fail,
        message: message.into(),
        hint: Some(hint.into()),
    }
}

fn check_tty(environment: &DoctorEnvironment) -> DoctorCheck {
    if environment.stdin_is_tty && environment.stdout_is_tty {
        pass("terminal.tty", "interactive terminal (TTY) detected")
    } else {
        warn(
            "terminal.tty",
            "stdin/stdout is not an interactive terminal (TTY)",
            "watch and run require a TTY; doctor and emit work safely in pipelines.",
        )
    }
}

fn check_terminal_size(environment: &DoctorEnvironment) -> DoctorCheck {
    if let Some((cols, rows)) = environment.terminal_size {
        let tier = select_tier(cols, rows, environment.force_compact);
        pass(
            "terminal.size",
            format!("{cols}x{rows} cells -> {tier:?} Ember tier"),
        )
    } else {
        let fallback_tier = select_tier(80, 24, environment.force_compact);
        warn(
            "terminal.size",
            format!(
                "terminal dimensions unavailable (assuming 80x24 -> {fallback_tier:?} Ember tier)"
            ),
            "Run inside an interactive terminal, or set COLUMNS and LINES for non-TTY diagnostics.",
        )
    }
}

fn check_color(tier: ColorTier, graphics_protocol: GraphicsProtocol) -> DoctorCheck {
    let graphics = graphics_protocol.as_str();
    match tier {
        ColorTier::TrueColor => pass(
            "terminal.color",
            format!("TrueColor (24-bit) output enabled; graphics renderer: {graphics}"),
        ),
        ColorTier::Ansi256 => pass(
            "terminal.color",
            format!("ANSI-256 color output enabled; graphics renderer: {graphics}"),
        ),
        ColorTier::Ansi16 => pass(
            "terminal.color",
            format!("ANSI-16 color output enabled; graphics renderer: {graphics}"),
        ),
        ColorTier::NoColor => warn(
            "terminal.color",
            format!("NoColor / ASCII fallback is active; graphics renderer: {graphics}"),
            "Unset NO_COLOR / TERM=dumb or pass --color truecolor|256|16 to enable color.",
        ),
    }
}

fn check_synchronized_output(supported: bool) -> DoctorCheck {
    if supported {
        pass(
            "terminal.sync_output",
            "DEC 2026 synchronized output supported",
        )
    } else {
        warn(
            "terminal.sync_output",
            "DEC 2026 synchronized output not detected",
            "Diff-only redraws still work; Windows Terminal, WezTerm, Kitty, and Ghostty support synchronized output.",
        )
    }
}

fn check_unicode(environment: &DoctorEnvironment) -> DoctorCheck {
    let term = environment.terminal_env.term.as_deref().unwrap_or_default();
    if environment.terminal_env.no_color || term.eq_ignore_ascii_case("dumb") {
        return warn(
            "terminal.unicode",
            "NO_COLOR / TERM=dumb selects the ASCII fallback instead of half-block glyphs",
            "Unset NO_COLOR and use a UTF-8 terminal to render the full pixel sprite.",
        );
    }
    match environment.terminal_env.platform {
        HostPlatform::Windows => {
            if environment.terminal_env.windows_terminal
                || environment.terminal_env.windows_vt_aware
            {
                pass(
                    "terminal.unicode",
                    "Windows VT/UTF-8 compatible terminal detected for half-block rendering",
                )
            } else {
                warn(
                    "terminal.unicode",
                    "Windows console VT/UTF-8 capability not detected",
                    "Use Windows Terminal (recommended) or enable VT processing for crisp half-block Ember frames.",
                )
            }
        }
        HostPlatform::Unix => {
            if environment.utf8_locale == Some(false) {
                warn(
                    "terminal.unicode",
                    "Unix locale does not advertise UTF-8",
                    "Set LANG=C.UTF-8 or LANG=en_US.UTF-8 (or use NO_COLOR for ASCII fallback).",
                )
            } else {
                pass(
                    "terminal.unicode",
                    "UTF-8 locale compatible with half-block glyphs",
                )
            }
        }
        HostPlatform::Other => warn(
            "terminal.unicode",
            "Unknown platform; UTF-8 half-block support could not be confirmed",
            "Ensure the terminal is configured for UTF-8 or use NO_COLOR for the ASCII fallback.",
        ),
    }
}

fn check_sprites() -> DoctorCheck {
    match verify_baked_sprites() {
        Ok(()) => pass(
            "sprite.integrity",
            format!(
                "baked Ember frames verified (4 idle, 6 working, 4 completed, 4 waiting/error; native 1:1 grid {}x{})",
                crate::sprite_engine::frames::NATIVE_PIXEL_WIDTH,
                crate::sprite_engine::frames::NATIVE_PIXEL_HEIGHT
            ),
        ),
        Err(reason) => fail(
            "sprite.integrity",
            format!("baked sprite integrity check failed: {reason}"),
            "Rebuild the embedded frames with scripts/bake_sprites.py and re-run cargo test.",
        ),
    }
}

fn verify_baked_sprites() -> Result<(), String> {
    let expectations = [
        (PetState::Idle, 4_usize),
        (PetState::Working, 6),
        (PetState::Completed, 4),
        (
            PetState::WaitingInput {
                kind: crate::core_state::AlertKind::Input,
            },
            4,
        ),
        (
            PetState::WaitingInput {
                kind: crate::core_state::AlertKind::Error,
            },
            4,
        ),
    ];
    for (state, expected_count) in expectations {
        if frame_count(state) != expected_count {
            return Err(format!(
                "{state:?} frame count {} != {expected_count}",
                frame_count(state)
            ));
        }
        for frame_index in 0..expected_count {
            let standard = standard_grid(state, frame_index)
                .ok_or_else(|| format!("{state:?} missing standard frame {frame_index}"))?;
            if (standard.width(), standard.height())
                != (
                    crate::sprite_engine::frames::STANDARD_PIXEL_WIDTH,
                    crate::sprite_engine::frames::STANDARD_PIXEL_HEIGHT,
                )
            {
                return Err(format!(
                    "{state:?} standard frame {frame_index} is {}x{}",
                    standard.width(),
                    standard.height()
                ));
            }
            let compact = compact_grid(state, frame_index)
                .ok_or_else(|| format!("{state:?} missing compact frame {frame_index}"))?;
            if (compact.width(), compact.height())
                != (
                    crate::sprite_engine::frames::COMPACT_PIXEL_WIDTH,
                    crate::sprite_engine::frames::COMPACT_PIXEL_HEIGHT,
                )
            {
                return Err(format!(
                    "{state:?} compact frame {frame_index} is {}x{}",
                    compact.width(),
                    compact.height()
                ));
            }
            let native = native_grid(state, frame_index)
                .ok_or_else(|| format!("{state:?} missing native frame {frame_index}"))?;
            if (native.width(), native.height())
                != (
                    crate::sprite_engine::frames::NATIVE_PIXEL_WIDTH,
                    crate::sprite_engine::frames::NATIVE_PIXEL_HEIGHT,
                )
            {
                return Err(format!(
                    "{state:?} native frame {frame_index} is {}x{}",
                    native.width(),
                    native.height()
                ));
            }
            for tier in [
                SpriteTier::Standard,
                SpriteTier::Compact,
                SpriteTier::Minimal,
                SpriteTier::Hidden,
            ] {
                let ember_frame = frame(state, tier, frame_index)
                    .ok_or_else(|| format!("{state:?} missing {tier:?} frame {frame_index}"))?;
                if ember_frame.indicator.is_some() {
                    return Err(format!(
                        "{state:?} frame {frame_index} contains a runtime indicator overlay"
                    ));
                }
            }
            let badge = minimal_badge(state, frame_index)
                .ok_or_else(|| format!("{state:?} missing minimal badge {frame_index}"))?;
            if badge.len() > 10 || !badge.is_ascii() {
                return Err(format!("{state:?} minimal badge {frame_index} is invalid"));
            }
        }
    }

    for frame_index in 0..4 {
        let input = PetState::WaitingInput {
            kind: crate::core_state::AlertKind::Input,
        };
        let error = PetState::WaitingInput {
            kind: crate::core_state::AlertKind::Error,
        };
        if standard_grid(input, frame_index) != standard_grid(error, frame_index)
            || compact_grid(input, frame_index) != compact_grid(error, frame_index)
            || native_grid(input, frame_index) != native_grid(error, frame_index)
            || minimal_badge(input, frame_index) != minimal_badge(error, frame_index)
        {
            return Err(format!(
                "WAITING_INPUT/ERROR frames diverge at frame {frame_index}"
            ));
        }
    }
    if PixelToken::ALL.len() != 9 {
        return Err(format!(
            "palette token count {} != 9",
            PixelToken::ALL.len()
        ));
    }
    Ok(())
}

fn check_runtime(environment: &DoctorEnvironment) -> (DoctorCheck, DoctorCheck, DoctorCheck) {
    let root = &environment.sessions_root;
    let mut metadata = None;
    let runtime_check = match fs::symlink_metadata(root) {
        Ok(found) => {
            metadata = Some(found.clone());
            if found.is_dir() {
                match probe_writable(root) {
                    Ok(()) => pass(
                        "ipc.runtime_dir",
                        format!("{} exists and is writable", root.display()),
                    ),
                    Err(error) => fail(
                        "ipc.runtime_dir",
                        format!(
                            "{} exists but is not writable ({})",
                            root.display(),
                            error.kind()
                        ),
                        "Fix directory ownership/permissions or pass --runtime-dir <writable-path>.",
                    ),
                }
            } else {
                fail(
                    "ipc.runtime_dir",
                    format!("{} exists but is not a directory", root.display()),
                    "Choose a directory path (or remove/rename the conflicting file) via --runtime-dir.",
                )
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match nearest_existing_ancestor(root) {
                Some(ancestor) => match probe_writable(&ancestor) {
                    Ok(()) => pass(
                        "ipc.runtime_dir",
                        format!(
                            "{} does not exist yet; parent is writable and will create it on first run",
                            root.display()
                        ),
                    ),
                    Err(probe_error) => fail(
                        "ipc.runtime_dir",
                        format!(
                            "{} cannot be created because an existing parent is not writable ({})",
                            root.display(),
                            probe_error.kind()
                        ),
                        "Choose a writable directory via --runtime-dir or TERMIBBLE_RUNTIME_DIR.",
                    ),
                },
                None => fail(
                    "ipc.runtime_dir",
                    format!("{} has no existing writable ancestor", root.display()),
                    "Choose an absolute writable directory via --runtime-dir or TERMIBBLE_RUNTIME_DIR.",
                ),
            }
        }
        Err(error) => fail(
            "ipc.runtime_dir",
            format!(
                "cannot inspect runtime directory {} ({})",
                root.display(),
                error.kind()
            ),
            "Check the path and permissions, or pass --runtime-dir <writable-path>.",
        ),
    };

    let permissions_check = check_permissions(root, metadata.as_ref());
    let sessions_check = check_sessions(root);
    (runtime_check, permissions_check, sessions_check)
}

fn check_permissions(root: &Path, metadata: Option<&fs::Metadata>) -> DoctorCheck {
    let Some(metadata) = metadata else {
        return pass(
            "ipc.permissions",
            "runtime directory will be created with user-only permissions (0700 on Unix)",
        );
    };
    if !metadata.is_dir() {
        return warn(
            "ipc.permissions",
            "permission check skipped because runtime path is not a directory",
            "Resolve the ipc.runtime_dir failure first.",
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            pass(
                "ipc.permissions",
                format!("runtime directory permissions are user-only ({mode:o})"),
            )
        } else {
            warn(
                "ipc.permissions",
                format!("runtime directory permissions are broader than 0700 ({mode:o})"),
                format!("Restrict access with: chmod 700 {}", root.display()),
            )
        }
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        pass(
            "ipc.permissions",
            "current-user Windows ACLs apply to the runtime directory",
        )
    }
}

fn check_sessions(root: &Path) -> DoctorCheck {
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => metadata,
        Ok(_) => {
            return warn(
                "ipc.sessions",
                "session scan skipped because runtime path is not a directory",
                "Resolve the ipc.runtime_dir failure first.",
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return pass("ipc.sessions", "no active or stale sessions found");
        }
        Err(error) => {
            return fail(
                "ipc.sessions",
                format!("cannot inspect runtime directory ({})", error.kind()),
                "Check runtime directory permissions or pass --runtime-dir.",
            );
        }
    };
    let _ = metadata;

    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            return fail(
                "ipc.sessions",
                format!("cannot scan sessions directory ({})", error.kind()),
                "Check runtime directory permissions or pass --runtime-dir.",
            );
        }
    };

    let mut active = 0_usize;
    let mut stale = 0_usize;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_session_id(&name).is_err() {
            continue;
        }
        match load_descriptor_from_dir(root, &name) {
            Ok(descriptor) => {
                if is_process_alive(descriptor.pid) {
                    active += 1;
                } else {
                    stale += 1;
                }
            }
            Err(_) => stale += 1,
        }
    }
    if root.join("latest.json").exists() && read_latest_pointer(root).is_none() {
        stale += 1;
    }

    if stale > 0 {
        warn(
            "ipc.sessions",
            format!("active sessions: {active}; stale session artifacts: {stale} (left untouched)"),
            "Stale sessions are reclaimed safely on the next startup; live sessions are never removed by doctor.",
        )
    } else if active > 0 {
        pass(
            "ipc.sessions",
            format!("active sessions: {active}; no stale session artifacts"),
        )
    } else {
        pass("ipc.sessions", "no active or stale sessions found")
    }
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = path.parent();
    while let Some(candidate) = current {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}

fn probe_writable(directory: &Path) -> io::Result<()> {
    let counter = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let probe = directory.join(format!(
        ".termibble-doctor-probe-{}-{counter}",
        std::process::id()
    ));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.write_all(b"ok")?;
        file.flush()
    })();
    let _ = fs::remove_file(&probe);
    result
}

fn check_ipc_selftest(base_temp: Option<&Path>) -> DoctorCheck {
    let Some(base_temp) = base_temp else {
        return fail(
            "ipc.selftest",
            "temporary directory unavailable for IPC self-test",
            "Set TMPDIR/TEMP to a writable directory.",
        );
    };
    match run_ipc_selftest(base_temp) {
        Ok(message) => pass("ipc.selftest", message),
        Err(reason) => fail(
            "ipc.selftest",
            format!("isolated loopback TCP + JSONL self-test failed: {reason}"),
            "Check that loopback 127.0.0.1 sockets and the temp directory are usable; no Termibble session was modified.",
        ),
    }
}

fn run_ipc_selftest(base_temp: &Path) -> Result<String, String> {
    if let Err(error) = fs::create_dir_all(base_temp) {
        return Err(format!("cannot access temp directory ({})", error.kind()));
    }
    let counter = PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp_root = base_temp.join(format!(
        "termibble-doctor-selftest-{}-{counter}-{nanos}",
        std::process::id()
    ));
    if let Err(error) = fs::create_dir(&temp_root) {
        return Err(format!("cannot create temp directory ({})", error.kind()));
    }
    let cleanup = TempDirCleanup {
        path: temp_root.clone(),
    };
    let outcome = (|| -> Result<(), String> {
        let mut config = IpcBusConfig::new()
            .with_sessions_root(&temp_root)
            .with_session_id("doctor-selftest")
            .with_transport(TransportMode::Both)
            .with_channel_capacity(16);
        config.jsonl_poll_interval = Duration::from_millis(20);
        let mut bus = IpcBus::start(config).map_err(|error| error.to_string())?;
        let client = IpcClient::new(TransportMode::Both).with_sessions_root(&temp_root);

        let tcp_event = NormalizedEvent::new(
            "doctor-selftest",
            1,
            AgentSource::Codex,
            EventKind::TaskStarted,
        );
        let sent = client
            .send(&tcp_event)
            .map_err(|error| format!("TCP send failed: {error}"))?;
        if sent != EmitOutcome::SentTcp {
            bus.shutdown();
            return Err(format!("TCP primary path returned {sent:?}"));
        }
        let received = bus
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "TCP event was not received".to_owned())?;
        if received.transport != Transport::Tcp || received.event != tcp_event {
            bus.shutdown();
            return Err("TCP self-test event mismatch".to_owned());
        }

        let mut descriptor: SessionDescriptor = bus.descriptor().clone();
        let closed = closed_loopback_addr()
            .ok_or_else(|| "could not allocate a closed loopback port".to_owned())?;
        descriptor.tcp_addr = Some(closed.to_string());
        let jsonl_event = NormalizedEvent::new(
            "doctor-selftest-jsonl",
            2,
            AgentSource::Gemini,
            EventKind::TaskCompleted,
        );
        let jsonl_sent = client
            .send_to_descriptor(&descriptor, &jsonl_event)
            .map_err(|error| format!("JSONL fallback send failed: {error}"))?;
        if jsonl_sent != EmitOutcome::SentJsonl {
            bus.shutdown();
            return Err(format!("JSONL fallback returned {jsonl_sent:?}"));
        }
        let jsonl_received = (|| -> Result<_, ()> {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(incoming) = bus.recv_timeout(Duration::from_millis(50))
                    && incoming.transport == Transport::Jsonl
                {
                    return Ok(incoming);
                }
            }
            Err(())
        })()
        .map_err(|_| "JSONL fallback event was not received".to_owned())?;
        if jsonl_received.event != jsonl_event {
            bus.shutdown();
            return Err("JSONL self-test event mismatch".to_owned());
        }
        bus.shutdown();
        Ok(())
    })();

    drop(cleanup);
    if temp_root.exists() {
        return Err("self-test temporary directory was not cleaned up".to_owned());
    }
    outcome?;
    Ok("loopback TCP + JSONL self-test passed".to_owned())
}

struct TempDirCleanup {
    path: PathBuf,
}

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn closed_loopback_addr() -> Option<std::net::SocketAddr> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    listener.local_addr().ok()
}

fn check_agent(
    environment: &DoctorEnvironment,
    executable: &str,
    id: &str,
    display_name: &str,
) -> DoctorCheck {
    if find_executable(
        executable,
        environment.path_env.as_deref(),
        environment.pathext.as_deref(),
        environment.terminal_env.platform,
    ) {
        pass(id, format!("{display_name} executable found on PATH"))
    } else {
        warn(
            id,
            format!("{display_name} executable (`{executable}`) not found on PATH"),
            format!(
                "Install {display_name} and ensure `{executable}` is on PATH; other Termibble modes still work."
            ),
        )
    }
}

pub fn find_executable(
    name: &str,
    path_env: Option<&str>,
    pathext: Option<&str>,
    platform: HostPlatform,
) -> bool {
    find_executable_path(name, path_env, pathext, platform).is_some()
}

pub fn find_executable_path(
    name: &str,
    path_env: Option<&str>,
    pathext: Option<&str>,
    platform: HostPlatform,
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path_env = path_env?;
    let separator = if platform == HostPlatform::Windows {
        ';'
    } else {
        ':'
    };
    let extensions = if platform == HostPlatform::Windows {
        pathext
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .map(str::trim)
            .filter(|extension| !extension.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    } else {
        vec![String::new()]
    };

    for entry in path_env.split(separator) {
        let directory = entry.trim().trim_matches('"');
        if directory.is_empty() {
            continue;
        }
        let directory = Path::new(directory);
        if platform == HostPlatform::Windows {
            let mut candidates = vec![directory.join(name)];
            for extension in &extensions {
                let extension = extension.trim_start_matches('.');
                if !extension.is_empty() {
                    candidates.push(directory.join(format!("{name}.{extension}")));
                }
            }
            if candidates.iter().any(|candidate| candidate.is_file()) {
                return candidates.into_iter().find(|candidate| candidate.is_file());
            }
        } else {
            let candidate = directory.join(name);
            if candidate.is_file() && is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn check_termibble_path(environment: &DoctorEnvironment) -> DoctorCheck {
    let windows = environment.terminal_env.platform == HostPlatform::Windows;
    let found = find_executable_path(
        "termibble",
        environment.path_env.as_deref(),
        environment.pathext.as_deref(),
        environment.terminal_env.platform,
    );
    let current = environment.current_exe.as_deref();
    let path_env = environment.path_env.as_deref().map(OsStr::new);
    let path_copies =
        install::find_termibble_on_path(path_env, environment.pathext.as_deref(), windows);
    let shadowing = environment
        .install_dir
        .as_deref()
        .map(|dir| {
            install::find_shadowing_binaries(dir, path_env, environment.pathext.as_deref(), windows)
        })
        .unwrap_or_default();
    let global_path = environment
        .install_dir
        .as_deref()
        .map(|dir| dir.join(install::binary_name()));
    let install_recommendation = if windows {
        "`termibble install` (or `.\\scripts\\install.ps1` from the repo)"
    } else {
        "`termibble install` (or `./scripts/install.sh` from the repo)"
    };
    match (found, current) {
        (Some(found), Some(current)) if same_file_path(&found, current) => {
            if global_path
                .as_deref()
                .is_some_and(|global| same_file_path(&found, global))
            {
                pass(
                    "binary.path",
                    format!(
                        "termibble is installed globally at {} and matches running binary",
                        found.display()
                    ),
                )
            } else {
                pass(
                    "binary.path",
                    format!(
                        "termibble on PATH matches running binary ({})",
                        found.display()
                    ),
                )
            }
        }
        (Some(found), Some(current)) => {
            let current_on_path = path_copies
                .iter()
                .any(|candidate| same_file_path(candidate, current));
            let message = if current_on_path {
                format!(
                    "termibble on PATH is shadowed by {}; running binary is {}",
                    found.display(),
                    current.display()
                )
            } else {
                format!(
                    "termibble on PATH ({}) differs from running binary ({})",
                    found.display(),
                    current.display()
                )
            };
            let mut hint = format!(
                "Run {install_recommendation} to update the global binary so hooks invoke this build."
            );
            let mut listed = Vec::new();
            for candidate in shadowing.iter().chain(std::iter::once(&found)) {
                if listed
                    .iter()
                    .any(|existing: &PathBuf| same_file_path(existing, candidate))
                {
                    continue;
                }
                listed.push(candidate.clone());
                hint.push_str(&format!(
                    " Remove shadowing copy `{}`: {}.",
                    candidate.display(),
                    install::removal_command(candidate, windows)
                ));
            }
            hint.push_str(" Fallback: `cargo install --path . --force`.");
            warn("binary.path", message, hint)
        }
        (None, Some(current)) => warn(
            "binary.path",
            "termibble was not found on PATH; Codex hooks cannot invoke `termibble emit`",
            format!(
                "Run {install_recommendation} to install globally, or copy `{}` into a PATH directory / run `cargo install --path . --force`.",
                current.display()
            ),
        ),
        (_, None) => warn(
            "binary.path",
            "could not determine the running Termibble executable path",
            format!(
                "Run {install_recommendation}, then run `termibble doctor` from the installed binary."
            ),
        ),
    }
}

fn same_file_path(first: &Path, second: &Path) -> bool {
    let first = fs::canonicalize(first).unwrap_or_else(|_| first.to_path_buf());
    let second = fs::canonicalize(second).unwrap_or_else(|_| second.to_path_buf());
    if cfg!(windows) {
        first
            .to_string_lossy()
            .eq_ignore_ascii_case(&second.to_string_lossy())
    } else {
        first == second
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

fn check_hooks(environment: &DoctorEnvironment, gemini: bool) -> DoctorCheck {
    if !gemini {
        return check_codex_hooks(environment);
    }
    let id = "hooks.gemini";
    let label = "Gemini CLI";
    let hint = "Add termibble emit --agent gemini hooks to ~/.gemini/settings.json (Windows: %USERPROFILE%\\.gemini\\settings.json) or .gemini/settings.json; merge non-destructively (see README).";

    let candidates = hook_candidates(environment, gemini);
    let mut configured = 0_usize;
    let mut unreadable_or_large = 0_usize;
    for path in &candidates {
        match inspect_hook_file(path) {
            HookFileStatus::Missing => {}
            HookFileStatus::Configured => configured += 1,
            HookFileStatus::NoTermibbleEntry => {}
            HookFileStatus::UnreadableOrTooLarge => unreadable_or_large += 1,
        }
    }

    if configured > 0 {
        pass(
            id,
            format!("{label} Termibble hook configuration detected in {configured} file(s)"),
        )
    } else if unreadable_or_large > 0 {
        warn(
            id,
            format!("{label} hook config exists but could not be fully inspected safely"),
            hint,
        )
    } else {
        warn(
            id,
            format!("no {label} Termibble hook configuration detected"),
            hint,
        )
    }
}

const REQUIRED_CODEX_HOOK_EVENTS: [&str; 4] = [
    "UserPromptSubmit",
    "PreToolUse",
    "Stop",
    "PermissionRequest",
];

fn check_codex_hooks(environment: &DoctorEnvironment) -> DoctorCheck {
    let hooks_path = environment
        .home_dir
        .as_ref()
        .map(|home| home.join(".codex").join("hooks.json"));
    let display_path = hooks_path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "~/.codex/hooks.json".to_owned());
    let audit = audit_codex_hooks(environment);
    if audit.unreadable {
        return warn(
            "hooks.codex",
            format!(
                "Codex hook config exists but could not be fully inspected safely ({display_path})"
            ),
            format!(
                "Verify {display_path} contains Termibble entries for {} using `termibble emit --agent codex`; merge non-destructively (see README).",
                REQUIRED_CODEX_HOOK_EVENTS.join(", ")
            ),
        );
    }
    if audit.missing.is_empty() {
        return pass(
            "hooks.codex",
            format!(
                "Codex Termibble hooks verified in {display_path} ({})",
                REQUIRED_CODEX_HOOK_EVENTS.join(", ")
            ),
        );
    }

    let missing = audit.missing.join(", ");
    let found = if audit.present.is_empty() {
        "none".to_owned()
    } else {
        audit.present.join(", ")
    };
    let message = if audit.present.is_empty() {
        format!("no Termibble Codex hooks detected in {display_path}")
    } else {
        format!(
            "Termibble Codex hooks incomplete in {display_path}; missing: {missing} (found: {found})"
        )
    };
    warn(
        "hooks.codex",
        message,
        format!(
            "Merge Termibble `emit --agent codex` hooks for {missing} into {display_path} non-destructively (preserve existing hooks), then re-trust hooks in Codex or pass --dangerously-bypass-hook-trust. See README for the ready-to-paste snippet."
        ),
    )
}

#[derive(Default)]
struct CodexHookAudit {
    present: Vec<String>,
    missing: Vec<String>,
    unreadable: bool,
}

fn audit_codex_hooks(environment: &DoctorEnvironment) -> CodexHookAudit {
    let mut present_flags = [false; REQUIRED_CODEX_HOOK_EVENTS.len()];
    let mut unreadable = false;
    let mut candidates = Vec::new();
    if let Some(home) = &environment.home_dir {
        candidates.push(home.join(".codex").join("hooks.json"));
    }
    if let Some(project) = &environment.project_dir {
        push_unique(&mut candidates, project.join(".codex").join("hooks.json"));
    }
    for path in &candidates {
        match inspect_codex_hooks_file(path, &mut present_flags) {
            HookFileStatus::Missing | HookFileStatus::NoTermibbleEntry => {}
            HookFileStatus::Configured => {}
            HookFileStatus::UnreadableOrTooLarge => unreadable = true,
        }
    }
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for (index, event) in REQUIRED_CODEX_HOOK_EVENTS.iter().enumerate() {
        if present_flags[index] {
            present.push((*event).to_owned());
        } else {
            missing.push((*event).to_owned());
        }
    }
    CodexHookAudit {
        present,
        missing,
        unreadable,
    }
}

fn inspect_codex_hooks_file(path: &Path, present_flags: &mut [bool]) -> HookFileStatus {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return HookFileStatus::Missing;
        }
        Err(_) => return HookFileStatus::UnreadableOrTooLarge,
    };
    if !metadata.is_file() || metadata.len() > MAX_HOOK_CONFIG_BYTES {
        return HookFileStatus::UnreadableOrTooLarge;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) if bytes.len() as u64 <= MAX_HOOK_CONFIG_BYTES => bytes,
        _ => return HookFileStatus::UnreadableOrTooLarge,
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return HookFileStatus::UnreadableOrTooLarge;
    };
    let Some(hooks) = value.get("hooks").and_then(serde_json::Value::as_object) else {
        return HookFileStatus::NoTermibbleEntry;
    };
    let mut found_any = false;
    for (event_key, entries) in hooks {
        let canonical = event_key
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .map(|character| character.to_ascii_lowercase())
            .collect::<String>();
        if !contains_termibble_command(entries) {
            continue;
        }
        found_any = true;
        for (index, event) in REQUIRED_CODEX_HOOK_EVENTS.iter().enumerate() {
            if *event
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .map(|character| character.to_ascii_lowercase())
                .collect::<String>()
                == canonical
            {
                present_flags[index] = true;
            }
        }
    }
    if found_any {
        HookFileStatus::Configured
    } else {
        HookFileStatus::NoTermibbleEntry
    }
}

fn contains_termibble_command(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => {
            let lower = text.to_ascii_lowercase();
            lower.contains("termibble") && lower.contains("emit")
        }
        serde_json::Value::Array(items) => items.iter().any(contains_termibble_command),
        serde_json::Value::Object(map) => map.values().any(contains_termibble_command),
        _ => false,
    }
}

fn hook_candidates(environment: &DoctorEnvironment, gemini: bool) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = &environment.home_dir {
        roots.push(home.clone());
    }
    if let Some(project) = &environment.project_dir
        && !roots.contains(project)
    {
        roots.push(project.clone());
    }
    let mut candidates = Vec::new();
    for root in roots {
        if gemini {
            push_unique(&mut candidates, root.join(".gemini").join("settings.json"));
        } else {
            push_unique(&mut candidates, root.join(".codex").join("hooks.json"));
            push_unique(&mut candidates, root.join(".codex").join("config.toml"));
        }
    }
    candidates
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

enum HookFileStatus {
    Missing,
    Configured,
    NoTermibbleEntry,
    UnreadableOrTooLarge,
}

fn inspect_hook_file(path: &Path) -> HookFileStatus {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return HookFileStatus::Missing;
        }
        Err(_) => return HookFileStatus::UnreadableOrTooLarge,
    };
    if !metadata.is_file() {
        return HookFileStatus::UnreadableOrTooLarge;
    }
    if metadata.len() > MAX_HOOK_CONFIG_BYTES {
        return HookFileStatus::UnreadableOrTooLarge;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) if bytes.len() as u64 <= MAX_HOOK_CONFIG_BYTES => bytes,
        Ok(_) => return HookFileStatus::UnreadableOrTooLarge,
        Err(_) => return HookFileStatus::UnreadableOrTooLarge,
    };
    if contains_ascii_case_insensitive(&bytes, HOOK_MARKER) {
        HookFileStatus::Configured
    } else {
        HookFileStatus::NoTermibbleEntry
    }
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

pub fn render_human(report: &DoctorReport) -> String {
    let mut output = String::new();
    output.push_str("Termibble doctor (v1)\n");
    for check in &report.checks {
        let label = match check.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        };
        output.push_str(&format!("[{label}] {}: {}\n", check.id, check.message));
        if let Some(hint) = &check.hint {
            output.push_str(&format!("       hint: {hint}\n"));
        }
    }
    output.push_str(&format!(
        "\nSummary: {} passed, {} warnings, {} failed\nResult: {}\n",
        report.summary.pass,
        report.summary.warn,
        report.summary.fail,
        if report.ok { "OK" } else { "FAIL" }
    ));
    output
}

pub fn render_json(report: &DoctorReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}
