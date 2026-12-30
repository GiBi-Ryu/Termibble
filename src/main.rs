use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;

use termibble::agent_adapters::{
    AgentSelection, EmitTranslation, HookEnv, IgnoreReason, translate_emit_payload,
};
use termibble::cli::{
    AgentArg, AlertArg, Command, DockMode, EventArg, IpcMode, ParsedCli, ResolvedConfig, RunAgent,
    StateArg, StdoutMode, WatchAgent, load_config_file,
};
use termibble::core_state::{AgentSource, AlertKind};
use termibble::doctor::{DoctorEnvironment, render_human, render_json, run_doctor};
use termibble::ipc_bus::TransportMode;
use termibble::ipc_bus::emit::{
    EmitOptions, MAX_HOOK_STDIN_BYTES, build_direct_event, debug_enabled_from_env, emit_event,
    read_stdin_bounded,
};
use termibble::ipc_bus::protocol::{IpcError, validate_event, validate_session_id};
use termibble::ipc_bus::session::now_unix_ms;
use termibble::ipc_bus::{EmitOutcome, SessionAgent};
use termibble::sprite_engine::detect_capabilities;
use termibble::tui_shell::{
    RunRuntime, TuiRuntimeOptions, TuiSessionConfig, WatchRuntime, run_codex_tui, run_watch_tui,
    stdout_is_terminal,
};

