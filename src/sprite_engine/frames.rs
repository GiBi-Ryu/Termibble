use std::error::Error;
use std::fmt;

use crate::core_state::{AlertKind, PetState};
use crate::sprite_engine::palette::PixelToken;

pub const STANDARD_PIXEL_WIDTH: usize = 20;
pub const STANDARD_PIXEL_HEIGHT: usize = 10;
pub const COMPACT_PIXEL_WIDTH: usize = 12;
pub const COMPACT_PIXEL_HEIGHT: usize = 6;
pub const MINIMAL_CELL_WIDTH: u16 = 10;

pub const IDLE_FRAME_COUNT: usize = 4;
pub const WORKING_FRAME_COUNT: usize = 6;
pub const COMPLETED_FRAME_COUNT: usize = 4;
pub const WAITING_INPUT_FRAME_COUNT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpriteTier {
    Standard,
    Compact,
    Minimal,
    Hidden,
}

impl SpriteTier {
    pub const fn pixel_dimensions(self) -> (usize, usize) {
        match self {
            Self::Standard => (STANDARD_PIXEL_WIDTH, STANDARD_PIXEL_HEIGHT),
            Self::Compact => (COMPACT_PIXEL_WIDTH, COMPACT_PIXEL_HEIGHT),
            Self::Minimal | Self::Hidden => (0, 0),
        }
    }

    pub const fn cell_dimensions(self) -> (u16, u16) {
        match self {
            Self::Standard => (20, 5),
            Self::Compact => (12, 3),
            Self::Minimal => (MINIMAL_CELL_WIDTH, 1),
            Self::Hidden => (0, 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    Empty,
    InconsistentRowWidth {
        row: usize,
        expected: usize,
        actual: usize,
    },
    UnknownToken {
        row: usize,
        col: usize,
        token: char,
    },
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("token grid cannot be empty"),
            Self::InconsistentRowWidth {
                row,
                expected,
                actual,
            } => write!(
                formatter,
                "row {row} has width {actual}, expected {expected}"
            ),
            Self::UnknownToken { row, col, token } => {
                write!(formatter, "unknown token '{token}' at row {row}, col {col}")
            }
        }
    }
}

impl Error for FrameError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenGrid {
    width: usize,
    height: usize,
    tokens: Vec<PixelToken>,
}

impl TokenGrid {
    pub fn empty(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            tokens: vec![PixelToken::Transparent; width.saturating_mul(height)],
        }
    }

