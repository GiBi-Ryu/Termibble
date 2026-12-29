#!/usr/bin/env python3
"""Offline Ember sprite baker for Termibble.

Reads finalized source artwork from:
    assets/sprites/ember/<state>/frame-*.png

Pre-processes each PNG (background/gap cleanup, shared cross-state scale,
bottom paw-baseline alignment, crisp mode sampling, palette quantization) and
generates:
    src/sprite_engine/frames.rs

Runtime Termibble code performs zero PNG loading. This script requires Pillow
and NumPy for offline baking only:
    python -m pip install pillow numpy

Run from the repository root in Windows PowerShell:
    python scripts/bake_sprites.py
    python scripts/bake_sprites.py --preview
"""

from __future__ import annotations

import argparse
import math
import os
import re
import sys
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

try:
    import numpy as np
    from PIL import Image
except ImportError as exc:  # pragma: no cover - startup dependency message
    raise SystemExit(
        "Missing offline baking dependency. Run: "
        "python -m pip install pillow numpy"
    ) from exc


STATE_ORDER = ("idle", "working", "completed", "waiting_input")
EXPECTED_FRAME_COUNTS = {
    "idle": 4,
    "working": 6,
    "completed": 4,
    "waiting_input": 4,
}

STANDARD_WIDTH = 20
STANDARD_HEIGHT = 10
COMPACT_WIDTH = 12
COMPACT_HEIGHT = 6

# Index 0 is always transparent. Keep this table synchronized with palette.rs.
PALETTE = [
    ("T", "Transparent", (0, 0, 0)),
    ("O", "Orange", (0xF8, 0x49, 0x0F)),
    ("D", "OrangeShadow", (0xD6, 0x3A, 0x0C)),
    ("C", "Cream", (0xFF, 0xF3, 0xE0)),
    ("S", "CreamShadow", (0xF6, 0xC7, 0x8D)),
    ("K", "Charcoal", (0x2B, 0x25, 0x23)),
    ("B", "Brown", (0x4B, 0x30, 0x29)),
    ("Y", "Golden", (0xFF, 0xD1, 0x66)),
    ("R", "Red", (0xFF, 0x5A, 0x36)),
]
TOKEN_CHARS = [entry[0] for entry in PALETTE]
PALETTE_RGB = np.array([entry[2] for entry in PALETTE], dtype=np.int32)
TOKEN_PRIORITY = {
    "T": 0,
    "B": 1,
    "D": 2,
    "O": 3,
    "S": 4,
    "C": 5,
    "Y": 6,
    "R": 7,
    "K": 8,
}

WORD_NUMBERS = {
    "zero": 0,
    "one": 1,
    "two": 2,
    "three": 3,
    "four": 4,
    "five": 5,
    "six": 6,
    "seven": 7,
    "eight": 8,
    "nine": 9,
}
WORD_NAMES = {value: key for key, value in WORD_NUMBERS.items()}

SOURCE_SAMPLE_OFFSETS = (-0.36, -0.18, 0.0, 0.18, 0.36)
MAX_GLINT_AREA = 512
GLINT_DARK_THRESHOLD = 0.35
GLINT_DARK_PATCH_RADIUS = 20


class BakeError(RuntimeError):
    """Raised when source assets are missing or invalid."""


@dataclass(frozen=True)
class FrameSource:
    state: str
    index: int
    path: Path


@dataclass
class CleanFrame:
    source: FrameSource
    rgb: np.ndarray
    foreground: np.ndarray
    tokens: np.ndarray
    bbox: tuple[int, int, int, int]
    glints: list[tuple[int, int]]
    removed_border_white: int
    removed_interior_white: int


def parse_frame_index(path: Path) -> int | None:
    match = re.fullmatch(r"frame[-_](.+)\.png", path.name, flags=re.IGNORECASE)
    if not match:
        return None
    suffix = match.group(1).lower()
    if suffix.isdigit():
        return int(suffix)
    return WORD_NUMBERS.get(suffix)


