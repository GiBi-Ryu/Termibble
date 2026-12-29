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
    MINIMAL_CELL_WIDTH, SpriteTier, TokenGrid, compact_grid, frame, frame_count, minimal_badge,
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

#[test]
fn every_state_frame_and_tier_renders_with_width_one_glyphs_and_fixed_footprint() {
    let tiers = [
        (SpriteTier::Standard, 28_u16, 8_u16),
        (SpriteTier::Compact, 20, 6),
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

                let min_x = positions.iter().map(|(x, _)| *x).min().unwrap();
                let max_x = positions.iter().map(|(x, _)| *x).max().unwrap();
                let min_y = positions.iter().map(|(_, y)| *y).min().unwrap();
                let max_y = positions.iter().map(|(_, y)| *y).max().unwrap();
                assert_eq!(
                    min_x, origin_x,
                    "horizontal anchor must remain consistent for {state:?} {tier:?} frame {frame_index}"
                );
                assert_eq!(min_y, 0);
                assert!(max_x < origin_x + footprint_width);
                assert!(max_y < footprint_height);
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
                assert!(
                    !rendered_frames.contains(&plain),
                    "frame {frame_index} duplicates an earlier frame for {state:?} {tier:?}"
                );
                rendered_frames.push(plain);
            }
            assert_eq!(rendered_frames.len(), frame_count(state));
        }
    }
}

#[test]
fn waiting_input_renders_distinct_question_and_bang_indicators() {
    let input_state = PetState::WaitingInput {
        kind: AlertKind::Input,
    };
    let error_state = PetState::WaitingInput {
        kind: AlertKind::Error,
    };

    for (tier, width, height) in [
        (SpriteTier::Standard, 28_u16, 8_u16),
        (SpriteTier::Compact, 20, 6),
        (SpriteTier::Minimal, 16, 3),
    ] {
        let input = EmberSprite::new(input_state, 0, tier, ColorTier::TrueColor).unwrap();
        let error = EmberSprite::new(error_state, 0, tier, ColorTier::TrueColor).unwrap();
        let input_buffer = render_sprite(width, height, Rect::new(0, 0, width, height), &input);
        let error_buffer = render_sprite(width, height, Rect::new(0, 0, width, height), &error);

        let input_plain = input.serialize_rows_plain().join("\n");
        let error_plain = error.serialize_rows_plain().join("\n");
        assert!(input_plain.contains('?'));
        assert!(!input_plain.contains('!'));
        assert!(error_plain.contains('!'));
        assert!(!error_plain.contains('?'));

        if let Some((indicator_x, indicator_y)) = input.frame().indicator_cell() {
            let origin_x = 2;
            let x = origin_x + indicator_x;
            let position = Position::new(x, indicator_y);
            assert_eq!(input_buffer[position].symbol(), "?");
            assert_eq!(error_buffer[position].symbol(), "!");
            assert_eq!(input_buffer[position].fg, Color::Rgb(0xFF, 0xD1, 0x66));
            assert_eq!(error_buffer[position].fg, Color::Rgb(0xFF, 0x5A, 0x36));
            assert_eq!(input_buffer[position].bg, Color::Reset);
            assert_eq!(error_buffer[position].bg, Color::Reset);

            match tier {
                SpriteTier::Standard => assert!((17..=19).contains(&indicator_x)),
                SpriteTier::Compact => assert!((10..=11).contains(&indicator_x)),
                SpriteTier::Minimal | SpriteTier::Hidden => {}
            }
        }

        for frame_index in 0..frame_count(input_state) {
            let input_frame =
                EmberSprite::new(input_state, frame_index, tier, ColorTier::TrueColor).unwrap();
            let error_frame =
                EmberSprite::new(error_state, frame_index, tier, ColorTier::TrueColor).unwrap();
            assert_ne!(
                input_frame.serialize_rows_plain(),
                error_frame.serialize_rows_plain()
            );
        }
    }
}