    pub fn from_rows(rows: &[&str]) -> Result<Self, FrameError> {
        let Some(first) = rows.first() else {
            return Err(FrameError::Empty);
        };
        let width = first.chars().count();
        if width == 0 {
            return Err(FrameError::Empty);
        }

        let mut tokens = Vec::with_capacity(width.saturating_mul(rows.len()));
        for (row_index, row) in rows.iter().enumerate() {
            let chars = row.chars().collect::<Vec<_>>();
            if chars.len() != width {
                return Err(FrameError::InconsistentRowWidth {
                    row: row_index,
                    expected: width,
                    actual: chars.len(),
                });
            }

            for (col_index, token) in chars.into_iter().enumerate() {
                let Some(parsed) = PixelToken::from_char(token) else {
                    return Err(FrameError::UnknownToken {
                        row: row_index,
                        col: col_index,
                        token,
                    });
                };
                tokens.push(parsed);
            }
        }

        Ok(Self {
            width,
            height: rows.len(),
            tokens,
        })
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    pub fn tokens(&self) -> &[PixelToken] {
        &self.tokens
    }

    pub fn get(&self, x: usize, y: usize) -> PixelToken {
        if x >= self.width || y >= self.height {
            return PixelToken::Transparent;
        }
        self.tokens
            .get(y.saturating_mul(self.width).saturating_add(x))
            .copied()
            .unwrap_or(PixelToken::Transparent)
    }

    pub fn set(&mut self, x: usize, y: usize, token: PixelToken) {
        if x >= self.width || y >= self.height {
            return;
        }
        let index = y.saturating_mul(self.width).saturating_add(x);
        if let Some(slot) = self.tokens.get_mut(index) {
            *slot = token;
        }
    }

    pub fn replace_row(&mut self, y: usize, row: &str) -> Result<(), FrameError> {
        let chars = row.chars().collect::<Vec<_>>();
        if chars.len() != self.width {
            return Err(FrameError::InconsistentRowWidth {
                row: y,
                expected: self.width,
                actual: chars.len(),
            });
        }
        if y >= self.height {
            return Ok(());
        }
        for (x, token) in chars.into_iter().enumerate() {
            let Some(parsed) = PixelToken::from_char(token) else {
                return Err(FrameError::UnknownToken {
                    row: y,
                    col: x,
                    token,
                });
            };
            self.set(x, y, parsed);
        }
        Ok(())
    }

    pub fn shift_vertical(&mut self, delta_y: i32) {
        if delta_y == 0 {
            return;
        }
        let original = self.tokens.clone();
        self.tokens.fill(PixelToken::Transparent);
        for y in 0..self.height {
            let destination_y = y as i32 + delta_y;
            if destination_y < 0 || destination_y >= self.height as i32 {
                continue;
            }
            let source_start = y.saturating_mul(self.width);
            let destination_start = destination_y as usize * self.width;
            let source_end = source_start + self.width;
            let destination_end = destination_start + self.width;
            self.tokens[destination_start..destination_end]
                .copy_from_slice(&original[source_start..source_end]);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmberFrame {
    pub tier: SpriteTier,
    pub state: PetState,
    pub frame_index: usize,
    pub grid: TokenGrid,
    pub badge: Option<String>,
    pub indicator: Option<AlertKind>,
}

impl EmberFrame {
    pub const fn cell_footprint(&self) -> (u16, u16) {
        self.tier.cell_dimensions()
    }

    pub const fn indicator_cell(&self) -> Option<(u16, u16)> {
        match (self.tier, self.indicator) {
            (SpriteTier::Standard, Some(_)) => Some((18, 0)),
            (SpriteTier::Compact, Some(_)) => Some((11, 0)),
            _ => None,
        }
    }
}

const IDLE_BASE: [&str; 10] = [
    "TTTTTTTTTKKTTTKKTTTT",
    "TTTTTTTTKCOOOOOCKTTT",
    "TTTTTTTKOOOOOOOOKTTT",
    "TTTTTTKOOOOKKOOCKTTT",
    "TTTTTKOOOOOCCCCOKTTT",
    "TTTTTTKOOOCCCCCOKTTT",
    "KCCOOKKOOOOOOOKTTTTT",
    "TTKOOOKOOOOOOKTTTTTT",
    "TTTKOOOOOOOOKTTTTTTT",
    "TTTTKKKKKKKKKTTTTTTT",
];

const WORKING_BASE: [&str; 10] = [
    "TTTTTTTTTTTTTTTTTTTT",
    "TTTTTTTTTKKTTTKKTTTT",
    "TTTTTTTTKCOOOOOCKTTT",
    "TTTTTTTKOOOOOOOOKTTT",
    "TTTTTTKOOOOKOOOCKTTT",
    "KCCOTKOOOOOCCCCOKTTT",
    "KCOOKTKOOOCCCCCOKTTT",
    "TKCOOKOOOOOOOOKTTTTT",
    "TTTKOKTKOOKTKOOKTTTT",
    "TYTYTTTTTTTTTTTTTTTT",
];

const WORKING_PAW_ROWS: [&str; 4] = [
    "TTTKOKTKOOKTKOOKTTTT",
    "TTTTKOKTKOOKTKOKTTTT",
    "TTTKOKTKOOKTKOOKKTTT",
    "TTTKOOKTKOOKTKOOKTTT",
];

const WORKING_DUST_ROWS: [&str; 3] = [
    "TYTYTTTTTTTTTTTTTTTT",
    "TYYTYTTTTTTTTTTTTTTT",
    "TTYTYYTTTTTTTTTTTTTT",
];

const COMPLETED_BASE: [&str; 10] = [
    "TTTTTTTTTKKTTTKKTTTT",
    "TTTTTTTTKCOOOOOCKTTT",
    "TTTTTTTKOOOOOOOOKTTT",
    "TTTTTTKOOOKOOKOCKTTT",
    "KCCOTKOOOOOCCCCOKTTT",
    "KCOOKTKOOOCCCCCOKTTT",
    "TKCOOKKOOOOOOOKTTTTT",
    "TTKOKTKOOOCCOOKTTTTT",
    "TTTTTKKTKOOOOKTTTTTT",
    "TTTTTTKKKKKKKKTTTTTT",
];

const WAITING_INPUT_BASE: [&str; 10] = [
    "TTTTTTTTTKKTTTKKTTTT",
    "TTTTTTTTKCOOOOOCKTTT",
    "TTTTTTTKOOOOOOOOKTTT",
    "TTKCKTKOOOOKOOOCKTTT",
    "TKCCOKOOOOOCCCCOKTTT",
    "TKCOOKKOOOCCCCCOKTTT",
    "KCCOOKKOOOOOOOKTTTTT",
    "TTTKOOKOOOCCOOKTTTTT",
    "TTTTKOOKOOOOKOKTTTTT",
    "TTTTTKKKKKKKKKTTTTTT",
];

const COMPACT_X_BANDS: [(usize, usize); COMPACT_PIXEL_WIDTH] = [
    (0, 2),
    (2, 4),
    (4, 5),
    (5, 7),
    (7, 8),
    (8, 10),
    (10, 11),
    (11, 13),
    (13, 15),
    (15, 16),
    (16, 17),
    (17, 20),
];

const COMPACT_Y_BANDS: [(usize, usize); COMPACT_PIXEL_HEIGHT] =
    [(0, 2), (2, 4), (4, 6), (6, 8), (8, 9), (9, 10)];

pub const fn frame_count(state: PetState) -> usize {
    match state {
        PetState::Idle => IDLE_FRAME_COUNT,
        PetState::Working => WORKING_FRAME_COUNT,
        PetState::Completed => COMPLETED_FRAME_COUNT,
        PetState::WaitingInput { .. } => WAITING_INPUT_FRAME_COUNT,
    }
}

pub fn select_tier(cols: u16, rows: u16, force_compact: bool) -> SpriteTier {
    if cols < 25 || rows < 8 {
        return SpriteTier::Hidden;
    }

    if force_compact {
        return if cols >= 40 && rows >= 12 {
            SpriteTier::Compact
        } else {
            SpriteTier::Minimal
        };
    }

    if cols >= 60 && rows >= 24 {
        SpriteTier::Standard
    } else if cols >= 40 && rows >= 12 {
        SpriteTier::Compact
    } else {
        SpriteTier::Minimal
    }
}

pub fn standard_grid(state: PetState, frame_index: usize) -> Option<TokenGrid> {
    if frame_index >= frame_count(state) {
        return None;
    }

    Some(match state {
        PetState::Idle => build_idle_grid(frame_index),
        PetState::Working => build_working_grid(frame_index),
        PetState::Completed => build_completed_grid(frame_index),
        PetState::WaitingInput { kind } => build_waiting_input_grid(kind, frame_index),
    })
}

pub fn compact_grid(state: PetState, frame_index: usize) -> Option<TokenGrid> {
    standard_grid(state, frame_index).map(|grid| downsample_to_compact(&grid))
}

pub fn minimal_badge(state: PetState, frame_index: usize) -> Option<String> {
    if frame_index >= frame_count(state) {
        return None;
    }

    Some(match state {
        PetState::Idle => format!("[zZz]{}", ".".repeat(frame_index)),
        PetState::Working => format!("[>>>]{}", ".".repeat(frame_index)),
        PetState::Completed => {
            let suffix = match frame_index {
                0 => "",
                1 => "*",
                2 => "*.",
                _ => "**",
            };
            format!("[^_^]{suffix}")
        }
        PetState::WaitingInput { kind } => {
            let suffix = match frame_index {
                0 => "",
                1 => ".",
                2 => "*",
                _ => ".*",
            };
            format!("[{}]{suffix}", kind.glyph())
        }
    })
}

pub fn frame(state: PetState, tier: SpriteTier, frame_index: usize) -> Option<EmberFrame> {
    if frame_index >= frame_count(state) {
        return None;
    }

    let indicator = match state {
        PetState::WaitingInput { kind } => Some(kind),
        _ => None,
    };

    let (grid, badge) = match tier {
        SpriteTier::Standard => (standard_grid(state, frame_index)?, None),
        SpriteTier::Compact => (compact_grid(state, frame_index)?, None),
        SpriteTier::Minimal => (
            TokenGrid::empty(0, 0),
            Some(minimal_badge(state, frame_index)?),
        ),
        SpriteTier::Hidden => (TokenGrid::empty(0, 0), None),
    };

    Some(EmberFrame {
        tier,
        state,
        frame_index,
        grid,
        badge,
        indicator,
    })
}

pub fn frames_for(state: PetState, tier: SpriteTier) -> Vec<EmberFrame> {
    (0..frame_count(state))
        .filter_map(|frame_index| frame(state, tier, frame_index))
        .collect()
}

fn base_grid(rows: &[&str]) -> TokenGrid {
    TokenGrid::from_rows(rows).expect("static Ember token grid must be valid")
}

fn build_idle_grid(frame_index: usize) -> TokenGrid {
    let mut grid = base_grid(&IDLE_BASE);
    match frame_index {
        1 => grid.set(11, 6, PixelToken::Cream),
        2 => {
            grid.set(2, 5, PixelToken::Cream);
            grid.set(3, 5, PixelToken::Orange);
            grid.set(4, 5, PixelToken::Charcoal);
        }
        3 => {
            grid.set(18, 0, PixelToken::Golden);
            grid.set(19, 1, PixelToken::Golden);
            grid.set(18, 2, PixelToken::Golden);
        }
        _ => {}
    }
    grid
}

fn build_working_grid(frame_index: usize) -> TokenGrid {
    let mut grid = base_grid(&WORKING_BASE);

    let paw_rows = [0, 1, 2, 3, 0, 1];
    let dust_rows = [0, 1, 2, 1, 2, 0];
    let tail_waves = [0, 1, 2, 1, 0, 2];

    grid.replace_row(8, WORKING_PAW_ROWS[paw_rows[frame_index]])
        .expect("static working paw row must be valid");
    grid.replace_row(9, WORKING_DUST_ROWS[dust_rows[frame_index]])
        .expect("static working dust row must be valid");

    match tail_waves[frame_index] {
        1 => {
            grid.set(0, 5, PixelToken::Transparent);
            grid.set(1, 5, PixelToken::Charcoal);
            grid.set(2, 5, PixelToken::Cream);
            grid.set(3, 5, PixelToken::Cream);
            grid.set(4, 5, PixelToken::Orange);
        }
        2 => {
            grid.set(0, 6, PixelToken::Transparent);
            grid.set(1, 6, PixelToken::Charcoal);
            grid.set(2, 6, PixelToken::Cream);
            grid.set(3, 6, PixelToken::Orange);
            grid.set(4, 6, PixelToken::Orange);
        }
        _ => {}
    }

    if frame_index % 2 == 1 {
        grid.shift_vertical(-1);
    }
    grid
}

fn build_completed_grid(frame_index: usize) -> TokenGrid {
    let mut grid = base_grid(&COMPLETED_BASE);
    let sparkles: [[(usize, usize); 3]; COMPLETED_FRAME_COUNT] = [
        [(18, 0), (19, 2), (0, 0)],
        [(17, 2), (18, 4), (0, 0)],
        [(19, 0), (17, 4), (0, 0)],
        [(18, 0), (19, 2), (17, 4)],
    ];
    let sparkle_count = if frame_index == 3 { 3 } else { 2 };
    for &(x, y) in sparkles[frame_index].iter().take(sparkle_count) {
        grid.set(x, y, PixelToken::Golden);
    }
    grid
}

fn build_waiting_input_grid(kind: AlertKind, frame_index: usize) -> TokenGrid {
    let mut grid = base_grid(&WAITING_INPUT_BASE);
    match frame_index {
        1 => grid.set(14, 0, PixelToken::Transparent),
        2 => grid.set(15, 0, PixelToken::Transparent),
        3 => {
            grid.set(14, 0, PixelToken::Transparent);
            grid.set(15, 0, PixelToken::Transparent);
            grid.set(16, 0, PixelToken::Charcoal);
        }
        _ => {}
    }

    let pulse_positions = [(18, 2), (19, 2), (17, 2), (18, 3)];
    let pulse_token = match kind {
        AlertKind::Input => PixelToken::Golden,
        AlertKind::Error => PixelToken::Red,
    };
    let (x, y) = pulse_positions[frame_index];
    grid.set(x, y, pulse_token);
    grid
}

fn downsample_to_compact(standard: &TokenGrid) -> TokenGrid {
    let mut compact = TokenGrid::empty(COMPACT_PIXEL_WIDTH, COMPACT_PIXEL_HEIGHT);
    for (cy, &(y_start, y_end)) in COMPACT_Y_BANDS.iter().enumerate() {
        for (cx, &(x_start, x_end)) in COMPACT_X_BANDS.iter().enumerate() {
            let mut best = PixelToken::Transparent;
            let mut best_priority = 0;
            for y in y_start..y_end {
                for x in x_start..x_end {
                    let token = standard.get(x, y);
                    let priority = token_priority(token);
                    if priority > best_priority {
                        best = token;
                        best_priority = priority;
                    }
                }
            }
            compact.set(cx, cy, best);
        }
    }
    compact
}

const fn token_priority(token: PixelToken) -> u8 {
    match token {
        PixelToken::Transparent => 0,
        PixelToken::Orange => 1,
        PixelToken::Cream => 2,
        PixelToken::Charcoal => 3,
        PixelToken::Golden => 4,
        PixelToken::Red => 5,
    }
}
