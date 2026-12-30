use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use termibble::cli::{ColorMode, RendererMode};
use termibble::doctor::{
    CheckStatus, DOCTOR_REPORT_VERSION, DoctorEnvironment, DoctorReport, find_executable,
    render_human, render_json, run_doctor,
};
use termibble::ipc_bus::session::{SessionAgent, SessionDescriptor};
use termibble::ipc_bus::{IpcBus, IpcBusConfig, TransportMode};
use termibble::sprite_engine::capability::{HostPlatform, TerminalEnv};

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
            "termibble-doctor-test-{label}-{}-{counter}-{nanos}",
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

fn host_platform() -> HostPlatform {
    if cfg!(windows) {
        HostPlatform::Windows
    } else if cfg!(unix) {
        HostPlatform::Unix
    } else {
        HostPlatform::Other
    }
}

fn healthy_terminal_env() -> TerminalEnv {
    let platform = host_platform();
    let pairs: &[(&str, &str)] = if platform == HostPlatform::Windows {
        &[("COLORTERM", "truecolor"), ("WT_SESSION", "doctor-test")]
    } else {
        &[
            ("COLORTERM", "truecolor"),
            ("TERM_PROGRAM", "WezTerm"),
            ("LANG", "C.UTF-8"),
        ]
    };
    TerminalEnv::from_lookup(
        |key| {
            pairs
                .iter()
                .find(|(candidate, _)| *candidate == key)
                .map(|(_, value)| (*value).to_owned())
        },
        platform,
    )
}

fn create_dummy_executable(dir: &Path, name: &str) {
    if host_platform() == HostPlatform::Windows {
        fs::write(dir.join(format!("{name}.exe")), b"@echo off\r\n")
            .expect("write dummy windows executable");
    } else {
        let path = dir.join(name);
        fs::write(&path, b"#!/bin/sh\n").expect("write dummy executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("chmod dummy executable");
        }
    }
}

fn set_private_dir(path: &Path) {
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("set 0700 runtime dir");
    }
}

struct Fixture {
    _root: TestRoot,
    env: DoctorEnvironment,
    runtime_dir: PathBuf,
    selftest_temp: PathBuf,
    home_dir: PathBuf,
    project_dir: PathBuf,
    agents_dir: PathBuf,
}

