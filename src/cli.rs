use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::core_state::{AgentSource, AlertKind, EventKind};

pub const DEFAULT_NAME: &str = "Ember";
pub const DEFAULT_COMPLETION_DURATION_SECS: u64 = 150;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "termibble",
    version,
    about = "Local-first terminal companion for AI coding agents"
)]
pub struct Cli {
    /// Mascot name stored in configuration and metadata.
    #[arg(long, global = true, default_value = "Ember")]
    pub name: String,

    /// Seconds to hold COMPLETED before automatically returning to IDLE.
    #[arg(
        long = "completion-duration",
        global = true,
        default_value_t = DEFAULT_COMPLETION_DURATION_SECS,
        value_name = "SECONDS",
        value_parser = parse_completion_duration
    )]
    pub completion_duration: u64,

    /// Color capability tier.
    #[arg(long, global = true, value_enum, default_value_t = ColorMode::Auto)]
    pub color: ColorMode,

    /// Graphics renderer protocol for Ember.
    #[arg(long, global = true, value_enum, default_value_t = RendererMode::Auto)]
    pub renderer: RendererMode,

    /// Force the compact 28x22-pixel (28x11-cell) mascot tier.
    #[arg(long, global = true)]
    pub compact: bool,

    /// Disable animation frame cycling.
    #[arg(long = "reduced-motion", global = true)]
    pub reduced_motion: bool,

    /// Select the IPC transport mode.
    #[arg(long, global = true, value_enum, default_value_t = IpcMode::Both)]
    pub ipc: IpcMode,

    /// Optional TOML configuration file.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Host the real interactive Codex CLI inside a PTY viewport with Ember docked beside it.
    ///
    /// All arguments after `codex` are forwarded to the real interactive
    /// `codex` CLI (never `codex app-server`). Ember's dock never overlaps
    /// Codex: `--dock auto` uses a full-size right dock at >= 100 columns and
    /// a compact bottom strip on narrower terminals. Press `Ctrl+Shift+Q` as
    /// the emergency detach hotkey; every other key (including `q` and
    /// `Ctrl+C`) is forwarded directly to Codex.
    Run {
        #[arg(value_enum, default_value_t = RunAgent::Codex)]
        agent: RunAgent,
        /// Where to dock Ember around the Codex PTY pane.
        #[arg(long, value_enum, default_value_t = DockMode::Auto)]
        dock: DockMode,
        /// Claim a specific Termibble runtime session id.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Override the sessions root directory used for endpoint discovery.
        #[arg(long = "runtime-dir", value_name = "DIR")]
        runtime_dir: Option<PathBuf>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Open the hook-driven companion watch strip.
    Watch {
        #[arg(long, value_enum, default_value_t = WatchAgent::Any)]
        agent: WatchAgent,
        /// Cycle Idle -> Working -> WaitingInput -> Error -> Completed -> Idle every 3 seconds.
        #[arg(long, alias = "cycle-states")]
        demo: bool,
        /// Claim a specific Termibble runtime session id.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Override the sessions root directory used for endpoint discovery.
        #[arg(long = "runtime-dir", value_name = "DIR")]
        runtime_dir: Option<PathBuf>,
    },
    /// Normalize a hook payload from stdin and forward it over IPC.
    Emit {
        #[arg(long, value_enum, default_value_t = AgentArg::Auto)]
        agent: AgentArg,
        /// Target a specific Termibble runtime session instead of latest.json.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
        /// Override the sessions root directory used for endpoint discovery.
        #[arg(long = "runtime-dir", value_name = "DIR")]
        runtime_dir: Option<PathBuf>,
        /// Emit a specific normalized event directly instead of reading stdin.
        #[arg(long, value_enum, conflicts_with = "state")]
        event: Option<EventArg>,
        /// Emit the canonical event for a mascot state instead of reading stdin.
        #[arg(long, value_enum, conflicts_with = "event")]
        state: Option<StateArg>,
        /// Alert kind for attention-bearing events.
        #[arg(long = "alert-kind", value_enum)]
        alert_kind: Option<AlertArg>,
        /// Agent session identifier included in the normalized event envelope.
        #[arg(long = "agent-session", value_name = "SESSION_ID")]
        agent_session: Option<String>,
        /// Sequence number for deduplication (defaults to current epoch milliseconds).
        #[arg(long)]
        seq: Option<u64>,
        /// Stdout payload for Gemini hook invocations: empty (default) or exact "{}".
        #[arg(long = "stdout", value_enum)]
        stdout: Option<StdoutMode>,
    },
    /// Install Termibble into a user-local directory and register it on PATH.
    Install {
        /// Override the user-local install directory.
        #[arg(long, value_name = "PATH")]
        dir: Option<PathBuf>,
        /// Copy the binary without modifying the user PATH.
        #[arg(long = "no-path")]
        no_path: bool,
        /// Replace an existing installation even if it is read-only.
        #[arg(long)]
        force: bool,
    },
    /// Remove the global Termibble binary and its managed PATH entry.
    Uninstall {
        /// Override the user-local install directory.
        #[arg(long, value_name = "PATH")]
        dir: Option<PathBuf>,
        /// Remove the binary but leave the user PATH untouched.
        #[arg(long = "keep-path")]
        keep_path: bool,
    },
    /// Report terminal, agent, and IPC diagnostics.
    Doctor {
        /// Override the sessions root directory used for diagnostics.
        #[arg(long = "runtime-dir", value_name = "DIR")]
        runtime_dir: Option<PathBuf>,
        /// Emit machine-readable JSON diagnostics.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunAgent {
    Codex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum DockMode {
    #[default]
    Auto,
    Right,
    Bottom,
    Top,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WatchAgent {
    Any,
    Codex,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum AgentArg {
    #[default]
    Auto,
    Codex,
    Gemini,
}

impl AgentArg {
    pub const fn explicit(self) -> Option<AgentSource> {
        match self {
            Self::Auto => None,
            Self::Codex => Some(AgentSource::Codex),
            Self::Gemini => Some(AgentSource::Gemini),
        }
    }
}

impl From<AgentArg> for AgentSource {
    fn from(value: AgentArg) -> Self {
        match value {
            AgentArg::Auto => Self::Codex,
            AgentArg::Codex => Self::Codex,
            AgentArg::Gemini => Self::Gemini,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum StdoutMode {
    #[default]
    Empty,
    Json,
}

impl StdoutMode {
    pub const ENV_VAR: &'static str = "TERMIBBLE_EMIT_STDOUT";

    pub fn from_env() -> Option<Self> {
        let raw = std::env::var(Self::ENV_VAR).ok()?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "json" | "object" | "{}" => Some(Self::Json),
            "empty" | "none" => Some(Self::Empty),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EventArg {
    #[value(name = "session_started", alias = "session-started")]
    SessionStarted,
    #[value(name = "task_started", alias = "task-started")]
    TaskStarted,
    #[value(name = "activity_heartbeat", alias = "activity-heartbeat")]
    ActivityHeartbeat,
    #[value(name = "subagent_started", alias = "subagent-started")]
    SubagentStarted,
    #[value(name = "subagent_stopped", alias = "subagent-stopped")]
    SubagentStopped,
    #[value(name = "attention_needed", alias = "attention-needed")]
    AttentionNeeded,
    #[value(name = "attention_resolved", alias = "attention-resolved")]
    AttentionResolved,
    #[value(name = "task_completed", alias = "task-completed")]
    TaskCompleted,
    #[value(name = "task_cancelled", alias = "task-cancelled")]
    TaskCancelled,
    #[value(name = "task_failed", alias = "task-failed")]
    TaskFailed,
    #[value(name = "session_ended", alias = "session-ended")]
    SessionEnded,
}

impl From<EventArg> for EventKind {
    fn from(value: EventArg) -> Self {
        match value {
            EventArg::SessionStarted => Self::SessionStarted,
            EventArg::TaskStarted => Self::TaskStarted,
            EventArg::ActivityHeartbeat => Self::ActivityHeartbeat,
            EventArg::SubagentStarted => Self::SubagentStarted,
            EventArg::SubagentStopped => Self::SubagentStopped,
            EventArg::AttentionNeeded => Self::AttentionNeeded,
            EventArg::AttentionResolved => Self::AttentionResolved,
            EventArg::TaskCompleted => Self::TaskCompleted,
            EventArg::TaskCancelled => Self::TaskCancelled,
            EventArg::TaskFailed => Self::TaskFailed,
            EventArg::SessionEnded => Self::SessionEnded,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StateArg {
    Idle,
    Working,
    Completed,
    #[value(name = "waiting_input", alias = "waiting-input")]
    WaitingInput,
    Error,
}

impl StateArg {
    pub const fn to_event_parts(self) -> (EventKind, Option<AlertKind>) {
        match self {
            Self::Idle => (EventKind::TaskCancelled, None),
            Self::Working => (EventKind::TaskStarted, None),
            Self::Completed => (EventKind::TaskCompleted, None),
            Self::WaitingInput => (EventKind::AttentionNeeded, Some(AlertKind::Input)),
            Self::Error => (EventKind::TaskFailed, Some(AlertKind::Error)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AlertArg {
    Input,
    Error,
}

impl From<AlertArg> for AlertKind {
    fn from(value: AlertArg) -> Self {
        match value {
            AlertArg::Input => Self::Input,
            AlertArg::Error => Self::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorMode {
    Auto,
    #[value(name = "truecolor")]
    #[serde(rename = "truecolor")]
    TrueColor,
    #[value(name = "256")]
    #[serde(rename = "256")]
    Ansi256,
    #[value(name = "16")]
    #[serde(rename = "16")]
    Ansi16,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RendererMode {
    #[default]
    Auto,
    Sixel,
    Kitty,
    #[value(name = "iterm2")]
    Iterm2,
    #[value(name = "halfblock")]
    HalfBlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IpcMode {
    Both,
    Tcp,
    Jsonl,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub name: Option<String>,
    pub completion_duration: Option<u64>,
    pub color: Option<ColorMode>,
    pub renderer: Option<RendererMode>,
    pub compact: Option<bool>,
    pub reduced_motion: Option<bool>,
    pub ipc: Option<IpcMode>,
}

impl FileConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(input)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CliOverrides {
    pub name: bool,
    pub completion_duration: bool,
    pub color: bool,
    pub renderer: bool,
    pub compact: bool,
    pub reduced_motion: bool,
    pub ipc: bool,
}

impl CliOverrides {
    pub fn from_matches(matches: &ArgMatches) -> Self {
        Self {
            name: is_command_line(matches, "name"),
            completion_duration: is_command_line(matches, "completion_duration"),
            color: is_command_line(matches, "color"),
            renderer: is_command_line(matches, "renderer"),
            compact: is_command_line(matches, "compact"),
            reduced_motion: is_command_line(matches, "reduced_motion"),
            ipc: is_command_line(matches, "ipc"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub name: String,
    pub completion_duration: u64,
    pub color: ColorMode,
    pub renderer: RendererMode,
    pub compact: bool,
    pub reduced_motion: bool,
    pub ipc: IpcMode,
}

impl ResolvedConfig {
    pub fn resolve(cli: &Cli, overrides: &CliOverrides, file: Option<&FileConfig>) -> Self {
        Self {
            name: if overrides.name {
                cli.name.clone()
            } else {
                file.and_then(|config| config.name.clone())
                    .unwrap_or_else(|| cli.name.clone())
            },
            completion_duration: if overrides.completion_duration {
                cli.completion_duration
            } else {
                file.and_then(|config| config.completion_duration)
                    .unwrap_or(cli.completion_duration)
            },
            color: if overrides.color {
                cli.color
            } else {
                file.and_then(|config| config.color).unwrap_or(cli.color)
            },
            renderer: if overrides.renderer {
                cli.renderer
            } else {
                file.and_then(|config| config.renderer)
                    .unwrap_or(cli.renderer)
            },
            compact: if overrides.compact {
                cli.compact
            } else {
                file.and_then(|config| config.compact)
                    .unwrap_or(cli.compact)
            },
            reduced_motion: if overrides.reduced_motion {
                cli.reduced_motion
            } else {
                file.and_then(|config| config.reduced_motion)
                    .unwrap_or(cli.reduced_motion)
            },
            ipc: if overrides.ipc {
                cli.ipc
            } else {
                file.and_then(|config| config.ipc).unwrap_or(cli.ipc)
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedCli {
    pub cli: Cli,
    pub overrides: CliOverrides,
}

impl ParsedCli {
    pub fn parse() -> Self {
        let args = normalize_cli_args(std::env::args_os().collect());
        Self::try_parse_from(args).unwrap_or_else(|error| error.exit())
    }

    pub fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let args = normalize_cli_args(itr.into_iter().map(Into::into).collect());
        let matches = Cli::command().try_get_matches_from(args)?;
        let overrides = CliOverrides::from_matches(&matches);
        let cli = Cli::from_arg_matches(&matches)?;
        Ok(Self { cli, overrides })
    }
}

/// `run` forwards every argument after `codex` to the real CLI, including
/// hyphenated flags. Lift Termibble's own `--dock` flag ahead of the positional
/// agent so both `termibble run --dock right codex` and
/// `termibble run codex --dock right` behave identically.
fn normalize_cli_args(mut args: Vec<OsString>) -> Vec<OsString> {
    let Some(run_index) = args.iter().position(|arg| arg == "run") else {
        return args;
    };
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .filter(|index| *index > run_index);
    let search_end = separator.unwrap_or(args.len());

    let mut lifted_tokens = Vec::new();
    let mut kept = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        if index > run_index && index < search_end {
            let text = args[index].to_string_lossy();
            if (text == "--dock" || text == "--renderer") && index + 1 < search_end {
                lifted_tokens.push(args[index].clone());
                lifted_tokens.push(args[index + 1].clone());
                index += 2;
                continue;
            }
            if text.starts_with("--dock=") || text.starts_with("--renderer=") {
                lifted_tokens.push(args[index].clone());
                index += 1;
                continue;
            }
        }
        kept.push(args[index].clone());
        index += 1;
    }
    if !lifted_tokens.is_empty() {
        let insert_at = run_index + 1;
        kept.splice(insert_at..insert_at, lifted_tokens);
    }
    args = kept;
    args
}

pub fn load_config_file(path: impl AsRef<Path>) -> Result<FileConfig, Box<dyn Error>> {
    let contents = fs::read_to_string(path.as_ref())?;
    Ok(FileConfig::from_toml_str(&contents)?)
}

fn parse_completion_duration(raw: &str) -> Result<u64, String> {
    let seconds = raw
        .parse::<u64>()
        .map_err(|_| "completion duration must be a positive integer".to_owned())?;
    if seconds == 0 {
        return Err("completion duration must be greater than zero".to_owned());
    }
    Ok(seconds)
}

fn is_command_line(matches: &ArgMatches, id: &str) -> bool {
    matches.value_source(id) == Some(ValueSource::CommandLine)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_subcommands() {
        let parsed = ParsedCli::try_parse_from(["termibble", "doctor"]).expect("valid CLI");
        assert_eq!(parsed.cli.name, DEFAULT_NAME);
        assert_eq!(
            parsed.cli.completion_duration,
            DEFAULT_COMPLETION_DURATION_SECS
        );
        assert_eq!(parsed.cli.color, ColorMode::Auto);
        assert_eq!(parsed.cli.renderer, RendererMode::Auto);
        assert!(!parsed.cli.compact);
        assert!(!parsed.cli.reduced_motion);
        assert_eq!(parsed.cli.ipc, IpcMode::Both);
        assert!(matches!(parsed.cli.command, Command::Doctor { .. }));
    }

    #[test]
    fn config_file_values_are_overridden_by_explicit_cli_flags() {
        let file = FileConfig {
            name: Some("FileFox".to_owned()),
            completion_duration: Some(90),
            color: Some(ColorMode::Ansi16),
            renderer: Some(RendererMode::Kitty),
            compact: Some(true),
            reduced_motion: Some(true),
            ipc: Some(IpcMode::Jsonl),
        };
        let parsed = ParsedCli::try_parse_from([
            "termibble",
            "--name",
            "CliFox",
            "--completion-duration",
            "30",
            "watch",
            "--agent",
            "gemini",
        ])
        .expect("valid CLI");

        let resolved = ResolvedConfig::resolve(&parsed.cli, &parsed.overrides, Some(&file));
        assert_eq!(resolved.name, "CliFox");
        assert_eq!(resolved.completion_duration, 30);
        assert_eq!(resolved.color, ColorMode::Ansi16);
        assert_eq!(resolved.renderer, RendererMode::Kitty);
        assert!(resolved.compact);
        assert!(resolved.reduced_motion);
        assert_eq!(resolved.ipc, IpcMode::Jsonl);
    }

    #[test]
    fn parses_all_command_shapes() {
        let run = ParsedCli::try_parse_from(["termibble", "run", "codex", "--model", "test"])
            .expect("valid run");
        assert!(matches!(
            run.cli.command,
            Command::Run {
                agent: RunAgent::Codex,
                ..
            }
        ));

        let run_with_session = ParsedCli::try_parse_from([
            "termibble",
            "run",
            "--session",
            "run-session",
            "--runtime-dir",
            "C:\\tmp\\termibble",
            "codex",
            "--model",
            "test",
        ])
        .expect("valid run with session overrides");
        match run_with_session.cli.command {
            Command::Run {
                agent,
                dock,
                session,
                runtime_dir,
                args,
            } => {
                assert_eq!(agent, RunAgent::Codex);
                assert_eq!(dock, DockMode::Auto);
                assert_eq!(session.as_deref(), Some("run-session"));
                assert_eq!(runtime_dir, Some(PathBuf::from("C:\\tmp\\termibble")));
                assert_eq!(args, vec!["--model".to_owned(), "test".to_owned()]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        for (spelling, expected) in [
            ("auto", DockMode::Auto),
            ("right", DockMode::Right),
            ("bottom", DockMode::Bottom),
            ("top", DockMode::Top),
        ] {
            let parsed =
                ParsedCli::try_parse_from(["termibble", "run", "codex", "--dock", spelling])
                    .expect("valid dock mode");
            match parsed.cli.command {
                Command::Run { dock, .. } => assert_eq!(dock, expected),
                other => panic!("unexpected command: {other:?}"),
            }
        }

        for (spelling, expected) in [
            ("auto", RendererMode::Auto),
            ("sixel", RendererMode::Sixel),
            ("kitty", RendererMode::Kitty),
            ("iterm2", RendererMode::Iterm2),
            ("halfblock", RendererMode::HalfBlock),
        ] {
            let parsed = ParsedCli::try_parse_from([
                "termibble",
                "run",
                "codex",
                "--renderer",
                spelling,
                "--model",
                "test",
            ])
            .expect("valid renderer mode");
            assert_eq!(parsed.cli.renderer, expected);
            match parsed.cli.command {
                Command::Run { args, .. } => {
                    assert_eq!(args, vec!["--model".to_owned(), "test".to_owned()])
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }

        let watch = ParsedCli::try_parse_from([
            "termibble",
            "watch",
            "--agent",
            "gemini",
            "--session",
            "watch-session",
            "--runtime-dir",
            "watch-root",
        ])
        .expect("valid watch with session overrides");
        match watch.cli.command {
            Command::Watch {
                agent,
                demo,
                session,
                runtime_dir,
            } => {
                assert_eq!(agent, WatchAgent::Gemini);
                assert!(!demo);
                assert_eq!(session.as_deref(), Some("watch-session"));
                assert_eq!(runtime_dir, Some(PathBuf::from("watch-root")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        for spelling in ["--demo", "--cycle-states"] {
            let watch_demo = ParsedCli::try_parse_from(["termibble", "watch", spelling])
                .expect("valid watch demo flag");
            assert!(matches!(
                watch_demo.cli.command,
                Command::Watch { demo: true, .. }
            ));
        }

        let emit =
            ParsedCli::try_parse_from(["termibble", "emit", "--agent", "gemini"]).expect("valid");
        assert!(matches!(
            emit.cli.command,
            Command::Emit {
                agent: AgentArg::Gemini,
                ..
            }
        ));

        let install = ParsedCli::try_parse_from([
            "termibble",
            "install",
            "--dir",
            "custom-bin",
            "--no-path",
            "--force",
        ])
        .expect("valid install");
        match install.cli.command {
            Command::Install {
                dir,
                no_path,
                force,
            } => {
                assert_eq!(dir, Some(PathBuf::from("custom-bin")));
                assert!(no_path);
                assert!(force);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let uninstall = ParsedCli::try_parse_from([
            "termibble",
            "uninstall",
            "--dir",
            "custom-bin",
            "--keep-path",
        ])
        .expect("valid uninstall");
        match uninstall.cli.command {
            Command::Uninstall { dir, keep_path } => {
                assert_eq!(dir, Some(PathBuf::from("custom-bin")));
                assert!(keep_path);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_emit_sender_flags_and_value_aliases() {
        let parsed = ParsedCli::try_parse_from([
            "termibble",
            "--ipc",
            "jsonl",
            "emit",
            "--agent",
            "codex",
            "--session",
            "termibble-1",
            "--runtime-dir",
            "C:\\tmp\\termibble",
            "--state",
            "waiting-input",
            "--alert-kind",
            "error",
            "--agent-session",
            "coder-1",
            "--seq",
            "77",
        ])
        .expect("valid emit");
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
                assert_eq!(agent, AgentArg::Codex);
                assert_eq!(session.as_deref(), Some("termibble-1"));
                assert_eq!(runtime_dir, Some(PathBuf::from("C:\\tmp\\termibble")));
                assert_eq!(event, None);
                assert_eq!(state, Some(StateArg::WaitingInput));
                assert_eq!(alert_kind, Some(AlertArg::Error));
                assert_eq!(agent_session.as_deref(), Some("coder-1"));
                assert_eq!(seq, Some(77));
                assert_eq!(stdout, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert_eq!(parsed.cli.ipc, IpcMode::Jsonl);

        let auto = ParsedCli::try_parse_from([
            "termibble",
            "emit",
            "--stdout",
            "json",
            "--event",
            "task_started",
        ])
        .expect("omitted agent defaults to auto");
        assert!(matches!(
            auto.cli.command,
            Command::Emit {
                agent: AgentArg::Auto,
                stdout: Some(StdoutMode::Json),
                ..
            }
        ));

        let snake = ParsedCli::try_parse_from([
            "termibble",
            "emit",
            "--agent",
            "gemini",
            "--event",
            "task_started",
        ])
        .expect("snake_case event alias");
        assert!(matches!(
            snake.cli.command,
            Command::Emit {
                event: Some(EventArg::TaskStarted),
                state: None,
                ..
            }
        ));
        let converted: EventKind = EventArg::TaskStarted.into();
        assert_eq!(converted, EventKind::TaskStarted);
        assert_eq!(
            StateArg::Error.to_event_parts(),
            (EventKind::TaskFailed, Some(AlertKind::Error))
        );

        assert!(
            ParsedCli::try_parse_from([
                "termibble",
                "emit",
                "--agent",
                "codex",
                "--event",
                "task_started",
                "--state",
                "working",
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_toml_config_and_value_enum_spellings() {
        let file = FileConfig::from_toml_str(
            r#"
name = "ConfigFox"
completion_duration = 42
color = "256"
renderer = "sixel"
compact = true
reduced_motion = true
ipc = "jsonl"
"#,
        )
        .expect("valid config");

        assert_eq!(file.name.as_deref(), Some("ConfigFox"));
        assert_eq!(file.completion_duration, Some(42));
        assert_eq!(file.color, Some(ColorMode::Ansi256));
        assert_eq!(file.renderer, Some(RendererMode::Sixel));
        assert_eq!(file.compact, Some(true));
        assert_eq!(file.reduced_motion, Some(true));
        assert_eq!(file.ipc, Some(IpcMode::Jsonl));

        let parsed = ParsedCli::try_parse_from(["termibble", "--color", "256", "doctor"])
            .expect("valid color value");
        assert_eq!(parsed.cli.color, ColorMode::Ansi256);
        let parsed =
            ParsedCli::try_parse_from(["termibble", "run", "--renderer=halfblock", "codex"])
                .expect("valid renderer spelling");
        assert_eq!(parsed.cli.renderer, RendererMode::HalfBlock);

        let doctor = ParsedCli::try_parse_from([
            "termibble",
            "doctor",
            "--json",
            "--runtime-dir",
            "doctor-root",
        ])
        .expect("valid doctor flags");
        match doctor.cli.command {
            Command::Doctor { runtime_dir, json } => {
                assert_eq!(runtime_dir, Some(PathBuf::from("doctor-root")));
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
