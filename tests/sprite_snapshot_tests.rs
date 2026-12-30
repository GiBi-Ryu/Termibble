use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell, CellWidth};
use ratatui::layout::{Position, Rect};
use ratatui::style::Color;

use termibble::anim_scheduler::animation_spec;
use termibble::cli::ColorMode;
use termibble::core_state::{AlertKind, PetState};
use termibble::sprite_engine::capability::{
    ColorTier, HostPlatform, TerminalEnv, detect_capabilities_with_env, detect_color_tier_with_env,
};
use termibble::sprite_engine::frames::{
    COMPACT_PIXEL_HEIGHT, COMPACT_PIXEL_WIDTH, MINIMAL_CELL_WIDTH, STANDARD_PIXEL_HEIGHT,
    STANDARD_PIXEL_WIDTH, SpriteTier, TokenGrid, compact_grid, frame, frame_count, minimal_badge,
    select_tier, standard_grid,
};
use termibble::sprite_engine::palette::PixelToken;
use termibble::sprite_engine::{EmberSprite, pack_pixel_pair};

fn all_states() -> [PetState; 5] {
    [
        PetState::Idle,
        PetState::Working,
        PetState::Completed,
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
    ]
}

fn render_sprite(width: u16, height: u16, area: Rect, sprite: &EmberSprite) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend terminal");
    terminal
        .draw(|frame| frame.render_widget(sprite, area))
        .expect("draw must succeed with TestBackend's Infallible error");
    terminal.backend().buffer().clone()
}

fn is_default_cell(cell: &Cell) -> bool {
    cell.symbol() == " " && cell.fg == Color::Reset && cell.bg == Color::Reset
}

fn non_default_positions(buffer: &Buffer) -> Vec<(u16, u16)> {
    let area = *buffer.area();
    let mut positions = Vec::new();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if !is_default_cell(&buffer[Position::new(x, y)]) {
                positions.push((x, y));
            }
        }
    }
    positions
}

fn buffer_contains_color(buffer: &Buffer, color: Color) -> bool {
    buffer
        .content()
        .iter()
        .any(|cell| cell.fg == color || cell.bg == color)
}