def expected_missing_paths(
    state_dir: Path, existing: list[FrameSource], expected_count: int
) -> list[Path]:
    start = 0 if any(frame.index == 0 for frame in existing) else 1
    expected_indices = range(start, start + expected_count)
    present_indices = {frame.index for frame in existing}
    missing_indices = [index for index in expected_indices if index not in present_indices]

    numeric_paths = bool(existing) and all(
        re.fullmatch(r"frame[-_]\d+\.png", frame.path.name, flags=re.IGNORECASE)
        for frame in existing
    )
    if numeric_paths:
        prefix = re.fullmatch(
            r"(frame[-_])\d+\.png", existing[0].path.name, flags=re.IGNORECASE
        )
        assert prefix is not None
        style = prefix.group(1)
        return [state_dir / f"{style}{index}.png" for index in missing_indices]

    return [
        state_dir / f"frame-{WORD_NAMES.get(index, str(index))}.png"
        for index in missing_indices
    ]


def discover_frames(assets_root: Path) -> dict[str, list[FrameSource]]:
    discovered: dict[str, list[FrameSource]] = {}
    missing_messages: list[str] = []

    for state in STATE_ORDER:
        state_dir = assets_root / state
        expected_count = EXPECTED_FRAME_COUNTS[state]
        if not state_dir.is_dir():
            missing_messages.append(f"{state_dir} (missing directory)")
            continue

        candidates = {
            path.resolve()
            for pattern in ("frame-*.png", "frame_*.png")
            for path in state_dir.glob(pattern)
            if path.is_file()
        }

        parsed: list[FrameSource] = []
        invalid: list[Path] = []
        for path in sorted(candidates):
            index = parse_frame_index(path)
            if index is None:
                invalid.append(path)
            else:
                parsed.append(FrameSource(state=state, index=index, path=path))

        if invalid:
            missing_messages.append(
                "Unrecognized frame filename(s): "
                + ", ".join(str(path) for path in invalid)
            )
            continue

        parsed.sort(key=lambda frame: frame.index)
        if len(parsed) < expected_count:
            missing_paths = expected_missing_paths(state_dir, parsed, expected_count)
            missing_messages.extend(str(path) for path in missing_paths)
            continue
        if len(parsed) != expected_count:
            extra = ", ".join(str(frame.path) for frame in parsed[expected_count:])
            missing_messages.append(
                f"{state_dir} has {len(parsed)} frames, expected {expected_count}; "
                f"unexpected extra: {extra}"
            )
            continue

        indices = [frame.index for frame in parsed]
        if indices != list(range(indices[0], indices[0] + expected_count)):
            missing_paths = expected_missing_paths(state_dir, parsed, expected_count)
            missing_messages.extend(str(path) for path in missing_paths)
            continue

        discovered[state] = parsed

    if missing_messages:
        raise BakeError(
            "Sprite asset verification failed; refusing to fabricate placeholders.\n"
            + "\n".join(f"  - {message}" for message in missing_messages)
        )

    return discovered


def connected_components(mask: np.ndarray) -> list[list[tuple[int, int]]]:
    ys, xs = np.where(mask)
    remaining = set(zip(xs.tolist(), ys.tolist()))
    components: list[list[tuple[int, int]]] = []

    while remaining:
        start = remaining.pop()
        stack = [start]
        component = [start]
        while stack:
            x, y = stack.pop()
            for dx in (-1, 0, 1):
                for dy in (-1, 0, 1):
                    if dx == 0 and dy == 0:
                        continue
                    neighbor = (x + dx, y + dy)
                    if neighbor in remaining:
                        remaining.remove(neighbor)
                        stack.append(neighbor)
                        component.append(neighbor)
        components.append(component)
    return components


def quantize_foreground(
    rgb: np.ndarray, foreground: np.ndarray
) -> np.ndarray:
    tokens = np.zeros(foreground.shape, dtype=np.uint8)
    pixels = rgb[foreground].astype(np.int32)
    palette = PALETTE_RGB[1:]
    result = np.empty(len(pixels), dtype=np.uint8)

    chunk_size = 200_000
    for start in range(0, len(pixels), chunk_size):
        chunk = pixels[start : start + chunk_size]
        difference = chunk[:, None, :] - palette[None, :, :]
        distances = (difference * difference).sum(axis=2)
        result[start : start + len(chunk)] = 1 + np.argmin(distances, axis=1).astype(
            np.uint8
        )

    tokens[foreground] = result
    return tokens


