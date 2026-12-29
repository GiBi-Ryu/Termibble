pub mod capability;
pub mod frames;
pub mod palette;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Color;
use ratatui::widgets::Widget;

use crate::core_state::{AlertKind, PetState};
pub use capability::{
    ColorTier, HostPlatform, TerminalCapabilities, TerminalEnv, detect_capabilities,
    detect_capabilities_with_env, detect_color_tier, detect_color_tier_with_env,
    supports_synchronized_output_with_env,
};
pub use frames::{
    EmberFrame, FrameError, SpriteTier, TokenGrid, compact_grid, frame, frame_count, frames_for,
    minimal_badge, select_tier, standard_grid,
};
pub use palette::PixelToken;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledCell {
    pub symbol: String,
    pub fg: Color,
    pub bg: Color,
}

impl StyledCell {
    fn new(symbol: impl Into<String>, fg: Color, bg: Color) -> Self {
        Self {
            symbol: symbol.into(),
            fg,
            bg,
        }
    }
}

pub fn pack_pixel_pair(top: PixelToken, bottom: PixelToken, color_tier: ColorTier) -> StyledCell {
    if color_tier == ColorTier::NoColor {
        let selected = if top == PixelToken::Transparent {
            bottom
        } else {
            top
        };
        return StyledCell::new(
            selected.no_color_char().to_string(),
            Color::Reset,
            Color::Reset,
        );
    }

    let (symbol, foreground, background) = match (top, bottom) {
        (PixelToken::Transparent, PixelToken::Transparent) => {
            (" ", PixelToken::Transparent, PixelToken::Transparent)
        }
        (upper, lower) if upper == lower => ("█", upper, PixelToken::Transparent),
        (upper, PixelToken::Transparent) => ("▀", upper, PixelToken::Transparent),
        (PixelToken::Transparent, lower) => ("▄", lower, PixelToken::Transparent),
        (upper, lower) => ("▀", upper, lower),
    };

    StyledCell::new(
        symbol,
        foreground.color(color_tier),
        background.color(color_tier),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmberSprite {
    frame: EmberFrame,
    color_tier: ColorTier,
}

impl EmberSprite {
    pub fn new(
        state: PetState,
        frame_index: usize,
        tier: SpriteTier,
        color_tier: ColorTier,
    ) -> Option<Self> {
        frame(state, tier, frame_index).map(|frame| Self { frame, color_tier })
    }

    pub fn from_frame(frame: EmberFrame, color_tier: ColorTier) -> Self {
        Self { frame, color_tier }
    }

    pub fn frame(&self) -> &EmberFrame {
        &self.frame
    }

    pub const fn color_tier(&self) -> ColorTier {
        self.color_tier
    }

    pub const fn cell_size(&self) -> (u16, u16) {
        self.frame.cell_footprint()
    }

    pub fn render_cells(&self) -> Vec<Vec<StyledCell>> {
        match self.frame.tier {
            SpriteTier::Hidden => Vec::new(),
            SpriteTier::Minimal => self.render_minimal_cells(),
            SpriteTier::Standard | SpriteTier::Compact => self.render_pixel_cells(),
        }
    }

    pub fn serialize_rows_plain(&self) -> Vec<String> {
        self.render_cells()
            .into_iter()
            .map(|row| row.into_iter().map(|cell| cell.symbol).collect())
            .collect()
    }

    pub fn serialize_rows_ansi(&self) -> Vec<String> {
        let rows = self.render_cells();
        if self.color_tier == ColorTier::NoColor {
            return rows
                .into_iter()
                .map(|row| row.into_iter().map(|cell| cell.symbol).collect())
                .collect();
        }

        rows.into_iter()
            .map(|row| serialize_ansi_row(&row))
            .collect()
    }

    fn render_minimal_cells(&self) -> Vec<Vec<StyledCell>> {
        let badge = self.frame.badge.as_deref().unwrap_or_default();
        let accent = minimal_accent(self.frame.state).color(self.color_tier);
        let mut symbols = badge.chars().collect::<Vec<_>>();
        symbols.truncate(frames::MINIMAL_CELL_WIDTH as usize);
        symbols.resize(frames::MINIMAL_CELL_WIDTH as usize, ' ');

        let row = symbols
            .into_iter()
            .map(|symbol| {
                let foreground = if symbol == ' ' { Color::Reset } else { accent };
                StyledCell::new(symbol.to_string(), foreground, Color::Reset)
            })
            .collect();
        vec![row]
    }

    fn render_pixel_cells(&self) -> Vec<Vec<StyledCell>> {
        let grid = &self.frame.grid;
        let cell_height = grid.height() / 2;
        let indicator_cell = self.frame.indicator_cell();
        let indicator_token = self.frame.indicator.map(|kind| match kind {
            AlertKind::Input => PixelToken::Golden,
            AlertKind::Error => PixelToken::Red,
        });

        let mut rows = Vec::with_capacity(cell_height);
        for cell_y in 0..cell_height {
            let mut row = Vec::with_capacity(grid.width());
            for x in 0..grid.width() {
                let top = grid.get(x, cell_y.saturating_mul(2));
                let bottom = grid.get(x, cell_y.saturating_mul(2).saturating_add(1));
                let mut cell = pack_pixel_pair(top, bottom, self.color_tier);

                if indicator_cell == Some((x as u16, cell_y as u16))
                    && let (Some(kind), Some(token)) = (self.frame.indicator, indicator_token)
                {
                    cell = StyledCell::new(
                        kind.glyph().to_string(),
                        token.color(self.color_tier),
                        Color::Reset,
                    );
                }

                row.push(cell);
            }
            rows.push(row);
        }
        rows
    }
}

impl Widget for &EmberSprite {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let rows = self.render_cells();
        if rows.is_empty() {
            return;
        }

        let footprint_width = rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or_default()
            .min(u16::MAX as usize) as u16;
        let indent = if area.width >= footprint_width.saturating_add(2) {
            2
        } else {
            0
        };
        let origin_x = area.x.saturating_add(indent);
        let origin_y = area.y;
        let clip = area.intersection(buf.area);
        if clip.width == 0 || clip.height == 0 {
            return;
        }

        for (row_index, row) in rows.iter().enumerate() {
            let Ok(row_offset) = u16::try_from(row_index) else {
                break;
            };
            let Some(y) = origin_y.checked_add(row_offset) else {
                continue;
            };
            if y < clip.y || y >= clip.bottom() {
                continue;
            }

            for (col_index, styled) in row.iter().enumerate() {
                let Ok(col_offset) = u16::try_from(col_index) else {
                    break;
                };
                let Some(x) = origin_x.checked_add(col_offset) else {
                    continue;
                };
                if x < clip.x || x >= clip.right() {
                    continue;
                }

                let cell = &mut buf[Position::new(x, y)];
                cell.set_symbol(&styled.symbol);
                cell.set_fg(styled.fg);
                cell.set_bg(styled.bg);
            }
        }
    }
}

fn minimal_accent(state: PetState) -> PixelToken {
    match state {
        PetState::WaitingInput {
            kind: AlertKind::Input,
        } => PixelToken::Golden,
        PetState::WaitingInput {
            kind: AlertKind::Error,
        } => PixelToken::Red,
        _ => PixelToken::Orange,
    }
}

fn serialize_ansi_row(row: &[StyledCell]) -> String {
    let mut output = String::new();
    for cell in row {
        let foreground = ansi_foreground(cell.fg);
        let background = ansi_background(cell.bg);
        if foreground.is_some() || background.is_some() {
            if let Some(code) = foreground {
                output.push_str(&code);
            }
            if let Some(code) = background {
                output.push_str(&code);
            }
            output.push_str(&cell.symbol);
            output.push_str("\x1b[0m");
        } else {
            output.push_str(&cell.symbol);
        }
    }
    if !output.ends_with("\x1b[0m") {
        output.push_str("\x1b[0m");
    }
    output
}

fn ansi_foreground(color: Color) -> Option<String> {
    match color {
        Color::Reset => None,
        Color::Rgb(red, green, blue) => Some(format!("\x1b[38;2;{red};{green};{blue}m")),
        Color::Indexed(index) => Some(format!("\x1b[38;5;{index}m")),
        Color::LightRed => Some("\x1b[91m".to_owned()),
        Color::White => Some("\x1b[37m".to_owned()),
        Color::DarkGray => Some("\x1b[90m".to_owned()),
        Color::LightYellow => Some("\x1b[93m".to_owned()),
        Color::Red => Some("\x1b[31m".to_owned()),
        Color::Yellow => Some("\x1b[33m".to_owned()),
        Color::Black => Some("\x1b[30m".to_owned()),
        _ => Some("\x1b[39m".to_owned()),
    }
}

fn ansi_background(color: Color) -> Option<String> {
    match color {
        Color::Reset => None,
        Color::Rgb(red, green, blue) => Some(format!("\x1b[48;2;{red};{green};{blue}m")),
        Color::Indexed(index) => Some(format!("\x1b[48;5;{index}m")),
        Color::LightRed => Some("\x1b[101m".to_owned()),
        Color::White => Some("\x1b[47m".to_owned()),
        Color::DarkGray => Some("\x1b[100m".to_owned()),
        Color::LightYellow => Some("\x1b[103m".to_owned()),
        Color::Red => Some("\x1b[41m".to_owned()),
        Color::Yellow => Some("\x1b[43m".to_owned()),
        Color::Black => Some("\x1b[40m".to_owned()),
        _ => Some("\x1b[49m".to_owned()),
    }
}