fn env_from(pairs: &[(&str, &str)], platform: HostPlatform) -> TerminalEnv {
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

fn token_bounds(grid: &TokenGrid) -> (usize, usize, usize, usize, usize) {
    let mut min_x = usize::MAX;
    let mut max_x = 0;
    let mut min_y = usize::MAX;
    let mut max_y = 0;
    for y in 0..grid.height() {
        for x in 0..grid.width() {
            if grid.get(x, y) != PixelToken::Transparent {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x, max_x, min_y, max_y, max_x - min_x + 1)
}

fn glint_like_count(grid: &TokenGrid) -> usize {
    let mut count = 0;
    for y in 0..grid.height() {
        for x in 0..grid.width() {
            if grid.get(x, y) != PixelToken::Cream {
                continue;
            }
            let mut dark = 0;
            for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= grid.width() as i32 || ny >= grid.height() as i32 {
                        continue;
                    }
                    if matches!(
                        grid.get(nx as usize, ny as usize),
                        PixelToken::Charcoal | PixelToken::Brown
                    ) {
                        dark += 1;
                    }
                }
            }
            if dark >= 3 {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn every_state_frame_and_tier_renders_with_width_one_glyphs_and_fixed_footprint() {
    let tiers = [
        (SpriteTier::Standard, 48_u16, 18_u16),
        (SpriteTier::Compact, 34, 13),
        (SpriteTier::Minimal, 16, 3),
        (SpriteTier::Hidden, 8, 4),
    ];

    for state in all_states() {
        for (tier, width, height) in tiers {
            for frame_index in 0..frame_count(state) {
                let sprite = EmberSprite::new(state, frame_index, tier, ColorTier::TrueColor)
                    .expect("valid sprite frame");
                let buffer = render_sprite(width, height, Rect::new(0, 0, width, height), &sprite);

                for cell in buffer.content() {
                    assert_eq!(
                        cell.symbol().cell_width(),
                        1,
                        "cell symbol {:?} must be width 1 for {state:?} {tier:?} frame {frame_index}",
                        cell.symbol()
                    );
                }

                if tier == SpriteTier::Hidden {
                    assert!(
                        buffer.content().iter().all(is_default_cell),
                        "hidden tier must not write any cells"
                    );
                    continue;
                }

                let (footprint_width, footprint_height) = sprite.cell_size();
                assert_eq!((footprint_width, footprint_height), tier.cell_dimensions());
                let indent = if width >= footprint_width.saturating_add(2) {
                    2
                } else {
                    0
                };
                let origin_x = indent;

                let positions = non_default_positions(&buffer);
                assert!(!positions.is_empty());
                for &(x, y) in &positions {
                    assert!(
                        (origin_x..origin_x + footprint_width).contains(&x),
                        "x={x} escaped footprint origin={origin_x} width={footprint_width}"
                    );
                    assert!(y < footprint_height);
                }

                let max_y = positions.iter().map(|(_, y)| *y).max().unwrap();
                if tier == SpriteTier::Minimal {
                    let min_x = positions.iter().map(|(x, _)| *x).min().unwrap();
                    assert_eq!(min_x, origin_x);
                }
                assert_eq!(
                    max_y,
                    footprint_height - 1,
                    "bottom paw baseline must align to the last cell row for {state:?} {tier:?} frame {frame_index}"
                );
            }
        }
    }
}

#[test]
fn every_animated_tier_has_visibly_distinct_frames() {
    for state in all_states() {
        for tier in [
            SpriteTier::Standard,
            SpriteTier::Compact,
            SpriteTier::Minimal,
        ] {
            let mut rendered_frames = Vec::new();
            for frame_index in 0..frame_count(state) {
                let sprite = EmberSprite::new(state, frame_index, tier, ColorTier::TrueColor)
                    .expect("valid sprite frame");
                let plain = sprite.serialize_rows_plain().join("\n");
                rendered_frames.push(plain);
            }
            let unique = rendered_frames
                .iter()
                .enumerate()
                .filter(|(index, frame)| !rendered_frames[..*index].contains(frame))
                .count();
            if tier == SpriteTier::Compact && matches!(state, PetState::WaitingInput { .. }) {
                // At 28x22 the 1-block ear twitch frames share a cell while the
                // `?` pulse frame remains visibly distinct.
                assert_eq!(unique, 2);
            } else {
                assert_eq!(
                    unique,
                    frame_count(state),
                    "every frame must be visibly distinct for {state:?} {tier:?}"
                );
            }
        }
    }
}

#[test]
fn waiting_input_and_error_share_baked_waiting_frames_without_runtime_overlay() {
    let input_state = PetState::WaitingInput {
        kind: AlertKind::Input,
    };
    let error_state = PetState::WaitingInput {
        kind: AlertKind::Error,
    };

    for frame_index in 0..frame_count(input_state) {
        let input_standard = standard_grid(input_state, frame_index).unwrap();
        let error_standard = standard_grid(error_state, frame_index).unwrap();
        assert_eq!(input_standard, error_standard);
        assert!(input_standard.tokens().contains(&PixelToken::Golden));

        let input_compact = compact_grid(input_state, frame_index).unwrap();
        let error_compact = compact_grid(error_state, frame_index).unwrap();
        assert_eq!(input_compact, error_compact);
        assert!(input_compact.tokens().contains(&PixelToken::Golden));

        let input_badge = minimal_badge(input_state, frame_index).unwrap();
        let error_badge = minimal_badge(error_state, frame_index).unwrap();
        assert_eq!(input_badge, error_badge);
        assert!(input_badge.starts_with("[?]"));
        assert!(!input_badge.contains('!'));
    }

    for (tier, width, height) in [
        (SpriteTier::Standard, 48_u16, 18_u16),
        (SpriteTier::Compact, 34, 13),
        (SpriteTier::Minimal, 16, 3),
    ] {
        for frame_index in 0..frame_count(input_state) {
            let input_frame =
                EmberSprite::new(input_state, frame_index, tier, ColorTier::TrueColor).unwrap();
            let error_frame =
                EmberSprite::new(error_state, frame_index, tier, ColorTier::TrueColor).unwrap();
            assert!(input_frame.frame().indicator.is_none());
            assert!(input_frame.frame().indicator_cell().is_none());
            assert_eq!(
                input_frame.serialize_rows_plain(),
                error_frame.serialize_rows_plain()
            );
            assert_eq!(
                input_frame.serialize_rows_ansi(),
                error_frame.serialize_rows_ansi()
            );

            let input_buffer =
                render_sprite(width, height, Rect::new(0, 0, width, height), &input_frame);
            let error_buffer =
                render_sprite(width, height, Rect::new(0, 0, width, height), &error_frame);
            for (input_cell, error_cell) in
                input_buffer.content().iter().zip(error_buffer.content())
            {
                assert_eq!(input_cell.symbol(), error_cell.symbol());
                assert_eq!(input_cell.fg, error_cell.fg);
                assert_eq!(input_cell.bg, error_cell.bg);
            }

            if matches!(tier, SpriteTier::Standard | SpriteTier::Compact) {
                for cell in input_buffer.content() {
                    assert!(
                        matches!(cell.symbol(), " " | "\u{2580}" | "\u{2584}" | "\u{2588}"),
                        "baked sprite must not receive a runtime ?/! overlay glyph"
                    );
                }
            } else {
                let input_plain = input_frame.serialize_rows_plain().join("\n");
                assert!(input_plain.contains("[?]"));
                assert!(!input_plain.contains('!'));
            }
        }

        if matches!(tier, SpriteTier::Standard | SpriteTier::Compact) {
            let input_no_color =
                EmberSprite::new(input_state, 0, tier, ColorTier::NoColor).unwrap();
            let error_no_color =
                EmberSprite::new(error_state, 0, tier, ColorTier::NoColor).unwrap();
            let input_plain = input_no_color.serialize_rows_plain().join("\n");
            let error_plain = error_no_color.serialize_rows_plain().join("\n");
            assert_eq!(input_plain, error_plain);
            assert!(input_plain.contains('*'));
            assert!(!input_plain.contains('?'));
            assert!(!input_plain.contains('!'));
        }
    }
}

#[test]
fn crisp_sprite_dimensions_and_native_pixel_integrity_across_all_frames() {
    assert_eq!((STANDARD_PIXEL_WIDTH, STANDARD_PIXEL_HEIGHT), (40, 32));
    assert_eq!((COMPACT_PIXEL_WIDTH, COMPACT_PIXEL_HEIGHT), (28, 22));
    assert_eq!(SpriteTier::Standard.pixel_dimensions(), (40, 32));
    assert_eq!(SpriteTier::Standard.cell_dimensions(), (40, 16));
    assert_eq!(SpriteTier::Compact.pixel_dimensions(), (28, 22));
    assert_eq!(SpriteTier::Compact.cell_dimensions(), (28, 11));
    assert_eq!(
        SpriteTier::Minimal.cell_dimensions(),
        (MINIMAL_CELL_WIDTH, 1)
    );
    assert_eq!(SpriteTier::Hidden.cell_dimensions(), (0, 0));

    for state in all_states() {
        for tier in [SpriteTier::Standard, SpriteTier::Compact] {
            let (width, height) = tier.pixel_dimensions();
            for frame_index in 0..frame_count(state) {
                let grid = match tier {
                    SpriteTier::Standard => standard_grid(state, frame_index).unwrap(),
                    SpriteTier::Compact => compact_grid(state, frame_index).unwrap(),
                    _ => unreachable!(),
                };
                assert_eq!((grid.width(), grid.height()), (width, height));

                let mut orange = 0_usize;
                let mut cream = 0_usize;
                let mut charcoal = 0_usize;
                let mut golden = 0_usize;
                for y in 0..height {
                    for x in 0..width {
                        match grid.get(x, y) {
                            PixelToken::Orange => orange += 1,
                            PixelToken::Cream => cream += 1,
                            PixelToken::Charcoal => charcoal += 1,
                            PixelToken::Golden => golden += 1,
                            _ => {}
                        }
                    }
                }
                assert!(
                    orange
                        >= if tier == SpriteTier::Standard {
                            150
                        } else {
                            70
                        },
                    "thin orange fur in {state:?} {tier:?} frame {frame_index}"
                );
                assert!(
                    cream >= if tier == SpriteTier::Standard { 60 } else { 30 },
                    "missing cream face/tail detail in {state:?} {tier:?} frame {frame_index}"
                );
                assert!(
                    charcoal
                        >= if tier == SpriteTier::Standard {
                            150
                        } else {
                            100
                        },
                    "dropped charcoal outlines in {state:?} {tier:?} frame {frame_index}"
                );
                assert!(
                    glint_like_count(&grid) >= 12,
                    "lost eye glints/highlights in {state:?} {tier:?} frame {frame_index}"
                );

                // Amber Z/sparkle/? accents are baked into their source frames.
                let expects_golden = match state {
                    PetState::Idle => frame_index >= 2,
                    PetState::Working => false,
                    PetState::Completed | PetState::WaitingInput { .. } => true,
                };
                if expects_golden {
                    assert!(
                        golden >= 4,
                        "missing amber accents in {state:?} {tier:?} frame {frame_index}"
                    );
                }

                // One shared bottom paw baseline; WORKING frame 5 keeps its 1-px
                // running bounce in both tiers.
                let (min_x, max_x, min_y, max_y, art_width) = token_bounds(&grid);
                let expected_bottom = if state == PetState::Working && frame_index == 4 {
                    height - 2
                } else {
                    height - 1
                };
                assert_eq!(
                    max_y, expected_bottom,
                    "baseline/bounce mismatch for {state:?} {tier:?} frame {frame_index}"
                );
                assert!(min_y < max_y);
                assert!(
                    art_width * 10 >= width * 6,
                    "art collapsed horizontally for {state:?} {tier:?} frame {frame_index}"
                );
                assert!(max_x < width);
                assert!(min_x <= 6, "art drifted too far right: min_x={min_x}");
            }
        }
    }
}

#[test]
fn pixel_palette_matches_all_color_tiers_and_no_color_ascii_mapping() {
    let true_color_cases = [
        (PixelToken::Transparent, Color::Reset),
        (PixelToken::Orange, Color::Rgb(0xF8, 0x49, 0x0F)),
        (PixelToken::OrangeShadow, Color::Rgb(0xD6, 0x3A, 0x0C)),
        (PixelToken::Cream, Color::Rgb(0xFF, 0xF3, 0xE0)),
        (PixelToken::CreamShadow, Color::Rgb(0xF6, 0xC7, 0x8D)),
        (PixelToken::Charcoal, Color::Rgb(0x2B, 0x25, 0x23)),
        (PixelToken::Brown, Color::Rgb(0x4B, 0x30, 0x29)),
        (PixelToken::Golden, Color::Rgb(0xFF, 0xD1, 0x66)),
        (PixelToken::Red, Color::Rgb(0xFF, 0x5A, 0x36)),
    ];
    for (token, expected) in true_color_cases {
        assert_eq!(token.color(ColorTier::TrueColor), expected);
        assert_ne!(expected, Color::Rgb(0, 0, 0));
    }

    let ansi256_cases = [
        (PixelToken::Transparent, Color::Reset),
        (PixelToken::Orange, Color::Indexed(202)),
        (PixelToken::OrangeShadow, Color::Indexed(166)),
        (PixelToken::Cream, Color::Indexed(230)),
        (PixelToken::CreamShadow, Color::Indexed(223)),
        (PixelToken::Charcoal, Color::Indexed(235)),
        (PixelToken::Brown, Color::Indexed(238)),
        (PixelToken::Golden, Color::Indexed(221)),
        (PixelToken::Red, Color::Indexed(203)),
    ];
    for (token, expected) in ansi256_cases {
        assert_eq!(token.color(ColorTier::Ansi256), expected);
    }

    let ansi16_cases = [
        (PixelToken::Transparent, Color::Reset),
        (PixelToken::Orange, Color::LightRed),
        (PixelToken::OrangeShadow, Color::Red),
        (PixelToken::Cream, Color::White),
        (PixelToken::CreamShadow, Color::Yellow),
        (PixelToken::Charcoal, Color::DarkGray),
        (PixelToken::Brown, Color::Gray),
        (PixelToken::Golden, Color::LightYellow),
        (PixelToken::Red, Color::LightRed),
    ];
    for (token, expected) in ansi16_cases {
        assert_eq!(token.color(ColorTier::Ansi16), expected);
    }

    for token in PixelToken::ALL {
        assert_eq!(token.color(ColorTier::NoColor), Color::Reset);
    }

    let ascii_chars = [
        PixelToken::Orange.no_color_char(),
        PixelToken::OrangeShadow.no_color_char(),
        PixelToken::Cream.no_color_char(),
        PixelToken::CreamShadow.no_color_char(),
        PixelToken::Charcoal.no_color_char(),
        PixelToken::Brown.no_color_char(),
        PixelToken::Golden.no_color_char(),
        PixelToken::Red.no_color_char(),
    ];
    let mut sorted = ascii_chars.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 8);
    assert_eq!(PixelToken::Transparent.no_color_char(), ' ');
    assert_eq!(PixelToken::Orange.no_color_char(), '#');
    assert_eq!(PixelToken::OrangeShadow.no_color_char(), '@');
    assert_eq!(PixelToken::Cream.no_color_char(), '.');
    assert_eq!(PixelToken::CreamShadow.no_color_char(), ':');
    assert_eq!(PixelToken::Charcoal.no_color_char(), 'o');
    assert_eq!(PixelToken::Brown.no_color_char(), '_');
    assert_eq!(PixelToken::Golden.no_color_char(), '*');
    assert_eq!(PixelToken::Red.no_color_char(), '!');
    assert_eq!(PixelToken::ALL.len(), 9);
}

#[test]
fn capability_detection_is_env_injected_and_conservative() {
    let unix_plain = env_from(&[], HostPlatform::Unix);
    assert_eq!(
        detect_color_tier_with_env(&unix_plain, ColorMode::Auto),
        ColorTier::Ansi16
    );
    assert!(!detect_capabilities_with_env(&unix_plain, ColorMode::Auto).synchronized_output);

    let no_color = env_from(&[("NO_COLOR", "1")], HostPlatform::Unix);
    assert_eq!(
        detect_color_tier_with_env(&no_color, ColorMode::Auto),
        ColorTier::NoColor
    );

    let dumb = env_from(&[("TERM", "dumb")], HostPlatform::Unix);
    let dumb_caps = detect_capabilities_with_env(&dumb, ColorMode::Auto);
    assert_eq!(dumb_caps.color_tier, ColorTier::NoColor);
    assert!(!dumb_caps.synchronized_output);

    let colorterm = env_from(&[("COLORTERM", "truecolor")], HostPlatform::Unix);
    assert_eq!(
        detect_color_tier_with_env(&colorterm, ColorMode::Auto),
        ColorTier::TrueColor
    );

    let colorterm_24bit = env_from(&[("COLORTERM", "24bit")], HostPlatform::Unix);
    assert_eq!(
        detect_color_tier_with_env(&colorterm_24bit, ColorMode::Auto),
        ColorTier::TrueColor
    );

    let xterm_256 = env_from(&[("TERM", "xterm-256color")], HostPlatform::Unix);
    assert_eq!(
        detect_color_tier_with_env(&xterm_256, ColorMode::Auto),
        ColorTier::Ansi256
    );

    let kitty = env_from(&[("TERM", "xterm-kitty")], HostPlatform::Unix);
    let kitty_caps = detect_capabilities_with_env(&kitty, ColorMode::Auto);
    assert_eq!(kitty_caps.color_tier, ColorTier::Ansi16);
    assert!(kitty_caps.synchronized_output);

    let wezterm = env_from(&[("TERM_PROGRAM", "WezTerm")], HostPlatform::Unix);
    assert!(detect_capabilities_with_env(&wezterm, ColorMode::Auto).synchronized_output);

    let windows_terminal_env = env_from(&[("WT_SESSION", "abc-123")], HostPlatform::Windows);
    assert!(windows_terminal_env.windows_terminal);
    assert!(windows_terminal_env.windows_vt_aware);
    let windows_terminal_caps =
        detect_capabilities_with_env(&windows_terminal_env, ColorMode::Auto);
    assert_eq!(windows_terminal_caps.color_tier, ColorTier::TrueColor);
    assert!(windows_terminal_caps.synchronized_output);

    let conemu_env = env_from(&[("ConEmuANSI", "ON")], HostPlatform::Windows);
    assert!(conemu_env.windows_vt_aware);
    assert!(!conemu_env.windows_terminal);
    let conemu_caps = detect_capabilities_with_env(&conemu_env, ColorMode::Auto);
    assert_eq!(conemu_caps.color_tier, ColorTier::Ansi16);
    assert!(!conemu_caps.synchronized_output);

    assert_eq!(
        detect_color_tier_with_env(&no_color, ColorMode::TrueColor),
        ColorTier::TrueColor
    );
    assert_eq!(
        detect_color_tier_with_env(&no_color, ColorMode::Ansi256),
        ColorTier::Ansi256
    );
    assert_eq!(
        detect_color_tier_with_env(&no_color, ColorMode::Ansi16),
        ColorTier::Ansi16
    );
    assert_eq!(
        detect_color_tier_with_env(&no_color, ColorMode::None),
        ColorTier::NoColor
    );
    assert_eq!(
        detect_color_tier_with_env(&dumb, ColorMode::TrueColor),
        ColorTier::TrueColor
    );
    assert!(!detect_capabilities_with_env(&dumb, ColorMode::TrueColor).synchronized_output);
}

#[test]
fn half_block_packing_matches_the_prd_table() {
    let transparent = PixelToken::Transparent;
    let orange = PixelToken::Orange;
    let cream = PixelToken::Cream;
    let orange_rgb = Color::Rgb(0xF8, 0x49, 0x0F);
    let cream_rgb = Color::Rgb(0xFF, 0xF3, 0xE0);

    let cases = [
        (transparent, transparent, " ", Color::Reset, Color::Reset),
        (orange, orange, "\u{2588}", orange_rgb, Color::Reset),
        (orange, transparent, "\u{2580}", orange_rgb, Color::Reset),
        (transparent, cream, "\u{2584}", cream_rgb, Color::Reset),
        (orange, cream, "\u{2580}", orange_rgb, cream_rgb),
    ];

    for (top, bottom, symbol, foreground, background) in cases {
        let cell = pack_pixel_pair(top, bottom, ColorTier::TrueColor);
        assert_eq!(cell.symbol, symbol);
        assert_eq!(cell.fg, foreground);
        assert_eq!(cell.bg, background);
    }

    let ascii = pack_pixel_pair(orange, cream, ColorTier::NoColor);
    assert_eq!(ascii.symbol, "#");
    assert_eq!(ascii.fg, Color::Reset);
    assert_eq!(ascii.bg, Color::Reset);
}

#[test]
fn rendered_styles_and_serializers_respect_each_color_tier() {
    let completed = EmberSprite::new(
        PetState::Completed,
        0,
        SpriteTier::Standard,
        ColorTier::TrueColor,
    )
    .unwrap();
    let failed = EmberSprite::new(
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        0,
        SpriteTier::Standard,
        ColorTier::TrueColor,
    )
    .unwrap();
    let completed_buffer = render_sprite(48, 18, Rect::new(0, 0, 48, 18), &completed);
    let failed_buffer = render_sprite(48, 18, Rect::new(0, 0, 48, 18), &failed);

    for expected in [
        Color::Rgb(0xF8, 0x49, 0x0F),
        Color::Rgb(0xD6, 0x3A, 0x0C),
        Color::Rgb(0xFF, 0xF3, 0xE0),
        Color::Rgb(0xF6, 0xC7, 0x8D),
        Color::Rgb(0x2B, 0x25, 0x23),
        Color::Rgb(0x4B, 0x30, 0x29),
        Color::Rgb(0xFF, 0xD1, 0x66),
    ] {
        assert!(
            buffer_contains_color(&completed_buffer, expected)
                || buffer_contains_color(&failed_buffer, expected),
            "missing expected TrueColor {expected:?}"
        );
    }
    for buffer in [&completed_buffer, &failed_buffer] {
        assert!(
            buffer
                .content()
                .iter()
                .all(|cell| cell.fg != Color::Rgb(0, 0, 0) && cell.bg != Color::Rgb(0, 0, 0))
        );
    }

    let ansi_rows = completed.serialize_rows_ansi();
    assert!(ansi_rows.iter().all(|row| row.ends_with("\x1b[0m")));
    assert!(
        ansi_rows
            .iter()
            .any(|row| row.contains("\x1b[38;2;248;73;15m"))
    );

    let completed_256 = EmberSprite::new(
        PetState::Completed,
        0,
        SpriteTier::Standard,
        ColorTier::Ansi256,
    )
    .unwrap();
    let failed_256 = EmberSprite::new(
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        0,
        SpriteTier::Standard,
        ColorTier::Ansi256,
    )
    .unwrap();
    let buffer_256_completed = render_sprite(48, 18, Rect::new(0, 0, 48, 18), &completed_256);
    let buffer_256_failed = render_sprite(48, 18, Rect::new(0, 0, 48, 18), &failed_256);
    for expected in [
        Color::Indexed(202),
        Color::Indexed(166),
        Color::Indexed(230),
        Color::Indexed(223),
        Color::Indexed(235),
        Color::Indexed(238),
        Color::Indexed(221),
    ] {
        assert!(
            buffer_contains_color(&buffer_256_completed, expected)
                || buffer_contains_color(&buffer_256_failed, expected),
            "missing expected ANSI-256 color {expected:?}"
        );
    }

    let completed_16 = EmberSprite::new(
        PetState::Completed,
        0,
        SpriteTier::Standard,
        ColorTier::Ansi16,
    )
    .unwrap();
    let failed_16 = EmberSprite::new(
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        0,
        SpriteTier::Standard,
        ColorTier::Ansi16,
    )
    .unwrap();
    let buffer_16_completed = render_sprite(48, 18, Rect::new(0, 0, 48, 18), &completed_16);
    let buffer_16_failed = render_sprite(48, 18, Rect::new(0, 0, 48, 18), &failed_16);
    for expected in [
        Color::LightRed,
        Color::Red,
        Color::White,
        Color::Yellow,
        Color::DarkGray,
        Color::Gray,
        Color::LightYellow,
    ] {
        assert!(
            buffer_contains_color(&buffer_16_completed, expected)
                || buffer_contains_color(&buffer_16_failed, expected),
            "missing expected ANSI-16 color {expected:?}"
        );
    }

    let completed_no_color = EmberSprite::new(
        PetState::Completed,
        0,
        SpriteTier::Standard,
        ColorTier::NoColor,
    )
    .unwrap();
    let input_no_color = EmberSprite::new(
        PetState::WaitingInput {
            kind: AlertKind::Input,
        },
        0,
        SpriteTier::Standard,
        ColorTier::NoColor,
    )
    .unwrap();
    let error_no_color = EmberSprite::new(
        PetState::WaitingInput {
            kind: AlertKind::Error,
        },
        0,
        SpriteTier::Standard,
        ColorTier::NoColor,
    )
    .unwrap();

    for sprite in [&completed_no_color, &input_no_color, &error_no_color] {
        let buffer = render_sprite(48, 18, Rect::new(0, 0, 48, 18), sprite);
        assert!(
            buffer
                .content()
                .iter()
                .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset)
        );
        let ansi = sprite.serialize_rows_ansi().join("\n");
        assert!(!ansi.contains('\x1b'));
    }

    let completed_plain = completed_no_color.serialize_rows_plain().join("\n");
    let input_plain = input_no_color.serialize_rows_plain().join("\n");
    let error_plain = error_no_color.serialize_rows_plain().join("\n");
    assert_eq!(input_plain, error_plain);
    assert!(completed_plain.contains('#'));
    assert!(completed_plain.contains('.'));
    assert!(completed_plain.contains('o'));
    let all_plain = format!("{completed_plain}\n{input_plain}");
    for character in ['@', ':', '_', '*'] {
        assert!(
            all_plain.contains(character),
            "NoColor ASCII output should preserve baked palette detail '{character}'"
        );
    }
    assert!(!input_plain.contains('?'));
    assert!(!input_plain.contains('!'));
    assert!(
        !completed_plain.contains('\u{2580}')
            && !completed_plain.contains('\u{2584}')
            && !completed_plain.contains('\u{2588}')
    );

    for env in [
        env_from(&[("NO_COLOR", "1")], HostPlatform::Unix),
        env_from(&[("TERM", "dumb")], HostPlatform::Unix),
    ] {
        let caps = detect_capabilities_with_env(&env, ColorMode::Auto);
        assert_eq!(caps.color_tier, ColorTier::NoColor);
        let sprite = EmberSprite::new(
            PetState::Completed,
            0,
            SpriteTier::Standard,
            caps.color_tier,
        )
        .unwrap();
        assert!(!sprite.serialize_rows_ansi().join("\n").contains('\x1b'));
    }
}

#[test]
fn responsive_selector_and_size_sweep_match_prd_breakpoints() {
    let cases = [
        ((120, 40), SpriteTier::Standard),
        ((80, 24), SpriteTier::Standard),
        ((60, 20), SpriteTier::Compact),
        ((39, 22), SpriteTier::Minimal),
        ((50, 14), SpriteTier::Compact),
        ((40, 12), SpriteTier::Minimal),
        ((24, 10), SpriteTier::Hidden),
        ((10, 6), SpriteTier::Hidden),
        ((1, 1), SpriteTier::Hidden),
    ];

    for ((cols, rows), expected) in cases {
        assert_eq!(
            select_tier(cols, rows, false),
            expected,
            "tier for {cols}x{rows}"
        );
    }

    assert_eq!(select_tier(120, 40, true), SpriteTier::Compact);
    assert_eq!(select_tier(39, 22, true), SpriteTier::Minimal);
    assert_eq!(select_tier(24, 10, true), SpriteTier::Hidden);

    for ((cols, rows), expected) in cases {
        let tier = select_tier(cols, rows, false);
        assert_eq!(tier, expected);
        for state in all_states() {
            for color_tier in [ColorTier::TrueColor, ColorTier::NoColor] {
                let sprite =
                    EmberSprite::new(state, 0, tier, color_tier).expect("valid sprite frame");
                let buffer = render_sprite(cols, rows, Rect::new(0, 0, cols, rows), &sprite);
                assert!(
                    buffer
                        .content()
                        .iter()
                        .all(|cell| cell.symbol().cell_width() == 1)
                );
            }
        }
    }
}

#[test]
fn widget_honors_indent_and_clips_to_area_and_buffer_bounds() {
    let sprite = EmberSprite::new(
        PetState::Idle,
        0,
        SpriteTier::Standard,
        ColorTier::TrueColor,
    )
    .unwrap();

    let wide_area = Rect::new(5, 2, 50, 18);
    let wide_buffer = render_sprite(60, 22, wide_area, &sprite);
    let wide_positions = non_default_positions(&wide_buffer);
    let wide_min_x = wide_positions.iter().map(|(x, _)| *x).min().unwrap();
    assert!(wide_min_x >= 7);
    for &(x, y) in &wide_positions {
        assert!(wide_area.contains(Position::new(x, y)));
        assert!((7..47).contains(&x));
        assert!((2..18).contains(&y));
    }
    for y in 0..22_u16 {
        for x in 0..60_u16 {
            let position = Position::new(x, y);
            if !wide_area.contains(position) {
                assert!(is_default_cell(&wide_buffer[position]));
            }
        }
    }

    let tight_area = Rect::new(5, 2, 40, 16);
    let tight_buffer = render_sprite(60, 22, tight_area, &sprite);
    let tight_positions = non_default_positions(&tight_buffer);
    let tight_min_x = tight_positions.iter().map(|(x, _)| *x).min().unwrap();
    assert_eq!(wide_min_x, tight_min_x + 2);
    for &(x, y) in &tight_positions {
        assert!(tight_area.contains(Position::new(x, y)));
    }

    let clipped_buffer = render_sprite(50, 20, Rect::new(8, 2, 20, 5), &sprite);
    let clipped_positions = non_default_positions(&clipped_buffer);
    assert!(!clipped_positions.is_empty());
    for &(x, y) in &clipped_positions {
        assert!((8..28).contains(&x));
        assert!((2..7).contains(&y));
    }
}

#[test]
fn frame_grids_match_dimensions_reserve_indicator_columns_and_align_with_scheduler() {
    let mut seen_standard_tokens = Vec::new();

    for state in all_states() {
        assert_eq!(
            frame_count(state),
            animation_spec(state).frame_count,
            "sprite and animation frame counts must align for {state:?}"
        );
        assert!(frame(state, SpriteTier::Standard, frame_count(state)).is_none());

        for frame_index in 0..frame_count(state) {
            let standard = standard_grid(state, frame_index).unwrap();
            assert_eq!((standard.width(), standard.height()), (40, 32));
            assert!(standard.tokens().contains(&PixelToken::Orange));
            assert!(standard.tokens().contains(&PixelToken::Cream));
            assert!(standard.tokens().contains(&PixelToken::Charcoal));
            for token in standard.tokens() {
                if !seen_standard_tokens.contains(token) {
                    seen_standard_tokens.push(*token);
                }
            }

            let compact = compact_grid(state, frame_index).unwrap();
            assert_eq!((compact.width(), compact.height()), (28, 22));
            assert!(compact.tokens().contains(&PixelToken::Orange));
            assert!(compact.tokens().contains(&PixelToken::Cream));
            assert!(compact.tokens().contains(&PixelToken::Charcoal));

            for tier in [
                SpriteTier::Standard,
                SpriteTier::Compact,
                SpriteTier::Minimal,
                SpriteTier::Hidden,
            ] {
                let ember_frame = frame(state, tier, frame_index).unwrap();
                assert!(ember_frame.indicator.is_none());
                assert!(ember_frame.indicator_cell().is_none());
            }

            let badge = minimal_badge(state, frame_index).unwrap();
            assert!(badge.len() <= MINIMAL_CELL_WIDTH as usize);
            assert!(badge.is_ascii());

            let hidden = frame(state, SpriteTier::Hidden, frame_index).unwrap();
            assert_eq!((hidden.grid.width(), hidden.grid.height()), (0, 0));
            assert!(hidden.badge.is_none());
        }
    }

    for shading_token in [
        PixelToken::OrangeShadow,
        PixelToken::CreamShadow,
        PixelToken::Brown,
        PixelToken::Golden,
    ] {
        assert!(
            seen_standard_tokens.contains(&shading_token),
            "baked palette detail {shading_token:?} should appear in Standard frames"
        );
    }

    for frame_index in 0..frame_count(PetState::Idle) {
        let grid = standard_grid(PetState::Idle, frame_index).unwrap();
        let has_golden = grid.tokens().contains(&PixelToken::Golden);
        assert_eq!(
            has_golden,
            frame_index >= 2,
            "idle Z frames must be baked into frames 3-4 only"
        );
    }
    for frame_index in 0..frame_count(PetState::Completed) {
        assert!(
            standard_grid(PetState::Completed, frame_index)
                .unwrap()
                .tokens()
                .contains(&PixelToken::Golden)
        );
    }
    for frame_index in 0..frame_count(PetState::WaitingInput {
        kind: AlertKind::Input,
    }) {
        assert!(
            standard_grid(
                PetState::WaitingInput {
                    kind: AlertKind::Input,
                },
                frame_index
            )
            .unwrap()
            .tokens()
            .contains(&PixelToken::Golden)
        );
        assert!(
            compact_grid(
                PetState::WaitingInput {
                    kind: AlertKind::Error,
                },
                frame_index
            )
            .unwrap()
            .tokens()
            .contains(&PixelToken::Golden)
        );
    }
}

#[test]
fn token_grid_parser_rejects_invalid_shapes() {
    assert!(TokenGrid::from_rows(&[]).is_err());
    assert!(TokenGrid::from_rows(&["TT", "T"]).is_err());
    assert!(TokenGrid::from_rows(&["TX"]).is_err());
    assert_eq!(TokenGrid::from_rows(&["TOC", "KRY"]).unwrap().width(), 3);
}

#[test]
fn core_state_remains_free_of_ratatui_crossterm_tokio_and_io_dependencies() {
    let sources = [
        (
            "core_state/mod.rs",
            include_str!("../src/core_state/mod.rs"),
        ),
        (
            "core_state/events.rs",
            include_str!("../src/core_state/events.rs"),
        ),
        (
            "core_state/clock.rs",
            include_str!("../src/core_state/clock.rs"),
        ),
    ];
    let forbidden = [
        "ratatui",
        "crossterm",
        "tokio",
        "notify",
        "serde_json",
        "std::fs",
        "std::net",
        "std::process",
        "std::env",
        "std::io",
    ];

    for (name, source) in sources {
        for token in forbidden {
            assert!(
                !source.contains(token),
                "{name} must not reference forbidden dependency '{token}'"
            );
        }
    }
}