def clean_frame(source: FrameSource) -> CleanFrame:
    image = Image.open(source.path).convert("RGBA")
    rgba = np.asarray(image, dtype=np.uint8)
    height, width = rgba.shape[:2]
    rgb = rgba[:, :, :3]
    alpha = rgba[:, :, 3]
    foreground = alpha >= 128

    channel_min = np.min(rgb, axis=2)
    channel_max = np.max(rgb, axis=2)
    # Neutral white only: warm cream fur (R-B >= ~31) never enters this mask.
    near_white = foreground & (channel_min >= 236) & ((channel_max - channel_min) <= 20)

    removed_border = 0
    removed_gaps = 0
    glints: list[tuple[int, int]] = []

    # Border flood-fill over neutral-white candidates. Transparent source pixels
    # are already outside the foreground mask, so both forms of background are
    # stripped without touching warm cream fur.
    for component in connected_components(near_white):
        touches_border = any(
            x == 0 or x == width - 1 or y == 0 or y == height - 1
            for x, y in component
        )
        if touches_border:
            for x, y in component:
                foreground[y, x] = False
            removed_border += len(component)
            continue

        area = len(component)
        if area > MAX_GLINT_AREA:
            for x, y in component:
                foreground[y, x] = False
            removed_gaps += area
            continue

        cx = round(sum(x for x, _ in component) / area)
        cy = round(sum(y for _, y in component) / area)
        y0 = max(0, cy - GLINT_DARK_PATCH_RADIUS)
        y1 = min(height, cy + GLINT_DARK_PATCH_RADIUS + 1)
        x0 = max(0, cx - GLINT_DARK_PATCH_RADIUS)
        x1 = min(width, cx + GLINT_DARK_PATCH_RADIUS + 1)
        patch_foreground = foreground[y0:y1, x0:x1]
        patch_rgb = rgb[y0:y1, x0:x1]
        foreground_count = int(patch_foreground.sum())
        if foreground_count:
            dark_count = int(
                (
                    patch_foreground
                    & (np.max(patch_rgb, axis=2) < 110)
                ).sum()
            )
            if dark_count / foreground_count >= GLINT_DARK_THRESHOLD:
                glints.append((cx, cy))

    ys, xs = np.where(foreground)
    if len(xs) == 0:
        raise BakeError(f"Frame became empty after cleanup: {source.path}")
    bbox = (int(xs.min()), int(ys.min()), int(xs.max()), int(ys.max()))
    tokens = quantize_foreground(rgb, foreground)

    return CleanFrame(
        source=source,
        rgb=rgb,
        foreground=foreground,
        tokens=tokens,
        bbox=bbox,
        glints=glints,
        removed_border_white=removed_border,
        removed_interior_white=removed_gaps,
    )


