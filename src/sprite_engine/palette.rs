use ratatui::style::Color;

use crate::sprite_engine::capability::ColorTier;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelToken {
    Transparent,
    Orange,
    OrangeShadow,
    Cream,
    CreamShadow,
    Charcoal,
    Brown,
    Golden,
    Red,
}

impl PixelToken {
    pub const ALL: [Self; 9] = [
        Self::Transparent,
        Self::Orange,
        Self::OrangeShadow,
        Self::Cream,
        Self::CreamShadow,
        Self::Charcoal,
        Self::Brown,
        Self::Golden,
        Self::Red,
    ];

    pub const fn from_char(ch: char) -> Option<Self> {
        match ch {
            'T' => Some(Self::Transparent),
            'O' => Some(Self::Orange),
            'D' => Some(Self::OrangeShadow),
            'C' => Some(Self::Cream),
            'S' => Some(Self::CreamShadow),
            'K' => Some(Self::Charcoal),
            'B' => Some(Self::Brown),
            'Y' => Some(Self::Golden),
            'R' => Some(Self::Red),
            _ => None,
        }
    }

    pub const fn as_char(self) -> char {
        match self {
            Self::Transparent => 'T',
            Self::Orange => 'O',
            Self::OrangeShadow => 'D',
            Self::Cream => 'C',
            Self::CreamShadow => 'S',
            Self::Charcoal => 'K',
            Self::Brown => 'B',
            Self::Golden => 'Y',
            Self::Red => 'R',
        }
    }

    /// RGB color for opaque palette entries; `None` for transparent pixels.
    pub const fn rgb(self) -> Option<(u8, u8, u8)> {
        match self {
            Self::Transparent => None,
            Self::Orange => Some((0xF8, 0x49, 0x0F)),
            Self::OrangeShadow => Some((0xD6, 0x3A, 0x0C)),
            Self::Cream => Some((0xFF, 0xF3, 0xE0)),
            Self::CreamShadow => Some((0xF6, 0xC7, 0x8D)),
            Self::Charcoal => Some((0x2B, 0x25, 0x23)),
            Self::Brown => Some((0x4B, 0x30, 0x29)),
            Self::Golden => Some((0xFF, 0xD1, 0x66)),
            Self::Red => Some((0xFF, 0x5A, 0x36)),
        }
    }

    pub const fn color(self, tier: ColorTier) -> Color {
        match tier {
            ColorTier::TrueColor => match self {
                Self::Transparent => Color::Reset,
                Self::Orange => Color::Rgb(0xF8, 0x49, 0x0F),
                Self::OrangeShadow => Color::Rgb(0xD6, 0x3A, 0x0C),
                Self::Cream => Color::Rgb(0xFF, 0xF3, 0xE0),
                Self::CreamShadow => Color::Rgb(0xF6, 0xC7, 0x8D),
                Self::Charcoal => Color::Rgb(0x2B, 0x25, 0x23),
                Self::Brown => Color::Rgb(0x4B, 0x30, 0x29),
                Self::Golden => Color::Rgb(0xFF, 0xD1, 0x66),
                Self::Red => Color::Rgb(0xFF, 0x5A, 0x36),
            },
            ColorTier::Ansi256 => match self {
                Self::Transparent => Color::Reset,
                Self::Orange => Color::Indexed(202),
                Self::OrangeShadow => Color::Indexed(166),
                Self::Cream => Color::Indexed(230),
                Self::CreamShadow => Color::Indexed(223),
                Self::Charcoal => Color::Indexed(235),
                Self::Brown => Color::Indexed(238),
                Self::Golden => Color::Indexed(221),
                Self::Red => Color::Indexed(203),
            },
            ColorTier::Ansi16 => match self {
                Self::Transparent => Color::Reset,
                Self::Orange | Self::Red => Color::LightRed,
                Self::OrangeShadow => Color::Red,
                Self::Cream => Color::White,
                Self::CreamShadow => Color::Yellow,
                Self::Charcoal => Color::DarkGray,
                Self::Brown => Color::Gray,
                Self::Golden => Color::LightYellow,
            },
            ColorTier::NoColor => Color::Reset,
        }
    }

    pub const fn no_color_char(self) -> char {
        match self {
            Self::Transparent => ' ',
            Self::Orange => '#',
            Self::OrangeShadow => '@',
            Self::Cream => '.',
            Self::CreamShadow => ':',
            Self::Charcoal => 'o',
            Self::Brown => '_',
            Self::Golden => '*',
            Self::Red => '!',
        }
    }
}
