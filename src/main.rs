use std::error::Error;
use std::io;
use std::path::PathBuf;

use termibble::cli::{
    AgentArg, AlertArg, Command, EventArg, IpcMode, ParsedCli, ResolvedConfig, StateArg,
    load_config_file,
};
use termibble::core_state::{AgentSource, AlertKind};
use termibble::ipc_bus::EmitOutcome;
use termibble::ipc_bus::TransportMode;
use termibble::ipc_bus::emit::{
    EmitOptions, MAX_HOOK_STDIN_BYTES, build_direct_event, debug_enabled_from_env, emit_event,
    prepare_event_from_payload, read_stdin_bounded,
};
use termibble::ipc_bus::protocol::{IpcError, validate_session_id};
use termibble::ipc_bus::session::now_unix_ms;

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
        } => {
            let result = emit_command(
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
            if debug_enabled_from_env() {
                match &result {
                    Ok(outcome) => eprintln!("termibble emit: {outcome:?}"),
                    Err(error) => eprintln!("termibble emit: {error}"),
                }
            }
            // Hook-safety contract: emit always exits 0 and writes nothing to stdout.
            let _ = result;
            Ok(0)
        }
        _ => Ok(0),
    }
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
) -> Result<EmitOutcome, IpcError> {
    let agent_source: AgentSource = agent.into();
    let transport: TransportMode = ipc.into();
    let options = EmitOptions::new(agent_source, transport)
        .with_session_override(session)
        .with_sessions_root(runtime_dir);
    let now_ms = now_unix_ms();

    if event_arg.is_some() || state_arg.is_some() {
        let (event_kind, default_alert) = if let Some(event_arg) = event_arg {
            (event_arg.into(), None)
        } else {
            state_arg
                .map(StateArg::to_event_parts)
                .unwrap_or((termibble::core_state::EventKind::TaskStarted, None))
        };
        let alert_kind = alert_arg.map(AlertKind::from).or(default_alert);
        let session_id = agent_session
            .or_else(|| agent_env_session_id(agent_source))
            .unwrap_or_else(|| default_agent_session_id(agent_source).to_owned());
        let event = build_direct_event(
            agent_source,
            &session_id,
            seq.unwrap_or(now_ms),
            event_kind,
            alert_kind,
        )?;
        emit_event(&options, &event)
    } else {
        let mut reader = io::stdin().lock();
        let bytes = read_stdin_bounded(&mut reader, MAX_HOOK_STDIN_BYTES)?;
        let fallback = agent_session
            .clone()
            .or_else(|| agent_env_session_id(agent_source));
        let mut event =
            prepare_event_from_payload(agent_source, &bytes, now_ms, fallback.as_deref())?;
        if let Some(override_session) = &agent_session {
            validate_session_id(override_session)?;
            event.session_id = override_session.clone();
        }
        emit_event(&options, &event)
    }
}

fn agent_env_session_id(agent: AgentSource) -> Option<String> {
    let keys: &[&str] = match agent {
        AgentSource::Codex => &["CODEX_SESSION_ID", "CODEX_THREAD_ID"],
        AgentSource::Gemini => &["GEMINI_SESSION_ID"],
    };
    for key in keys {
        if let Ok(value) = std::env::var(key)
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    None
}

fn default_agent_session_id(agent: AgentSource) -> &'static str {
    match agent {
        AgentSource::Codex => "codex-session",
        AgentSource::Gemini => "gemini-session",
    }
}