def bake_standard_grid(
    frame: CleanFrame,
    scale: float,
    anchor_x: float,
    bounce: int,
    baseline_ref: int,
) -> np.ndarray:
    height, width = STANDARD_HEIGHT, STANDARD_WIDTH
    grid = np.zeros((height, width), dtype=np.uint8)
    step = 1.0 / scale

    for gy in range(height):
        target_y = gy + 0.5
        source_y = baseline_ref - ((height - bounce) - target_y) / scale
        for gx in range(width):
            target_x = gx + 0.5
            source_x = anchor_x + (target_x - width / 2.0) / scale
            counts: Counter[int] = Counter()

            for offset_y in SOURCE_SAMPLE_OFFSETS:
                sample_y = int(round(source_y + offset_y * step))
                if sample_y < 0 or sample_y >= frame.tokens.shape[0]:
                    continue
                for offset_x in SOURCE_SAMPLE_OFFSETS:
                    sample_x = int(round(source_x + offset_x * step))
                    if sample_x < 0 or sample_x >= frame.tokens.shape[1]:
                        continue
                    token = int(frame.tokens[sample_y, sample_x])
                    if token:
                        counts[token] += 1

            if counts:
                grid[gy, gx] = max(
                    counts,
                    key=lambda token: (
                        counts[token],
                        TOKEN_PRIORITY[TOKEN_CHARS[token]],
                    ),
                )

    # Keep tiny neutral-white eye glints/highlights that would otherwise be
    # lost inside a larger downsampling stencil.
    amber_index = TOKEN_CHARS.index("Y")
    cream_index = TOKEN_CHARS.index("C")
    for source_x, source_y in frame.glints:
        gx = int(math.floor((source_x - anchor_x) * scale + width / 2.0))
        gy = int(
            math.floor(
                (height - bounce) - (baseline_ref - source_y) * scale
            )
        )
        if 0 <= gx < width and 0 <= gy < height:
            current = int(grid[gy, gx])
            if current not in (0, amber_index):
                grid[gy, gx] = cream_index

    return grid


def grid_to_rows(grid: np.ndarray) -> list[str]:
    return [
        "".join(TOKEN_CHARS[int(token)] for token in row)
        for row in grid.tolist()
    ]


def format_grid_array(grids: list[np.ndarray]) -> str:
    frames = []
    for grid in grids:
        rows = ",\n".join(f'        "{row}"' for row in grid_to_rows(grid))
        frames.append("    [\n" + rows + ",\n    ]")
    return "[\n" + ",\n".join(frames) + ",\n]"


def bake_all(
    assets_root: Path,
) -> tuple[
    dict[str, list[np.ndarray]],
    dict[str, object],
]:
    frame_sources = discover_frames(assets_root)
    cleaned: dict[str, list[CleanFrame]] = {
        state: [clean_frame(source) for source in frame_sources[state]]
        for state in STATE_ORDER
    }

    all_boxes = [
        frame.bbox
        for state in STATE_ORDER
        for frame in cleaned[state]
    ]
    union_min_x = min(box[0] for box in all_boxes)
    union_min_y = min(box[1] for box in all_boxes)
    union_max_x = max(box[2] for box in all_boxes)
    union_max_y = max(box[3] for box in all_boxes)
    union_width = union_max_x - union_min_x + 1
    union_height = union_max_y - union_min_y + 1
    scale = min(
        STANDARD_WIDTH / union_width,
        STANDARD_HEIGHT / union_height,
    )
    anchor_x = (union_min_x + union_max_x + 1) / 2.0

    grids: dict[str, list[np.ndarray]] = {}
    for state in STATE_ORDER:
        state_frames = cleaned[state]
        state_bottom = max(frame.bbox[3] for frame in state_frames)
        state_grids = []
        for frame in state_frames:
            baseline_ref = frame.bbox[3]
            bounce = 0
            if state == "working":
                offset_px = (state_bottom - frame.bbox[3]) * scale
                if offset_px > 0.05:
                    bounce = max(1, math.ceil(offset_px))
                    baseline_ref = state_bottom
            state_grids.append(
                bake_standard_grid(
                    frame=frame,
                    scale=scale,
                    anchor_x=anchor_x,
                    bounce=bounce,
                    baseline_ref=baseline_ref,
                )
            )
        grids[state] = state_grids

    metadata: dict[str, object] = {
        "scale": scale,
        "union_width": union_width,
        "union_height": union_height,
        "anchor_x": anchor_x,
        "palette_count": len(PALETTE),
        "source_files": {
            state: [frame.source.path.name for frame in cleaned[state]]
            for state in STATE_ORDER
        },
        "removed_border_white": sum(
            frame.removed_border_white
            for state in STATE_ORDER
            for frame in cleaned[state]
        ),
        "removed_interior_white": sum(
            frame.removed_interior_white
            for state in STATE_ORDER
            for frame in cleaned[state]
        ),
        "preserved_glints": sum(
            len(frame.glints) for state in STATE_ORDER for frame in cleaned[state]
        ),
    }
    return grids, metadata


