use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::core_state::AgentSource;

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

    /// Force the compact 3-row mascot tier.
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
    /// Launch the Codex Option Alpha frontend.
    Run {
        #[arg(value_enum, default_value_t = RunAgent::Codex)]
        agent: RunAgent,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Open the hook-driven companion watch strip.
    Watch {
        #[arg(long, value_enum, default_value_t = WatchAgent::Any)]
        agent: WatchAgent,
    },
    /// Normalize a hook payload from stdin and forward it over IPC.
    Emit {
        #[arg(long, value_enum)]
        agent: AgentArg,
    },
    /// Report terminal, agent, and IPC diagnostics.
    Doctor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RunAgent {
    Codex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WatchAgent {
    Any,
    Codex,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentArg {
    Codex,
    Gemini,
}

impl From<AgentArg> for AgentSource {
    fn from(value: AgentArg) -> Self {
        match value {
            AgentArg::Codex => Self::Codex,
            AgentArg::Gemini => Self::Gemini,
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
        let matches = Cli::command().get_matches();
        let overrides = CliOverrides::from_matches(&matches);
        let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
        Self { cli, overrides }
    }

    pub fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let matches = Cli::command().try_get_matches_from(itr)?;
        let overrides = CliOverrides::from_matches(&matches);
        let cli = Cli::from_arg_matches(&matches)?;
        Ok(Self { cli, overrides })
    }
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
        assert!(!parsed.cli.compact);
        assert!(!parsed.cli.reduced_motion);
        assert_eq!(parsed.cli.ipc, IpcMode::Both);
        assert!(matches!(parsed.cli.command, Command::Doctor));
    }

    #[test]
    fn config_file_values_are_overridden_by_explicit_cli_flags() {
        let file = FileConfig {
            name: Some("FileFox".to_owned()),
            completion_duration: Some(90),
            color: Some(ColorMode::Ansi16),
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

        let emit =
            ParsedCli::try_parse_from(["termibble", "emit", "--agent", "gemini"]).expect("valid");
        assert!(matches!(
            emit.cli.command,
            Command::Emit {
                agent: AgentArg::Gemini
            }
        ));
    }

    #[test]
    fn parses_toml_config_and_value_enum_spellings() {
        let file = FileConfig::from_toml_str(
            r#"
name = "ConfigFox"
completion_duration = 42
color = "256"
compact = true
reduced_motion = true
ipc = "jsonl"
"#,
        )
        .expect("valid config");

        assert_eq!(file.name.as_deref(), Some("ConfigFox"));
        assert_eq!(file.completion_duration, Some(42));
        assert_eq!(file.color, Some(ColorMode::Ansi256));
        assert_eq!(file.compact, Some(true));
        assert_eq!(file.reduced_motion, Some(true));
        assert_eq!(file.ipc, Some(IpcMode::Jsonl));

        let parsed = ParsedCli::try_parse_from(["termibble", "--color", "256", "doctor"])
            .expect("valid color value");
        assert_eq!(parsed.cli.color, ColorMode::Ansi256);
    }
}
