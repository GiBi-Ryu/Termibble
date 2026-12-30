use ratatui::layout::Rect;

use crate::sprite_engine::capability::GraphicsProtocol;
use crate::sprite_engine::frames::TokenGrid;
use crate::sprite_engine::palette::PixelToken;

pub const KITTY_IMAGE_ID: u32 = 7001;
pub const MAX_GRAPHICS_SCALE: u32 = 4;
const KITTY_CHUNK_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPixels {
    pub width: u16,
    pub height: u16,
}

impl Default for CellPixels {
    fn default() -> Self {
        Self {
            width: 8,
            height: 16,
        }
    }
}

impl CellPixels {
    pub fn detect() -> Self {
        match crossterm::terminal::window_size() {
            Ok(window)
                if window.columns > 0
                    && window.rows > 0
                    && window.width > 0
                    && window.height > 0 =>
            {
                let width = u16::try_from(u32::from(window.width) / u32::from(window.columns))
                    .unwrap_or(8)
                    .clamp(4, 64);
                let height = u16::try_from(u32::from(window.height) / u32::from(window.rows))
                    .unwrap_or(16)
                    .clamp(4, 64);
                Self { width, height }
            }
            _ => Self::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsPlacement {
    pub scale: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Occupied cell footprint of the scaled image.
    pub cells: (u16, u16),
    /// Absolute cell origin inside the terminal frame.
    pub origin: (u16, u16),
}

pub fn choose_graphics_placement(
    mascot: Rect,
    native_width: usize,
    native_height: usize,
    cell_pixels: CellPixels,
) -> Option<GraphicsPlacement> {
    if mascot.width == 0 || mascot.height == 0 || native_width == 0 || native_height == 0 {
        return None;
    }
    let cell_width = u32::from(cell_pixels.width.max(1));
    let cell_height = u32::from(cell_pixels.height.max(1));
    let budget_width = u32::from(mascot.width) * cell_width;
    let budget_height = u32::from(mascot.height) * cell_height;
    let fit_width = budget_width / u32::try_from(native_width).ok()?;
    let fit_height = budget_height / u32::try_from(native_height).ok()?;
    let scale = fit_width.min(fit_height).min(MAX_GRAPHICS_SCALE);
    if scale == 0 {
        return None;
    }
    let pixel_width = u32::try_from(native_width).ok()? * scale;
    let pixel_height = u32::try_from(native_height).ok()? * scale;
    let cells_width = u16::try_from(pixel_width.div_ceil(cell_width))
        .ok()?
        .min(mascot.width);
    let cells_height = u16::try_from(pixel_height.div_ceil(cell_height))
        .ok()?
        .min(mascot.height);
    let origin_x = if mascot.x == 0 {
        mascot
            .x
            .saturating_add(2_u16.min(mascot.width.saturating_sub(cells_width)))
    } else {
        mascot
            .x
            .saturating_add(mascot.width.saturating_sub(cells_width) / 2)
    };
    let origin_y = mascot.bottom().saturating_sub(cells_height);
    Some(GraphicsPlacement {
        scale,
        pixel_width,
        pixel_height,
        cells: (cells_width, cells_height),
        origin: (origin_x, origin_y),
    })
}

/// Wrap a protocol image payload with cursor save/position/restore so the
/// graphics layer never disturbs the hardware cursor used by Codex.
pub fn position_and_encode(
    protocol: GraphicsProtocol,
    grid: &TokenGrid,
    placement: &GraphicsPlacement,
) -> Vec<u8> {
    let payload = encode_protocol(protocol, grid, placement.scale);
    if payload.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(payload.len() + 32);
    out.extend_from_slice(b"\x1b7");
    out.extend_from_slice(
        format!(
            "\x1b[{};{}H",
            placement.origin.1.saturating_add(1),
            placement.origin.0.saturating_add(1)
        )
        .as_bytes(),
    );
    out.extend_from_slice(&payload);
    out.extend_from_slice(b"\x1b8");
    out
}

pub fn encode_protocol(protocol: GraphicsProtocol, grid: &TokenGrid, scale: u32) -> Vec<u8> {
    match protocol {
        GraphicsProtocol::Sixel => encode_sixel(grid, scale),
        GraphicsProtocol::Kitty => encode_kitty(grid, scale, KITTY_IMAGE_ID),
        GraphicsProtocol::Iterm2 => encode_iterm2(grid, scale),
        GraphicsProtocol::HalfBlock => Vec::new(),
    }
}

/// Build a sequence that erases the previous image cell rectangle and removes
/// any persistent Kitty image. Safe to emit before/after any frame redraw.
pub fn clear_rect_sequence(protocol: GraphicsProtocol, rect: Rect) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b7\x1b[0m");
    if rect.width > 0 && rect.height > 0 {
        let spaces = " ".repeat(usize::from(rect.width));
        for row in rect.y..rect.bottom() {
            out.extend_from_slice(
                format!(
                    "\x1b[{};{}H",
                    row.saturating_add(1),
                    rect.x.saturating_add(1)
                )
                .as_bytes(),
            );
            out.extend_from_slice(spaces.as_bytes());
        }
    }
    if protocol == GraphicsProtocol::Kitty {
        out.extend_from_slice(kitty_delete_sequence(KITTY_IMAGE_ID).as_slice());
    }
    out.extend_from_slice(b"\x1b8");
    out
}

pub fn kitty_delete_sequence(image_id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={image_id},q=2;\x1b\\").into_bytes()
}

/// Encode an indexed `TokenGrid` as a valid Sixel DCS stream using exact
/// integer nearest-neighbor scaling and a transparent background.
pub fn encode_sixel(grid: &TokenGrid, scale: u32) -> Vec<u8> {
    let scale = scale.max(1);
    let width = grid.width().saturating_mul(scale as usize);
    let height = grid.height().saturating_mul(scale as usize);
    if width == 0 || height == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    // P2=1 selects transparent background; raster attributes define exact size.
    out.extend_from_slice(b"\x1bP0;1;0q");
    out.extend_from_slice(format!("\"1;1;{width};{height}").as_bytes());
    for (index, token) in PixelToken::ALL.iter().enumerate() {
        if let Some((red, green, blue)) = token.rgb() {
            let r = (u32::from(red) * 100 + 127) / 255;
            let g = (u32::from(green) * 100 + 127) / 255;
            let b = (u32::from(blue) * 100 + 127) / 255;
            out.extend_from_slice(format!("#{index};2;{r};{g};{b}").as_bytes());
        }
    }

    let bands = height.div_ceil(6);
    let mut column_bits = Vec::with_capacity(width);
    for band in 0..bands {
        let base_y = band * 6;
        let mut first_color = true;
        for (color_index, token) in PixelToken::ALL.iter().enumerate() {
            if *token == PixelToken::Transparent {
                continue;
            }
            column_bits.clear();
            let mut any = false;
            for x in 0..width {
                let mut bits = 0_u8;
                for bit in 0..6 {
                    let y = base_y + bit;
                    if y >= height {
                        break;
                    }
                    let source_x = x / scale as usize;
                    let source_y = y / scale as usize;
                    if grid.get(source_x, source_y) == *token {
                        bits |= 1 << bit;
                    }
                }
                if bits != 0 {
                    any = true;
                }
                column_bits.push(bits);
            }
            if !any {
                continue;
            }
            if !first_color {
                out.push(b'$');
            }
            first_color = false;
            out.extend_from_slice(format!("#{color_index}").as_bytes());
            write_sixel_rle(&mut out, &column_bits);
        }
        if band + 1 < bands {
            out.push(b'-');
        }
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

fn write_sixel_rle(out: &mut Vec<u8>, bits: &[u8]) {
    let mut index = 0;
    while index < bits.len() {
        let value = bits[index];
        let character = 63 + value;
        let mut run_end = index + 1;
        while run_end < bits.len() && bits[run_end] == value {
            run_end += 1;
        }
        let count = run_end - index;
        if count >= 4 {
            out.extend_from_slice(format!("!{count}").as_bytes());
            out.push(character);
        } else {
            for _ in 0..count {
                out.push(character);
            }
        }
        index = run_end;
    }
}

/// Encode as chunked Kitty graphics raw RGBA (f=32) with alpha=0 for
/// transparent pixels and nearest-neighbor integer scaling.
pub fn encode_kitty(grid: &TokenGrid, scale: u32, image_id: u32) -> Vec<u8> {
    let scale = scale.max(1);
    let width = grid.width().saturating_mul(scale as usize);
    let height = grid.height().saturating_mul(scale as usize);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let rgba = scaled_rgba(grid, scale);
    let encoded = base64_encode(&rgba);
    let chunks = encoded.as_bytes().chunks(KITTY_CHUNK_BYTES);
    let total = chunks.len();
    let mut out = Vec::new();
    for (index, chunk) in chunks.enumerate() {
        let more = index + 1 < total;
        out.extend_from_slice(b"\x1b_G");
        if index == 0 {
            out.extend_from_slice(
                format!(
                    "a=T,f=32,s={width},v={height},i={image_id},q=2{};",
                    if more { ",m=1" } else { "" }
                )
                .as_bytes(),
            );
        } else {
            out.extend_from_slice(format!("m={};", u8::from(more)).as_bytes());
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// Encode as an iTerm2 OSC 1337 inline PNG using uncompressed zlib blocks.
pub fn encode_iterm2(grid: &TokenGrid, scale: u32) -> Vec<u8> {
    let scale = scale.max(1);
    let width = grid.width().saturating_mul(scale as usize);
    let height = grid.height().saturating_mul(scale as usize);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let rgba = scaled_rgba(grid, scale);
    let png = encode_png_rgba(
        u32::try_from(width).unwrap_or(u32::MAX),
        u32::try_from(height).unwrap_or(u32::MAX),
        &rgba,
    );
    let encoded = base64_encode(&png);
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "\x1b]1337;File=inline=1;preserveAspectRatio=0;width={width}px;height={height}px;doNotMoveCursor=1:"
        )
        .as_bytes(),
    );
    out.extend_from_slice(encoded.as_bytes());
    out.push(0x07);
    out
}

fn scaled_rgba(grid: &TokenGrid, scale: u32) -> Vec<u8> {
    let width = grid.width().saturating_mul(scale as usize);
    let height = grid.height().saturating_mul(scale as usize);
    let mut rgba = Vec::with_capacity(width.saturating_mul(height).saturating_mul(4));
    for y in 0..height {
        let source_y = y / scale as usize;
        for x in 0..width {
            let source_x = x / scale as usize;
            match grid.get(source_x, source_y).rgb() {
                Some((red, green, blue)) => rgba.extend_from_slice(&[red, green, blue, 255]),
                None => rgba.extend_from_slice(&[0, 0, 0, 0]),
            }
        }
    }
    rgba
}

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut png = Vec::new();
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);

    let row_bytes = usize::try_from(width).unwrap_or(0).saturating_mul(4);
    let mut raw = Vec::with_capacity((row_bytes + 1).saturating_mul(height as usize));
    for y in 0..height as usize {
        raw.push(0);
        let start = y.saturating_mul(row_bytes);
        let end = start.saturating_add(row_bytes).min(rgba.len());
        if start < rgba.len() {
            raw.extend_from_slice(&rgba[start..end]);
        }
    }
    let compressed = zlib_store(&raw);
    write_png_chunk(&mut png, b"IDAT", &compressed);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    if data.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    } else {
        let mut offset = 0;
        while offset < data.len() {
            let chunk_length = (data.len() - offset).min(65_535);
            let is_final = offset + chunk_length == data.len();
            out.push(u8::from(is_final));
            let length = u16::try_from(chunk_length).unwrap_or(u16::MAX);
            out.extend_from_slice(&length.to_le_bytes());
            out.extend_from_slice(&(!length).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + chunk_length]);
            offset += chunk_length;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1_u32;
    let mut b = 0_u32;
    for byte in data {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let third = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let combined = (first << 16) | (second << 8) | third;
        output.push(TABLE[((combined >> 18) & 0x3F) as usize] as char);
        output.push(TABLE[((combined >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            output.push(TABLE[((combined >> 6) & 0x3F) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[(combined & 0x3F) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}