RUST_TEMPLATE = r'''// @generated by scripts/bake_sprites.py -- do not edit manually.
//
// Source: assets/sprites/ember/<state>/frame-*.png
// Offline pipeline: border/interior white cleanup, shared cross-state scale,
// bottom paw-baseline alignment, crisp mode sampling, indexed palette baking.
// Palette entries: __PALETTE_SUMMARY__
//
// Zero runtime PNG loading: all frames are embedded palette-token grids.
// WAITING_INPUT is explicitly shared by AlertKind::Input and AlertKind::Error.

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
        // Attention details are baked into the source frames; never overlay.
        None
    }
}

const IDLE_STANDARD: [[&str; STANDARD_PIXEL_HEIGHT]; IDLE_FRAME_COUNT] = __IDLE__;
const WORKING_STANDARD: [[&str; STANDARD_PIXEL_HEIGHT]; WORKING_FRAME_COUNT] = __WORKING__;
const COMPLETED_STANDARD: [[&str; STANDARD_PIXEL_HEIGHT]; COMPLETED_FRAME_COUNT] = __COMPLETED__;
// ERROR is an explicit alias of this shared baked waiting_input frame set.
const WAITING_INPUT_STANDARD: [[&str; STANDARD_PIXEL_HEIGHT]; WAITING_INPUT_FRAME_COUNT] = __WAITING__;
const ERROR_STANDARD: [[&str; STANDARD_PIXEL_HEIGHT]; WAITING_INPUT_FRAME_COUNT] =
    WAITING_INPUT_STANDARD;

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
    [(0, 1), (1, 2), (2, 4), (4, 6), (6, 8), (8, 10)];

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

    let rows = match state {
        PetState::Idle => &IDLE_STANDARD[frame_index],
        PetState::Working => &WORKING_STANDARD[frame_index],
        PetState::Completed => &COMPLETED_STANDARD[frame_index],
        PetState::WaitingInput {
            kind: AlertKind::Input,
        } => &WAITING_INPUT_STANDARD[frame_index],
        PetState::WaitingInput {
            kind: AlertKind::Error,
        } => {
            // ERROR is an explicit alias of WAITING_INPUT; no separate sheet
            // and no runtime ?/! overlay exist.
            &ERROR_STANDARD[frame_index]
        }
    };
    Some(TokenGrid::from_rows(rows).expect("baked Ember frame grid must be valid"))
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
        PetState::WaitingInput { .. } => {
            // ERROR shares the baked waiting_input `?` badge.
            let suffix = match frame_index {
                0 => "",
                1 => ".",
                2 => "*",
                _ => ".*",
            };
            format!("[?]{suffix}")
        }
    })
}

pub fn frame(state: PetState, tier: SpriteTier, frame_index: usize) -> Option<EmberFrame> {
    if frame_index >= frame_count(state) {
        return None;
    }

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
        // Baked assets need no runtime ?/!/Z/sparkle overlay stamping.
        indicator: None,
    })
}

pub fn frames_for(state: PetState, tier: SpriteTier) -> Vec<EmberFrame> {
    (0..frame_count(state))
        .filter_map(|frame_index| frame(state, tier, frame_index))
        .collect()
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
        PixelToken::Brown => 1,
        PixelToken::OrangeShadow => 2,
        PixelToken::Orange => 3,
        PixelToken::CreamShadow => 4,
        PixelToken::Cream => 5,
        PixelToken::Golden => 6,
        PixelToken::Red => 7,
        PixelToken::Charcoal => 8,
    }
}
'''