fn main() {
    let exit_code = match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn run() -> Result<i32, Box<dyn Error>> {
    let parsed = ParsedCli::parse();
    let file_config = match parsed.cli.config.as_deref() {
        Some(path) => Some(load_config_file(path)?),
        None => None,
    };
    let resolved = ResolvedConfig::resolve(&parsed.cli, &parsed.overrides, file_config.as_ref());

    match parsed.cli.command {
        Command::Emit {
            agent,
            session,
            runtime_dir,
            event,
            state,
            alert_kind,
            agent_session,
            seq,
            stdout,
        } => {
            let stdout_mode = stdout.or_else(StdoutMode::from_env).unwrap_or_default();
            let session = session.or_else(|| env_value("TERMIBBLE_SESSION"));
            let report = emit_command(
                agent,
                session,
                runtime_dir,
                event,
                state,
                alert_kind,
                agent_session,
                seq,
                resolved.ipc,
            );

            // Gemini hooks may request exact `{}` on stdout via --stdout json or
            // TERMIBBLE_EMIT_STDOUT=json. Codex and direct manual emits stay silent.
            if stdout_mode == StdoutMode::Json
                && !report.direct
                && report.resolved_agent != Some(AgentSource::Codex)
            {
                let mut output = io::stdout().lock();
                let _ = output.write_all(b"{}");
                let _ = output.flush();
            }

            if debug_enabled_from_env() {
                match &report.result {
                    Ok(outcome) => eprintln!("termibble emit: {outcome:?}"),
                    Err(error) => eprintln!("termibble emit: {error}"),
                }
                if let Some(reason) = report.ignored_reason {
                    eprintln!("termibble emit: {reason}");
                }
            }
            // Hook-safety contract: emit always exits 0 after clap validation.
            let _ = report.result;
            Ok(0)
        }
        Command::Watch {
            agent,
            session,
            runtime_dir,
        } => run_watch_command(agent, session, runtime_dir, &resolved),
        Command::Run {
            agent,
            dock,
            session,
            runtime_dir,
            args,
        } => run_codex_command(agent, dock, session, runtime_dir, args, &resolved),
        Command::Doctor { runtime_dir, json } => run_doctor_command(runtime_dir, json, &resolved),
    }
}

fn run_doctor_command(
    runtime_dir: Option<PathBuf>,
    json: bool,
    resolved: &ResolvedConfig,
) -> Result<i32, Box<dyn Error>> {
    let environment =
        DoctorEnvironment::from_process(runtime_dir, resolved.color, resolved.compact);
    let report = run_doctor(&environment);
    if json {
        println!("{}", render_json(&report)?);
    } else {
        print!("{}", render_human(&report));
    }
    let _ = io::stdout().flush();
    Ok(report.exit_code())
}

fn run_watch_command(
    agent: WatchAgent,
    session: Option<String>,
    runtime_dir: Option<PathBuf>,
    resolved: &ResolvedConfig,
) -> Result<i32, Box<dyn Error>> {
    if !stdout_is_terminal() {
        eprintln!("termibble watch requires an interactive terminal (TTY)");
        return Ok(1);
    }
    let capabilities = detect_capabilities(resolved.color);
    let options = TuiRuntimeOptions {
        mouse_capture: false,
        bracketed_paste: false,
        synchronized_output: capabilities.synchronized_output,
        ..TuiRuntimeOptions::default()
    };
    let config = session_config(
        session,
        runtime_dir,
        resolved,
        watch_agent_to_session(agent),
    );
    let mut runtime = WatchRuntime::start(config, options)?;
    let exit_code = run_watch_tui(&mut runtime, options)?;
    runtime.shutdown();
    Ok(exit_code)
}

fn run_codex_command(
    agent: RunAgent,
    dock: DockMode,
    session: Option<String>,
    runtime_dir: Option<PathBuf>,
    args: Vec<String>,
    resolved: &ResolvedConfig,
) -> Result<i32, Box<dyn Error>> {
    match agent {
        RunAgent::Codex => {}
    }
    if !stdout_is_terminal() {
        eprintln!("termibble run requires an interactive terminal (TTY)");
        return Ok(1);
    }
    let capabilities = detect_capabilities(resolved.color);
    let options = TuiRuntimeOptions {
        mouse_capture: false,
        bracketed_paste: true,
        synchronized_output: capabilities.synchronized_output,
        dock,
        ..TuiRuntimeOptions::default()
    };
    let config = session_config(session, runtime_dir, resolved, SessionAgent::Codex);
    let cwd = std::env::current_dir().ok();
    let mut runtime = RunRuntime::start_default(config, cwd.as_deref(), &args, options)?;
    let exit_code = run_codex_tui(&mut runtime, options)?;
    runtime.shutdown();
    Ok(exit_code)
}

fn session_config(
    session_id: Option<String>,
    runtime_dir: Option<PathBuf>,
    resolved: &ResolvedConfig,
    agent: SessionAgent,
) -> TuiSessionConfig {
    TuiSessionConfig {
        session_id,
        runtime_dir,
        transport: resolved.ipc.into(),
        agent,
        completion_duration_ms: resolved.completion_duration.saturating_mul(1_000),
        color_mode: resolved.color,
        force_compact: resolved.compact,
        reduced_motion: resolved.reduced_motion,
    }
}

fn watch_agent_to_session(agent: WatchAgent) -> SessionAgent {
    match agent {
        WatchAgent::Any => SessionAgent::Any,
        WatchAgent::Codex => SessionAgent::Codex,
        WatchAgent::Gemini => SessionAgent::Gemini,
    }
}

fn env_value(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

struct EmitReport {
    result: Result<EmitOutcome, IpcError>,
    resolved_agent: Option<AgentSource>,
    ignored_reason: Option<IgnoreReason>,
    direct: bool,
}

#[allow(clippy::too_many_arguments)]
fn emit_command(
    agent: AgentArg,
    session: Option<String>,
    runtime_dir: Option<PathBuf>,
    event_arg: Option<EventArg>,
    state_arg: Option<StateArg>,
    alert_arg: Option<AlertArg>,
    agent_session: Option<String>,
    seq: Option<u64>,
    ipc: IpcMode,
) -> EmitReport {
    let transport: TransportMode = ipc.into();
    let now_ms = now_unix_ms();
    let env = HookEnv::from_process();

    if event_arg.is_some() || state_arg.is_some() {
        let resolved_agent = agent
            .explicit()
            .unwrap_or_else(|| default_agent_from_env(&env));
        let options = EmitOptions::new(resolved_agent, transport)
            .with_session_override(session)
            .with_sessions_root(runtime_dir);
        let (event_kind, default_alert) = match (event_arg, state_arg) {
            (Some(event_arg), _) => (event_arg.into(), None),
            (None, Some(state_arg)) => state_arg.to_event_parts(),
            (None, None) => (termibble::core_state::EventKind::TaskStarted, None),
        };
        let alert_kind = alert_arg.map(AlertKind::from).or(default_alert);
        let session_id = agent_session
            .or_else(|| env.session_id_for(resolved_agent).map(str::to_owned))
            .unwrap_or_else(|| default_agent_session_id(resolved_agent).to_owned());
        let result = build_direct_event(
            resolved_agent,
            &session_id,
            seq.unwrap_or(now_ms),
            event_kind,
            alert_kind,
        )
        .and_then(|event| emit_event(&options, &event));
        return EmitReport {
            result,
            resolved_agent: Some(resolved_agent),
            ignored_reason: None,
            direct: true,
        };
    }

    let options = EmitOptions::new(AgentSource::Codex, transport)
        .with_session_override(session)
        .with_sessions_root(runtime_dir);
    let mut reader = io::stdin().lock();
    let bytes = match read_stdin_bounded(&mut reader, MAX_HOOK_STDIN_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            return EmitReport {
                result: Err(error),
                resolved_agent: fallback_resolved_agent(agent, &env),
                ignored_reason: None,
                direct: false,
            };
        }
    };

    let selection = match agent.explicit() {
        Some(agent_source) => AgentSelection::Fixed(agent_source),
        None => AgentSelection::Auto,
    };
    match translate_emit_payload(&bytes, selection, now_ms, &env) {
        Ok(EmitTranslation::Event(mut event)) => {
            if let Some(override_session) = &agent_session {
                if let Err(error) = validate_session_id(override_session) {
                    return EmitReport {
                        result: Err(error),
                        resolved_agent: Some(event.agent),
                        ignored_reason: None,
                        direct: false,
                    };
                }
                event.session_id = override_session.clone();
            }
            if let Some(override_seq) = seq {
                event.seq = override_seq;
            }
            let resolved_agent = Some(event.agent);
            let result = validate_event(&event).and_then(|()| emit_event(&options, &event));
            EmitReport {
                result,
                resolved_agent,
                ignored_reason: None,
                direct: false,
            }
        }
        Ok(EmitTranslation::Ignored { agent, reason }) => EmitReport {
            result: Ok(EmitOutcome::Ignored),
            resolved_agent: agent.or_else(|| fallback_resolved_agent(AgentArg::Auto, &env)),
            ignored_reason: Some(reason),
            direct: false,
        },
        Err(error) => EmitReport {
            result: Err(error),
            resolved_agent: fallback_resolved_agent(agent, &env),
            ignored_reason: None,
            direct: false,
        },
    }
}

fn default_agent_from_env(env: &HookEnv) -> AgentSource {
    if env.gemini().is_some() && env.codex().is_none() {
        AgentSource::Gemini
    } else {
        AgentSource::Codex
    }
}

fn fallback_resolved_agent(agent: AgentArg, env: &HookEnv) -> Option<AgentSource> {
    agent.explicit().or_else(|| {
        if env.gemini().is_some() && env.codex().is_none() {
            Some(AgentSource::Gemini)
        } else if env.codex().is_some() && env.gemini().is_none() {
            Some(AgentSource::Codex)
        } else {
            None
        }
    })
}

fn default_agent_session_id(agent: AgentSource) -> &'static str {
    match agent {
        AgentSource::Codex => "codex-session",
        AgentSource::Gemini => "gemini-session",
    }
}