#[test]
fn pixel_palette_matches_all_color_tiers_and_no_color_ascii_mapping() {
    let true_color_cases = [
        (PixelToken::Transparent, Color::Reset),
        (PixelToken::Orange, Color::Rgb(0xF8, 0x49, 0x0F)),
        (PixelToken::Cream, Color::Rgb(0xFF, 0xF3, 0xE0)),
        (PixelToken::Charcoal, Color::Rgb(0x2B, 0x25, 0x23)),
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
        (PixelToken::Cream, Color::Indexed(230)),
        (PixelToken::Charcoal, Color::Indexed(235)),
        (PixelToken::Golden, Color::Indexed(221)),
        (PixelToken::Red, Color::Indexed(203)),
    ];
    for (token, expected) in ansi256_cases {
        assert_eq!(token.color(ColorTier::Ansi256), expected);
    }

    let ansi16_cases = [
        (PixelToken::Transparent, Color::Reset),
        (PixelToken::Orange, Color::LightRed),
        (PixelToken::Cream, Color::White),
        (PixelToken::Charcoal, Color::DarkGray),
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
        PixelToken::Cream.no_color_char(),
        PixelToken::Charcoal.no_color_char(),
        PixelToken::Golden.no_color_char(),
        PixelToken::Red.no_color_char(),
    ];
    let mut sorted = ascii_chars.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 5);
    assert_eq!(PixelToken::Transparent.no_color_char(), ' ');
    assert_eq!(PixelToken::Orange.no_color_char(), '#');
    assert_eq!(PixelToken::Cream.no_color_char(), '.');
    assert_eq!(PixelToken::Charcoal.no_color_char(), 'o');
    assert_eq!(PixelToken::Golden.no_color_char(), '*');
    assert_eq!(PixelToken::Red.no_color_char(), '!');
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
        (orange, orange, "█", orange_rgb, Color::Reset),
        (orange, transparent, "▀", orange_rgb, Color::Reset),
        (transparent, cream, "▄", cream_rgb, Color::Reset),
        (orange, cream, "▀", orange_rgb, cream_rgb),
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
    let completed_buffer = render_sprite(28, 8, Rect::new(0, 0, 28, 8), &completed);
    let failed_buffer = render_sprite(28, 8, Rect::new(0, 0, 28, 8), &failed);

    for expected in [
        Color::Rgb(0xF8, 0x49, 0x0F),
        Color::Rgb(0xFF, 0xF3, 0xE0),
        Color::Rgb(0x2B, 0x25, 0x23),
        Color::Rgb(0xFF, 0xD1, 0x66),
        Color::Rgb(0xFF, 0x5A, 0x36),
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
    let buffer_256_completed = render_sprite(28, 8, Rect::new(0, 0, 28, 8), &completed_256);
    let buffer_256_failed = render_sprite(28, 8, Rect::new(0, 0, 28, 8), &failed_256);
    for expected in [
        Color::Indexed(202),
        Color::Indexed(230),
        Color::Indexed(235),
        Color::Indexed(221),
        Color::Indexed(203),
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
    let buffer_16_completed = render_sprite(28, 8, Rect::new(0, 0, 28, 8), &completed_16);
    let buffer_16_failed = render_sprite(28, 8, Rect::new(0, 0, 28, 8), &failed_16);
    for expected in [
        Color::LightRed,
        Color::White,
        Color::DarkGray,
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
        let buffer = render_sprite(28, 8, Rect::new(0, 0, 28, 8), sprite);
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
    assert!(completed_plain.contains('#'));
    assert!(completed_plain.contains('.'));
    assert!(completed_plain.contains('o'));
    assert!(input_plain.contains('?'));
    assert!(error_plain.contains('!'));
    assert!(
        !completed_plain.contains('▀')
            && !completed_plain.contains('▄')
            && !completed_plain.contains('█')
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
        ((24, 10), SpriteTier::Hidden),
        ((10, 6), SpriteTier::Hidden),
        ((1, 1), SpriteTier::Hidden),
    ];

    for ((cols, rows), expected) in cases {
        assert_eq!(select_tier(cols, rows, false), expected);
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

    let offset_area = Rect::new(5, 2, 25, 7);
    let buffer = render_sprite(40, 12, offset_area, &sprite);
    let positions = non_default_positions(&buffer);
    assert_eq!(positions.iter().map(|(x, _)| *x).min(), Some(7));
    assert_eq!(positions.iter().map(|(_, y)| *y).min(), Some(2));
    for &(x, y) in &positions {
        assert!(offset_area.contains(Position::new(x, y)));
        assert!((7..27).contains(&x));
        assert!((2..7).contains(&y));
    }
    let full_area = Rect::new(0, 0, 40, 12);
    for y in full_area.y..full_area.bottom() {
        for x in full_area.x..full_area.right() {
            let position = Position::new(x, y);
            if !offset_area.contains(position) {
                assert!(is_default_cell(&buffer[position]));
            }
        }
    }

    let tight_area = Rect::new(3, 1, 18, 6);
    let tight_buffer = render_sprite(30, 8, tight_area, &sprite);
    let tight_positions = non_default_positions(&tight_buffer);
    assert_eq!(tight_positions.iter().map(|(x, _)| *x).min(), Some(3));
    for &(x, y) in &tight_positions {
        assert!(tight_area.contains(Position::new(x, y)));
    }

    let clipped_buffer = render_sprite(12, 6, Rect::new(8, 2, 20, 5), &sprite);
    let clipped_positions = non_default_positions(&clipped_buffer);
    assert!(!clipped_positions.is_empty());
    for &(x, y) in &clipped_positions {
        assert!((8..12).contains(&x));
        assert!((2..6).contains(&y));
    }
}

#[test]
fn frame_grids_match_dimensions_reserve_indicator_columns_and_align_with_scheduler() {
    for state in all_states() {
        assert_eq!(
            frame_count(state),
            animation_spec(state).frame_count,
            "sprite and animation frame counts must align for {state:?}"
        );
        assert!(frame(state, SpriteTier::Standard, frame_count(state)).is_none());

        for frame_index in 0..frame_count(state) {
            let standard = standard_grid(state, frame_index).unwrap();
            assert_eq!((standard.width(), standard.height()), (20, 10));
            for y in 0..standard.height() {
                for x in 17..20 {
                    assert!(matches!(
                        standard.get(x, y),
                        PixelToken::Transparent | PixelToken::Golden | PixelToken::Red
                    ));
                }
            }

            assert!(standard.tokens().contains(&PixelToken::Cream));
            assert!((0..standard.height()).any(|y| standard.get(16, y) == PixelToken::Charcoal));

            let compact = compact_grid(state, frame_index).unwrap();
            assert_eq!((compact.width(), compact.height()), (12, 6));
            for y in 0..compact.height() {
                assert!(matches!(
                    compact.get(11, y),
                    PixelToken::Transparent | PixelToken::Golden | PixelToken::Red
                ));
            }

            let badge = minimal_badge(state, frame_index).unwrap();
            assert!(badge.len() <= MINIMAL_CELL_WIDTH as usize);
            assert!(badge.is_ascii());

            let hidden = frame(state, SpriteTier::Hidden, frame_index).unwrap();
            assert_eq!((hidden.grid.width(), hidden.grid.height()), (0, 0));
            assert!(hidden.badge.is_none());
        }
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
