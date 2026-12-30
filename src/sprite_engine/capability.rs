use crate::cli::{ColorMode, RendererMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorTier {
    TrueColor,
    Ansi256,
    Ansi16,
    NoColor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsProtocol {
    Sixel,
    Kitty,
    Iterm2,
    HalfBlock,
}

impl GraphicsProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sixel => "sixel",
            Self::Kitty => "kitty",
            Self::Iterm2 => "iterm2",
            Self::HalfBlock => "halfblock",
        }
    }

    pub const fn supports_graphics(self) -> bool {
        !matches!(self, Self::HalfBlock)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostPlatform {
    Windows,
    Unix,
    #[default]
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalEnv {
    pub platform: HostPlatform,
    pub no_color: bool,
    pub term: Option<String>,
    pub colorterm: Option<String>,
    pub term_program: Option<String>,
    pub windows_terminal: bool,
    pub windows_vt_aware: bool,
    pub kitty_window_id: bool,
}

impl TerminalEnv {
    pub fn from_process() -> Self {
        let platform = if cfg!(windows) {
            HostPlatform::Windows
        } else if cfg!(unix) {
            HostPlatform::Unix
        } else {
            HostPlatform::Other
        };

        Self::from_lookup(|key| std::env::var(key).ok(), platform)
    }

    pub fn from_lookup<F>(lookup: F, platform: HostPlatform) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let normalized = |key: &str| {
            lookup(key)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };

        let no_color = lookup("NO_COLOR").is_some_and(|value| !value.is_empty());
        let term = normalized("TERM");
        let colorterm = normalized("COLORTERM");
        let term_program = normalized("TERM_PROGRAM");
        let kitty_window_id = lookup("KITTY_WINDOW_ID").is_some_and(|value| !value.is_empty());

        let wt_session = lookup("WT_SESSION").is_some_and(|value| !value.is_empty());
        let conemu_ansi =
            lookup("ConEmuANSI").is_some_and(|value| value.eq_ignore_ascii_case("ON"));
        let ansicon = lookup("ANSICON").is_some_and(|value| !value.is_empty());
        let term_program_indicates_vt = term_program
            .as_deref()
            .is_some_and(known_vt_terminal_program);
        let term_indicates_vt = term
            .as_deref()
            .is_some_and(|value| !value.eq_ignore_ascii_case("dumb"));

        let windows_terminal = platform == HostPlatform::Windows && wt_session;
        let windows_vt_aware = platform == HostPlatform::Windows
            && (windows_terminal
                || conemu_ansi
                || ansicon
                || term_program_indicates_vt
                || term_indicates_vt);

        Self {
            platform,
            no_color,
            term,
            colorterm,
            term_program,
            windows_terminal,
            windows_vt_aware,
            kitty_window_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCapabilities {
    pub color_tier: ColorTier,
    pub synchronized_output: bool,
}

pub fn detect_capabilities(color_override: ColorMode) -> TerminalCapabilities {
    let env = TerminalEnv::from_process();
    detect_capabilities_with_env(&env, color_override)
}

pub fn detect_capabilities_with_env(
    env: &TerminalEnv,
    color_override: ColorMode,
) -> TerminalCapabilities {
    let color_tier = detect_color_tier_with_env(env, color_override);
    TerminalCapabilities {
        color_tier,
        synchronized_output: supports_synchronized_output_with_env(env, color_tier),
    }
}

pub fn detect_color_tier(color_override: ColorMode) -> ColorTier {
    let env = TerminalEnv::from_process();
    detect_color_tier_with_env(&env, color_override)
}

pub fn detect_graphics_protocol(mode: RendererMode) -> GraphicsProtocol {
    let env = TerminalEnv::from_process();
    detect_graphics_protocol_with_env(&env, mode)
}

pub fn detect_graphics_protocol_with_env(
    env: &TerminalEnv,
    mode: RendererMode,
) -> GraphicsProtocol {
    match mode {
        RendererMode::HalfBlock => return GraphicsProtocol::HalfBlock,
        RendererMode::Sixel => return GraphicsProtocol::Sixel,
        RendererMode::Kitty => return GraphicsProtocol::Kitty,
        RendererMode::Iterm2 => return GraphicsProtocol::Iterm2,
        RendererMode::Auto => {}
    }

    if env.no_color || term_is_dumb(env) {
        return GraphicsProtocol::HalfBlock;
    }
    let term = env.term.as_deref().unwrap_or_default().to_ascii_lowercase();
    let program = env
        .term_program
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();

    if env.kitty_window_id || term.contains("kitty") || program.contains("kitty") {
        return GraphicsProtocol::Kitty;
    }
    if program.contains("ghostty") || term.contains("ghostty") {
        return GraphicsProtocol::Kitty;
    }
    if program.contains("iterm") {
        return GraphicsProtocol::Iterm2;
    }
    if env.windows_terminal
        || term.contains("sixel")
        || program.contains("wezterm")
        || program.contains("mlterm")
        || program.contains("foot")
        || term.contains("foot")
    {
        return GraphicsProtocol::Sixel;
    }
    GraphicsProtocol::HalfBlock
}

pub fn detect_color_tier_with_env(env: &TerminalEnv, color_override: ColorMode) -> ColorTier {
    match color_override {
        ColorMode::TrueColor => return ColorTier::TrueColor,
        ColorMode::Ansi256 => return ColorTier::Ansi256,
        ColorMode::Ansi16 => return ColorTier::Ansi16,
        ColorMode::None => return ColorTier::NoColor,
        ColorMode::Auto => {}
    }

    if env.no_color || term_is_dumb(env) {
        return ColorTier::NoColor;
    }

    if env
        .colorterm
        .as_deref()
        .is_some_and(|value| contains_any_ci(value, &["truecolor", "24bit"]))
        || env
            .term
            .as_deref()
            .is_some_and(|value| contains_any_ci(value, &["truecolor", "24bit"]))
    {
        return ColorTier::TrueColor;
    }

    if env.platform == HostPlatform::Windows && env.windows_terminal {
        return ColorTier::TrueColor;
    }

    if env
        .term
        .as_deref()
        .is_some_and(|value| contains_any_ci(value, &["256color"]))
    {
        return ColorTier::Ansi256;
    }

    if env.platform == HostPlatform::Windows && env.windows_vt_aware && env.colorterm.is_some() {
        return ColorTier::Ansi256;
    }

    if env.colorterm.is_some()
        || env
            .term
            .as_deref()
            .is_some_and(|value| contains_any_ci(value, &["color"]))
        || env.windows_vt_aware
    {
        return ColorTier::Ansi16;
    }

    ColorTier::Ansi16
}

pub fn supports_synchronized_output_with_env(env: &TerminalEnv, color_tier: ColorTier) -> bool {
    if color_tier == ColorTier::NoColor || term_is_dumb(env) {
        return false;
    }

    if env.platform == HostPlatform::Windows && env.windows_terminal {
        return true;
    }

    env.term_program
        .as_deref()
        .is_some_and(known_synchronized_output_terminal)
        || env
            .term
            .as_deref()
            .is_some_and(known_synchronized_output_terminal)
}

fn term_is_dumb(env: &TerminalEnv) -> bool {
    env.term
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("dumb"))
}

fn contains_any_ci(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

fn known_vt_terminal_program(program: &str) -> bool {
    contains_any_ci(
        program,
        &[
            "windows terminal",
            "windows_terminal",
            "vscode",
            "wezterm",
            "conemu",
            "mintty",
            "alacritty",
            "hyper",
            "tabby",
        ],
    )
}

fn known_synchronized_output_terminal(terminal: &str) -> bool {
    contains_any_ci(terminal, &["wezterm", "ghostty", "kitty", "foot"])
}