def render_preview(grids: dict[str, list[np.ndarray]]) -> None:
    if os.name == "nt":
        os.system("")
        os.system("chcp 65001 > nul")
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")

    palette = {index: rgb for index, (_, _, rgb) in enumerate(PALETTE)}
    state_labels = {
        "idle": "IDLE",
        "working": "WORKING",
        "completed": "COMPLETED",
        "waiting_input": "WAITING_INPUT (?; shared by AlertKind::Error)",
    }

    for state in STATE_ORDER:
        grid = grids[state][0]
        print(f"\n=== {state_labels[state]} (Standard, baked frame 1) ===")
        for cell_y in range(STANDARD_HEIGHT // 2):
            line = ["  "]
            for x in range(STANDARD_WIDTH):
                top = int(grid[cell_y * 2, x])
                bottom = int(grid[cell_y * 2 + 1, x])
                if top == 0 and bottom == 0:
                    line.append("\x1b[0m ")
                elif top == bottom:
                    red, green, blue = palette[top]
                    line.append(
                        f"\x1b[0m\x1b[38;2;{red};{green};{blue}m█"
                    )
                elif bottom == 0:
                    red, green, blue = palette[top]
                    line.append(
                        f"\x1b[0m\x1b[38;2;{red};{green};{blue}m▀"
                    )
                elif top == 0:
                    red, green, blue = palette[bottom]
                    line.append(
                        f"\x1b[0m\x1b[38;2;{red};{green};{blue}m▄"
                    )
                else:
                    tr, tg, tb = palette[top]
                    br, bg, bb = palette[bottom]
                    line.append(
                        f"\x1b[38;2;{tr};{tg};{tb}m\x1b[48;2;{br};{bg};{bb}m▀"
                    )
            print("".join(line) + "\x1b[0m")


def write_frames_rs(
    output_path: Path, grids: dict[str, list[np.ndarray]]
) -> None:
    palette_summary = ", ".join(
        f"{index}={char} #{rgb[0]:02X}{rgb[1]:02X}{rgb[2]:02X}"
        for index, (char, _, rgb) in enumerate(PALETTE)
    )
    content = (
        RUST_TEMPLATE.replace("__PALETTE_SUMMARY__", palette_summary)
        .replace("__IDLE__", format_grid_array(grids["idle"]))
        .replace("__WORKING__", format_grid_array(grids["working"]))
        .replace("__COMPLETED__", format_grid_array(grids["completed"]))
        .replace("__WAITING__", format_grid_array(grids["waiting_input"]))
    )
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(content, encoding="utf-8", newline="\n")


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Bake finalized Ember PNG sprites into frames.rs"
    )
    parser.add_argument(
        "--assets-root",
        type=Path,
        default=Path("assets/sprites/ember"),
        help="Root folder containing idle/, working/, completed/, waiting_input/",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("src/sprite_engine/frames.rs"),
        help="Generated Rust frames module path",
    )
    parser.add_argument(
        "--preview",
        action="store_true",
        help="Print an ANSI truecolor half-block preview of all 4 states",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        grids, metadata = bake_all(args.assets_root)
    except BakeError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1

    write_frames_rs(args.output, grids)

    print("Baked Ember sprites successfully.")
    print(f"  Sources: {args.assets_root}")
    source_files = metadata["source_files"]
    assert isinstance(source_files, dict)
    for state in STATE_ORDER:
        names = source_files[state]
        print(f"  {state}: {len(grids[state])} frames ({', '.join(names)})")
    print(f"  Output: {args.output}")
    print(f"  Palette: {metadata['palette_count']} entries (index 0 = transparent)")
    print(
        "  Standard grid: "
        f"{STANDARD_WIDTH}x{STANDARD_HEIGHT} px -> "
        f"{STANDARD_WIDTH}x{STANDARD_HEIGHT // 2} cells"
    )
    print(
        "  Compact grid: "
        f"{COMPACT_WIDTH}x{COMPACT_HEIGHT} px -> "
        f"{COMPACT_WIDTH}x{COMPACT_HEIGHT // 2} cells"
    )
    print(f"  Shared scale: {metadata['scale']:.8f}")
    print(
        f"  Cleanup: removed {metadata['removed_border_white']} border-white px and "
        f"{metadata['removed_interior_white']} interior-gap white px; "
        f"preserved {metadata['preserved_glints']} tiny glint components and warm cream."
    )
    print(
        "  Alignment: one cross-state scale, shared bottom paw baseline, "
        "working bounce preserved."
    )

    if args.preview:
        render_preview(grids)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