fn healthy_fixture(label: &str) -> Fixture {
    let root = TestRoot::new(label);
    let runtime_dir = root.path().join("runtime");
    fs::create_dir_all(&runtime_dir).expect("runtime dir");
    set_private_dir(&runtime_dir);

    let home_dir = root.path().join("home");
    fs::create_dir_all(home_dir.join(".gemini")).expect("gemini config dir");
    fs::create_dir_all(home_dir.join(".codex")).expect("codex config dir");
    fs::write(
        home_dir.join(".gemini").join("settings.json"),
        r#"{"hooks":{"BeforeAgent":[{"name":"termibble-ember","type":"command","command":"termibble emit --agent gemini --stdout json"}]}}"#,
    )
    .expect("gemini settings");
    fs::write(
        home_dir.join(".codex").join("hooks.json"),
        r#"{
          "hooks": {
            "SessionStart": [{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "UserPromptSubmit": [{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "PreToolUse": [{"matcher":"*","hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "Stop": [{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "PermissionRequest": [{"matcher":"*","hooks":[{"type":"command","command":"termibble emit --agent codex"}]}]
          }
        }"#,
    )
    .expect("codex hooks");

    let project_dir = root.path().join("project");
    fs::create_dir_all(&project_dir).expect("project dir");

    let agents_dir = root.path().join("agents");
    fs::create_dir_all(&agents_dir).expect("agents dir");
    create_dummy_executable(&agents_dir, "codex");
    create_dummy_executable(&agents_dir, "gemini");
    create_dummy_executable(&agents_dir, "termibble");
    let termibble_exe = if host_platform() == HostPlatform::Windows {
        agents_dir.join("termibble.exe")
    } else {
        agents_dir.join("termibble")
    };

    let selftest_temp = root.path().join("selftest-temp");
    fs::create_dir_all(&selftest_temp).expect("selftest temp dir");

    let pathext = if host_platform() == HostPlatform::Windows {
        Some(".EXE;.CMD".to_owned())
    } else {
        None
    };
    let env = DoctorEnvironment {
        stdin_is_tty: true,
        stdout_is_tty: true,
        terminal_size: Some((100, 30)),
        terminal_env: healthy_terminal_env(),
        utf8_locale: Some(true),
        color_mode: ColorMode::Auto,
        renderer_mode: RendererMode::Auto,
        force_compact: false,
        sessions_root: runtime_dir.clone(),
        home_dir: Some(home_dir.clone()),
        project_dir: Some(project_dir.clone()),
        current_exe: Some(termibble_exe),
        install_dir: Some(agents_dir.clone()),
        path_env: Some(agents_dir.to_string_lossy().into_owned()),
        pathext,
        selftest_temp_root: Some(selftest_temp.clone()),
    };
    Fixture {
        _root: root,
        env,
        runtime_dir,
        selftest_temp,
        home_dir,
        project_dir,
        agents_dir,
    }
}

fn assert_check(report: &DoctorReport, id: &str, status: CheckStatus) {
    let check = report
        .check(id)
        .unwrap_or_else(|| panic!("missing check {id}"));
    assert_eq!(check.status, status, "check {id}: {check:?}");
}

fn directory_entries(path: &Path) -> usize {
    fs::read_dir(path)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

#[test]
fn healthy_environment_passes_all_checks_and_cleans_self_test_artifacts() {
    let fixture = healthy_fixture("healthy");
    let report = run_doctor(&fixture.env);

    assert!(report.ok, "unexpected failures: {:#?}", report.checks);
    assert_eq!(report.version, DOCTOR_REPORT_VERSION);
    assert_eq!(report.summary.fail, 0);
    assert_eq!(
        report.summary.warn, 0,
        "unexpected warnings: {:#?}",
        report.checks
    );
    assert_eq!(report.exit_code(), 0);

    for id in [
        "terminal.tty",
        "terminal.size",
        "terminal.color",
        "terminal.sync_output",
        "terminal.unicode",
        "sprite.integrity",
        "ipc.runtime_dir",
        "ipc.permissions",
        "ipc.sessions",
        "ipc.selftest",
        "agent.codex",
        "agent.gemini",
        "binary.path",
        "hooks.gemini",
        "hooks.codex",
    ] {
        assert_check(&report, id, CheckStatus::Pass);
    }
    assert!(
        report
            .check("ipc.selftest")
            .expect("selftest")
            .message
            .contains("loopback TCP + JSONL")
    );

    assert_eq!(
        directory_entries(&fixture.selftest_temp),
        0,
        "doctor self-test must clean its temporary directory"
    );
    assert_eq!(
        directory_entries(&fixture.runtime_dir),
        0,
        "doctor probes must not leave files in the runtime directory"
    );

    let human = render_human(&report);
    assert!(human.contains("[PASS]"));
    assert!(human.contains("Summary: 15 passed, 0 warnings, 0 failed"));
    assert!(human.contains("Result: OK"));
    assert!(human.contains("graphics renderer: sixel"));
    assert!(human.contains("native 1:1 grid 53x41"));
    assert!(!human.contains('\u{1b}'));

    let json = render_json(&report).expect("render JSON");
    let parsed: Value = serde_json::from_str(&json).expect("valid JSON report");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["summary"]["fail"], 0);
    assert_eq!(parsed["checks"].as_array().expect("checks array").len(), 15);
    assert_eq!(render_json(&report).expect("render again"), json);
}

#[test]
fn invalid_runtime_path_and_missing_agents_fail_or_warn_with_expected_exit_code() {
    let fixture = healthy_fixture("invalid");
    let runtime_file = fixture.runtime_dir.join("not-a-directory");
    fs::write(&runtime_file, b"file").expect("write blocking file");

    let mut env = fixture.env.clone();
    env.sessions_root = runtime_file;
    env.path_env = Some(fixture.project_dir.to_string_lossy().into_owned());
    env.stdin_is_tty = false;
    env.stdout_is_tty = false;
    env.terminal_size = None;
    env.terminal_env = TerminalEnv::from_lookup(|_| None, host_platform());
    env.utf8_locale = Some(false);

    let report = run_doctor(&env);
    assert!(!report.ok);
    assert_eq!(report.exit_code(), 1);
    assert!(report.summary.fail >= 1);
    assert_check(&report, "ipc.runtime_dir", CheckStatus::Fail);
    assert_check(&report, "agent.codex", CheckStatus::Warn);
    assert_check(&report, "agent.gemini", CheckStatus::Warn);
    assert_check(&report, "terminal.tty", CheckStatus::Warn);
    assert_check(&report, "terminal.size", CheckStatus::Warn);

    let human = render_human(&report);
    assert!(human.contains("[FAIL]"));
    assert!(human.contains("[WARN]"));
    assert!(human.contains("Result: FAIL"));
    assert!(!human.contains('\u{1b}'));

    let json = render_json(&report).expect("render JSON");
    let parsed: Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed["ok"], false);
    assert!(parsed["summary"]["fail"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn runtime_path_below_a_file_fails_without_panicking() {
    let fixture = healthy_fixture("blocked-parent");
    let blocker = fixture.runtime_dir.join("blocker-file");
    fs::write(&blocker, b"not a directory").expect("write blocker");
    let mut env = fixture.env.clone();
    env.sessions_root = blocker.join("sessions");

    let report = run_doctor(&env);
    assert!(!report.ok);
    assert_eq!(report.exit_code(), 1);
    assert_check(&report, "ipc.runtime_dir", CheckStatus::Fail);
}

#[test]
fn doctor_reports_active_and_stale_sessions_without_deleting_them() {
    let fixture = healthy_fixture("sessions");
    let live = IpcBus::start(
        IpcBusConfig::new()
            .with_sessions_root(&fixture.runtime_dir)
            .with_session_id("live-session")
            .with_transport(TransportMode::Both),
    )
    .expect("start live session");

    let stale_dir = fixture.runtime_dir.join("stale-session");
    fs::create_dir_all(&stale_dir).expect("stale dir");
    let stale_descriptor = SessionDescriptor {
        v: 1,
        session_id: "stale-session".to_owned(),
        pid: u32::MAX - 1,
        tcp_addr: Some("127.0.0.1:9".to_owned()),
        jsonl_path: stale_dir.join("events.jsonl"),
        agent: SessionAgent::Any,
        started_at_ms: 1,
    };
    fs::write(
        stale_dir.join("session.json"),
        serde_json::to_vec(&stale_descriptor).expect("serialize stale"),
    )
    .expect("write stale descriptor");

    let report = run_doctor(&fixture.env);
    let sessions = report.check("ipc.sessions").expect("sessions check");
    assert_eq!(sessions.status, CheckStatus::Warn);
    assert!(sessions.message.contains("active sessions: 1"));
    assert!(sessions.message.contains("stale"));
    assert!(
        report.ok,
        "stale sessions are warnings, not blocking failures"
    );
    assert_eq!(report.exit_code(), 0);

    assert!(
        stale_dir.join("session.json").exists(),
        "doctor must not delete stale sessions"
    );
    assert!(
        fixture
            .runtime_dir
            .join("live-session")
            .join("session.json")
            .exists(),
        "doctor must not delete live sessions"
    );
    drop(live);
}

#[test]
fn doctor_detects_no_color_and_compact_terminal_tiers() {
    let fixture = healthy_fixture("terminal");
    let mut env = fixture.env.clone();
    env.terminal_env = TerminalEnv::from_lookup(
        |key| (key == "NO_COLOR").then(|| "1".to_owned()),
        host_platform(),
    );
    env.color_mode = ColorMode::Auto;
    let report = run_doctor(&env);
    assert_check(&report, "terminal.color", CheckStatus::Warn);
    assert_check(&report, "terminal.unicode", CheckStatus::Warn);
    assert!(report.ok);

    for ((cols, rows), expected) in [
        ((50_u16, 14_u16), "Compact"),
        ((30, 10), "Minimal"),
        ((20, 6), "Hidden"),
        ((100, 30), "Standard"),
    ] {
        let mut env = fixture.env.clone();
        env.terminal_size = Some((cols, rows));
        let report = run_doctor(&env);
        let check = report.check("terminal.size").expect("size check");
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(
            check.message.contains(expected),
            "{cols}x{rows} expected {expected}, got {}",
            check.message
        );
    }
}

#[test]
fn doctor_reports_detected_graphics_protocol_and_native_sprite_dimensions() {
    let fixture = healthy_fixture("graphics");
    let cases: [(&[(&str, &str)], &str); 5] = [
        (
            &[("WT_SESSION", "wt-1"), ("COLORTERM", "truecolor")],
            "sixel",
        ),
        (
            &[("TERM", "xterm-kitty"), ("COLORTERM", "truecolor")],
            "kitty",
        ),
        (
            &[("TERM_PROGRAM", "iTerm.app"), ("COLORTERM", "truecolor")],
            "iterm2",
        ),
        (&[("NO_COLOR", "1"), ("WT_SESSION", "wt-1")], "halfblock"),
        (
            &[("TERM", "xterm"), ("COLORTERM", "truecolor")],
            "halfblock",
        ),
    ];
    for (pairs, expected) in cases {
        let mut env = fixture.env.clone();
        env.terminal_env = TerminalEnv::from_lookup(
            |key| {
                pairs
                    .iter()
                    .find(|(candidate, _)| *candidate == key)
                    .map(|(_, value)| (*value).to_owned())
            },
            host_platform(),
        );
        env.renderer_mode = RendererMode::Auto;
        let report = run_doctor(&env);
        let color = report.check("terminal.color").expect("color check");
        assert!(
            color
                .message
                .contains(&format!("graphics renderer: {expected}")),
            "expected {expected}, got {}",
            color.message
        );
        let sprites = report.check("sprite.integrity").expect("sprite check");
        assert!(sprites.message.contains("native 1:1 grid 53x41"));
    }

    let mut forced = fixture.env.clone();
    forced.terminal_env = TerminalEnv::from_lookup(
        |key| (key == "NO_COLOR").then(|| "1".to_owned()),
        host_platform(),
    );
    forced.renderer_mode = RendererMode::Sixel;
    let report = run_doctor(&forced);
    assert!(
        report
            .check("terminal.color")
            .expect("color")
            .message
            .contains("graphics renderer: sixel")
    );
}

#[test]
fn doctor_flags_incomplete_codex_hooks_and_stale_path_binary_with_exact_hints() {
    let fixture = healthy_fixture("codex-hooks-incomplete");
    fs::write(
        fixture.home_dir.join(".codex").join("hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"termibble emit --agent codex"}]}]}}"#,
    )
    .expect("incomplete hooks");
    let mut env = fixture.env.clone();
    env.current_exe = Some(fixture.agents_dir.join("other-termibble.exe"));
    let report = run_doctor(&env);
    let hooks = report.check("hooks.codex").expect("hooks check");
    assert_eq!(hooks.status, CheckStatus::Warn);
    assert!(hooks.message.contains("missing"));
    assert!(hooks.message.contains("UserPromptSubmit"));
    assert!(hooks.message.contains("Stop"));
    assert!(hooks.message.contains("PermissionRequest"));
    assert!(
        hooks
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("non-destructively"))
    );
    let binary = report.check("binary.path").expect("binary check");
    assert_eq!(binary.status, CheckStatus::Warn);
    assert!(
        binary
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("cargo install --path . --force"))
    );
    assert!(
        binary
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("termibble install"))
    );

    let mut missing_path_env = fixture.env.clone();
    missing_path_env.path_env = Some(fixture.project_dir.to_string_lossy().into_owned());
    let report = run_doctor(&missing_path_env);
    let binary = report.check("binary.path").expect("binary check");
    assert_eq!(binary.status, CheckStatus::Warn);
    assert!(binary.message.contains("not found on PATH"));
    assert_eq!(report.exit_code(), 0, "missing PATH binary is a warning");
}

#[test]
fn doctor_reports_global_install_and_shadowed_path_copy() {
    let fixture = healthy_fixture("path-shadow");
    let shadow_dir = fixture._root.path().join("shadow-bin");
    fs::create_dir_all(&shadow_dir).expect("shadow dir");
    create_dummy_executable(&shadow_dir, "termibble");
    let shadow_binary = if host_platform() == HostPlatform::Windows {
        shadow_dir.join("termibble.exe")
    } else {
        shadow_dir.join("termibble")
    };
    let separator = if host_platform() == HostPlatform::Windows {
        ";"
    } else {
        ":"
    };

    let mut shadowed = fixture.env.clone();
    shadowed.path_env = Some(format!(
        "{}{separator}{}",
        shadow_dir.display(),
        fixture.agents_dir.display()
    ));
    let report = run_doctor(&shadowed);
    let binary = report.check("binary.path").expect("binary check");
    assert_eq!(binary.status, CheckStatus::Warn);
    assert!(
        binary.message.contains("shadowed") || binary.message.contains("differs"),
        "unexpected message: {}",
        binary.message
    );
    let hint = binary.hint.as_deref().unwrap_or_default();
    assert!(hint.contains("termibble install"));
    let expected_script = if host_platform() == HostPlatform::Windows {
        "scripts\\install.ps1"
    } else {
        "scripts/install.sh"
    };
    assert!(hint.contains(expected_script));
    assert!(hint.contains(&shadow_binary.to_string_lossy().to_string()));

    let mut global_first = fixture.env.clone();
    global_first.path_env = Some(format!(
        "{}{separator}{}",
        fixture.agents_dir.display(),
        shadow_dir.display()
    ));
    let report = run_doctor(&global_first);
    let binary = report.check("binary.path").expect("binary check");
    assert_eq!(binary.status, CheckStatus::Pass);
    assert!(binary.message.contains("installed globally"));
}

#[cfg(unix)]
#[test]
fn broad_runtime_directory_permissions_warn_but_do_not_block() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = healthy_fixture("permissions");
    fs::set_permissions(&fixture.runtime_dir, fs::Permissions::from_mode(0o755))
        .expect("broad permissions");
    let report = run_doctor(&fixture.env);
    let check = report.check("ipc.permissions").expect("permissions check");
    assert_eq!(check.status, CheckStatus::Warn);
    assert!(check.message.contains("broader than 0700"));
    assert!(report.ok);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn doctor_output_never_leaks_config_contents_env_secrets_or_path_secrets() {
    let fixture = healthy_fixture("privacy");
    fs::write(
        fixture.home_dir.join(".gemini").join("settings.json"),
        r#"{
          "hooks": {"BeforeAgent": [{"name": "termibble-ember", "type": "command", "command": "termibble emit --agent gemini"}]},
          "api_key": "sk-FAKE-SECRET-123",
          "prompt": "SECRET_PROMPT_DO_NOT_LEAK"
        }"#,
    )
    .expect("gemini secret fixture");
    fs::write(
        fixture.home_dir.join(".codex").join("hooks.json"),
        r#"{
          "hooks": {
            "SessionStart": [{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "UserPromptSubmit": [{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "PreToolUse": [{"matcher":"*","hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "Stop": [{"hooks":[{"type":"command","command":"termibble emit --agent codex"}]}],
            "PermissionRequest": [{"matcher":"*","hooks":[{"type":"command","command":"termibble emit --agent codex"}]}]
          },
          "token":"Bearer sk-FAKE-SECRET-123"
        }"#,
    )
    .expect("codex secret fixture");

    let secret_agents = fixture.project_dir.join("agents-SECRET_PATH_TOKEN");
    fs::create_dir_all(&secret_agents).expect("secret agents dir");
    create_dummy_executable(&secret_agents, "codex");
    create_dummy_executable(&secret_agents, "gemini");
    let mut env = fixture.env.clone();
    env.path_env = Some(secret_agents.to_string_lossy().into_owned());

    let report = run_doctor(&env);
    let human = render_human(&report);
    let json = render_json(&report).expect("json");
    for output in [&human, &json] {
        for secret in [
            "sk-FAKE-SECRET-123",
            "SECRET_PROMPT_DO_NOT_LEAK",
            "SECRET_PATH_TOKEN",
            "Bearer",
        ] {
            assert!(
                !output.contains(secret),
                "doctor output leaked secret marker {secret}"
            );
        }
    }
    assert_check(&report, "hooks.gemini", CheckStatus::Pass);
    assert_check(&report, "hooks.codex", CheckStatus::Pass);
    assert_check(&report, "agent.codex", CheckStatus::Pass);
    assert_check(&report, "agent.gemini", CheckStatus::Pass);
    assert!(!human.contains('\u{1b}'));
}

#[test]
fn find_executable_checks_path_without_executing_commands() {
    let root = TestRoot::new("find-exe");
    let agents = root.path().join("agents");
    fs::create_dir_all(&agents).expect("agents dir");
    create_dummy_executable(&agents, "codex");
    let path_value = agents.to_string_lossy().into_owned();
    let pathext = (host_platform() == HostPlatform::Windows).then(|| ".EXE;.CMD".to_owned());

    assert!(find_executable(
        "codex",
        Some(&path_value),
        pathext.as_deref(),
        host_platform()
    ));
    assert!(!find_executable(
        "definitely-missing-agent",
        Some(&path_value),
        pathext.as_deref(),
        host_platform()
    ));
    assert!(!find_executable("codex", None, None, host_platform()));
    assert!(!find_executable(
        "codex",
        Some(""),
        pathext.as_deref(),
        host_platform()
    ));
}

fn run_doctor_cli(args: &[&str], home: &Path, path: &str, extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_termibble"));
    command
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", path)
        .env("COLUMNS", "120")
        .env("LINES", "40")
        .env("COLORTERM", "truecolor")
        .env("TERM_PROGRAM", "WezTerm")
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .env_remove("NO_COLOR")
        .env_remove("TERMIBBLE_RUNTIME_DIR")
        .env_remove("TERMIBBLE_SESSION")
        .env_remove("TERMIBBLE_DEBUG")
        .env_remove("TERMIBBLE_EMIT_STDOUT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("run doctor CLI")
}

#[test]
fn cli_doctor_handles_non_tty_human_and_json_output_without_ansi_or_leftovers() {
    let fixture = healthy_fixture("cli");
    let runtime_arg = fixture.runtime_dir.to_string_lossy().into_owned();
    let path_arg = fixture.agents_dir.to_string_lossy().into_owned();

    let started = Instant::now();
    let output = run_doctor_cli(
        &["doctor", "--runtime-dir", &runtime_arg],
        &fixture.home_dir,
        &path_arg,
        &[],
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains('\u{1b}'));
    assert!(stdout.contains("[PASS]"));
    assert!(stdout.contains("Summary:"));
    assert!(stdout.contains("Result: OK"));
    assert_eq!(directory_entries(&fixture.runtime_dir), 0);

    let output = run_doctor_cli(
        &["doctor", "--runtime-dir", &runtime_arg, "--json"],
        &fixture.home_dir,
        &path_arg,
        &[],
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).expect("JSON is UTF-8");
    assert!(!stdout.contains('\u{1b}'));
    let parsed: Value = serde_json::from_str(&stdout).expect("valid doctor JSON");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["ok"], true);
    assert!(
        parsed["checks"]
            .as_array()
            .is_some_and(|checks| !checks.is_empty())
    );
    assert_eq!(directory_entries(&fixture.runtime_dir), 0);

    // Explicit runtime-dir flag is honored over a stale env value.
    let output = run_doctor_cli(
        &["doctor", "--runtime-dir", &runtime_arg, "--json"],
        &fixture.home_dir,
        &path_arg,
        &[(
            "TERMIBBLE_RUNTIME_DIR",
            "Z:\\definitely-invalid-runtime-root",
        )],
    );
    assert_eq!(output.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["ok"], true);

    // Invalid runtime path is a blocking failure with exit code 1.
    let broken_runtime = fixture.runtime_dir.join("broken-runtime-file");
    fs::write(&broken_runtime, b"x").expect("write invalid runtime file");
    let broken_arg = broken_runtime.to_string_lossy().into_owned();
    let output = run_doctor_cli(
        &["doctor", "--runtime-dir", &broken_arg],
        &fixture.home_dir,
        &path_arg,
        &[],
    );
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[FAIL]"));
    assert!(stdout.contains("Result: FAIL"));
    assert!(!stdout.contains('\u{1b}'));
}

#[test]
fn cli_doctor_privacy_never_prints_environment_or_config_secrets() {
    let fixture = healthy_fixture("cli-privacy");
    fs::write(
        fixture.home_dir.join(".gemini").join("settings.json"),
        r#"{"hooks":[{"name":"termibble-ember","command":"termibble emit --agent gemini"}],"api_key":"sk-FAKE-SECRET-123"}"#,
    )
    .expect("secret gemini config");
    let secret_agents = fixture.project_dir.join("agents-SECRET_PATH_TOKEN");
    fs::create_dir_all(&secret_agents).expect("secret agents");
    create_dummy_executable(&secret_agents, "codex");
    create_dummy_executable(&secret_agents, "gemini");
    let runtime_arg = fixture.runtime_dir.to_string_lossy().into_owned();
    let path_arg = secret_agents.to_string_lossy().into_owned();
    let secrets = [
        "sk-FAKE-SECRET-123",
        "SECRET_PROMPT_DO_NOT_LEAK",
        "SECRET_PATH_TOKEN",
    ];

    for json in [false, true] {
        let args: Vec<&str> = if json {
            vec!["doctor", "--runtime-dir", &runtime_arg, "--json"]
        } else {
            vec!["doctor", "--runtime-dir", &runtime_arg]
        };
        let output = run_doctor_cli(
            &args,
            &fixture.home_dir,
            &path_arg,
            &[
                ("GEMINI_API_KEY", "sk-FAKE-SECRET-123"),
                ("OPENAI_API_KEY", "sk-FAKE-SECRET-123"),
                ("SECRET_PROMPT", "SECRET_PROMPT_DO_NOT_LEAK"),
            ],
        );
        assert_eq!(output.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for secret in secrets {
            assert!(!stdout.contains(secret), "stdout leaked {secret}");
            assert!(!stderr.contains(secret), "stderr leaked {secret}");
        }
    }
}

#[test]
fn doctor_report_is_serializable_and_deterministic_across_runs() {
    let fixture = healthy_fixture("determinism");
    let report_a = run_doctor(&fixture.env);
    let report_b = run_doctor(&fixture.env);
    assert_eq!(report_a, report_b);
    assert_eq!(
        render_json(&report_a).expect("json a"),
        render_json(&report_b).expect("json b")
    );
    assert_eq!(render_human(&report_a), render_human(&report_b));
    assert_eq!(
        report_a
            .checks
            .iter()
            .map(|check| check.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "terminal.tty",
            "terminal.size",
            "terminal.color",
            "terminal.sync_output",
            "terminal.unicode",
            "sprite.integrity",
            "ipc.runtime_dir",
            "ipc.permissions",
            "ipc.sessions",
            "ipc.selftest",
            "agent.codex",
            "agent.gemini",
            "binary.path",
            "hooks.gemini",
            "hooks.codex",
        ]
    );
}

#[test]
fn doctor_detects_missing_hook_configuration_as_warning_with_hint() {
    let fixture = healthy_fixture("hooks-missing");
    let empty_home = fixture.project_dir.join("empty-home");
    let empty_project = fixture.project_dir.join("empty-project");
    fs::create_dir_all(&empty_home).expect("empty home");
    fs::create_dir_all(&empty_project).expect("empty project");
    let mut env = fixture.env.clone();
    env.home_dir = Some(empty_home);
    env.project_dir = Some(empty_project);
    let report = run_doctor(&env);
    for id in ["hooks.gemini", "hooks.codex"] {
        let check = report.check(id).expect("hook check");
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            check
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("non-destructively"))
        );
    }
    assert!(report.ok);
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn doctor_does_not_execute_agent_binaries_when_checking_presence() {
    let fixture = healthy_fixture("no-exec");
    // Replace PATH with a directory whose "codex" is a non-executable marker on
    // Unix or a plain file on Windows; lookup must be file-based only.
    let fake_bin_dir = fixture.project_dir.join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).expect("fake bin");
    if host_platform() == HostPlatform::Windows {
        fs::write(fake_bin_dir.join("codex.exe"), b"not an executable").expect("fake exe");
    } else {
        fs::write(fake_bin_dir.join("codex"), b"not executable").expect("fake file");
    }
    let mut env = fixture.env.clone();
    env.path_env = Some(fake_bin_dir.to_string_lossy().into_owned());
    let report = run_doctor(&env);
    if host_platform() == HostPlatform::Windows {
        assert_check(&report, "agent.codex", CheckStatus::Pass);
    } else {
        assert_check(&report, "agent.codex", CheckStatus::Warn);
    }
    assert_check(&report, "agent.gemini", CheckStatus::Warn);
}
