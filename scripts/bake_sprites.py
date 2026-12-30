#!/usr/bin/env python3
"""Offline Ember sprite baker for Termibble.

Reads finalized source artwork from:
    assets/sprites/ember/<state>/frame-*.png

Pre-processes each PNG (native art-block grid detection, background/gap cleanup,
shared cross-state scale, bottom paw-baseline alignment, forward native-grid
sampling, palette quantization) and generates:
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

# Ember's source artwork is a 64x64 native pixel grid upscaled with a crisp
# 32px block stride on the 2048x2048 PNG canvas. Standard and Compact are
# baked directly from that native grid with one shared per-tier scale factor.
STANDARD_WIDTH = 40
STANDARD_HEIGHT = 32
COMPACT_WIDTH = 28
COMPACT_HEIGHT = 22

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

MIN_BLOCK_STRIDE = 4
MAX_BLOCK_STRIDE = 128
MIN_STRIDE_CORRELATION = 0.5
MAX_NATIVE_GLINT_BLOCKS = 2
GLINT_DARK_THRESHOLD = 0.35
GLINT_DARK_PATCH_RADIUS = 2


class BakeError(RuntimeError):
    """Raised when source assets are missing or invalid."""


@dataclass(frozen=True)
class FrameSource:
    state: str
    index: int
    path: Path


@dataclass
class NativeFrame:
    source: FrameSource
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


def detect_block_stride(image: Image.Image) -> int:
    """Detect the crisp native art-block stride via gradient autocorrelation."""
    rgba = np.asarray(image.convert("RGBA"), dtype=np.float32)
    height, width = rgba.shape[:2]
    if width < MIN_BLOCK_STRIDE * 4 or height < MIN_BLOCK_STRIDE * 4:
        raise BakeError(f"Source frame too small for native-grid detection: {image.size}")

    gx = np.abs(np.diff(rgba, axis=1)).sum(axis=(0, 2))
    gy = np.abs(np.diff(rgba, axis=0)).sum(axis=(1, 2))

    def best_period(signal: np.ndarray) -> tuple[float, int]:
        centered = signal - signal.mean()
        best_corr = -1.0
        best_period_value = 0
        limit = min(MAX_BLOCK_STRIDE, min(width, height) // 4)
        for period in range(MIN_BLOCK_STRIDE, limit + 1):
            if width % period != 0 or height % period != 0:
                continue
            first = centered[:-period]
            second = centered[period:]
            denom = math.sqrt(
                float((first * first).sum() * (second * second).sum())
            )
            if denom <= 1e-9:
                continue
            corr = float((first * second).sum()) / denom
            if corr > best_corr + 1e-6:
                best_corr = corr
                best_period_value = period
        return best_corr, best_period_value

    corr_x, period_x = best_period(gx)
    corr_y, period_y = best_period(gy)
    candidates = [
        (corr, period)
        for corr, period in ((corr_x, period_x), (corr_y, period_y))
        if period > 0 and corr >= MIN_STRIDE_CORRELATION
    ]
    if not candidates:
        raise BakeError(
            "Could not detect a crisp native art-block grid in the source PNGs."
        )
    # Both axes should agree for chunky square pixel art; prefer the smaller
    # period when one axis misses a beat (e.g. 64px detected instead of 32px).
    stride = min(period for _, period in candidates)
    if width % stride != 0 or height % stride != 0:
        raise BakeError(
            f"Detected block stride {stride} does not divide source size {width}x{height}."
        )
    return stride


def quantize_native_pixels(rgb: np.ndarray, foreground: np.ndarray) -> np.ndarray:
    tokens = np.zeros(foreground.shape, dtype=np.uint8)
    pixels = rgb[foreground].astype(np.int32)
    if len(pixels) == 0:
        return tokens
    palette = PALETTE_RGB[1:]
    difference = pixels[:, None, :] - palette[None, :, :]
    distances = (difference * difference).sum(axis=2)
    tokens[foreground] = 1 + np.argmin(distances, axis=1).astype(np.uint8)
    return tokens


def clean_native_frame(source: FrameSource, image: Image.Image, stride: int) -> NativeFrame:
    """Sample each native art block at its center and clean backgrounds/gaps."""
    rgba = np.asarray(image.convert("RGBA"), dtype=np.int32)
    height, width = rgba.shape[:2]
    blocks_y = height // stride
    blocks_x = width // stride
    blocks = rgba.reshape(blocks_y, stride, blocks_x, stride, 4)

    center = stride // 2
    start = max(0, center - 1)
    end = min(stride, center + 2)
    patch = blocks[:, start:end, :, start:end, :]
    rgb = patch[:, :, :, :, :3].mean(axis=(1, 3))
    alpha = patch[:, :, :, :, 3].mean(axis=(1, 3))
    foreground = alpha >= 128

    channel_min = rgb.min(axis=2)
    channel_max = rgb.max(axis=2)
    # Neutral white only: warm cream fur never enters this mask.
    near_white = foreground & (channel_min >= 236) & ((channel_max - channel_min) <= 20)

    removed_border = 0
    removed_gaps = 0
    glint_candidates: list[tuple[int, int]] = []

    for component in connected_components(near_white):
        touches_border = any(
            x == 0 or x == blocks_x - 1 or y == 0 or y == blocks_y - 1
            for x, y in component
        )
        if touches_border:
            for x, y in component:
                foreground[y, x] = False
            removed_border += len(component)
            continue

        area = len(component)
        cx = round(sum(x for x, _ in component) / area)
        cy = round(sum(y for _, y in component) / area)
        y0 = max(0, cy - GLINT_DARK_PATCH_RADIUS)
        y1 = min(blocks_y, cy + GLINT_DARK_PATCH_RADIUS + 1)
        x0 = max(0, cx - GLINT_DARK_PATCH_RADIUS)
        x1 = min(blocks_x, cx + GLINT_DARK_PATCH_RADIUS + 1)
        patch_foreground = foreground[y0:y1, x0:x1]
        patch_rgb = rgb[y0:y1, x0:x1]
        foreground_count = int(patch_foreground.sum())
        dark_count = 0
        if foreground_count:
            dark_count = int(
                (patch_foreground & (np.max(patch_rgb, axis=2) < 110)).sum()
            )
        is_glint = (
            area <= MAX_NATIVE_GLINT_BLOCKS
            and foreground_count > 0
            and dark_count / foreground_count >= GLINT_DARK_THRESHOLD
        )
        if is_glint:
            glint_candidates.append((cx, cy))
        else:
            for x, y in component:
                foreground[y, x] = False
            removed_gaps += area

    if not foreground.any():
        raise BakeError(f"Frame became empty after cleanup: {source.path}")

    tokens = quantize_native_pixels(rgb, foreground)

    # Locate tiny cream eye glints/highlights on the native grid so the
    # forward sampler never loses them to a colliding outline pixel.
    cream_index = TOKEN_CHARS.index("C")
    charcoal_index = TOKEN_CHARS.index("K")
    brown_index = TOKEN_CHARS.index("B")
    glints: list[tuple[int, int]] = list(glint_candidates)
    for y in range(blocks_y):
        for x in range(blocks_x):
            if int(tokens[y, x]) != cream_index:
                continue
            neighbors = 0
            dark = 0
            for dy in (-1, 0, 1):
                for dx in (-1, 0, 1):
                    if dx == 0 and dy == 0:
                        continue
                    nx = x + dx
                    ny = y + dy
                    if nx < 0 or nx >= blocks_x or ny < 0 or ny >= blocks_y:
                        continue
                    neighbors += 1
                    neighbor_token = int(tokens[ny, nx])
                    if neighbor_token in (charcoal_index, brown_index):
                        dark += 1
            if neighbors and dark >= 5 and dark * 2 >= neighbors:
                glints.append((x, y))

    ys, xs = np.where(tokens > 0)
    bbox = (int(xs.min()), int(ys.min()), int(xs.max()), int(ys.max()))

    return NativeFrame(
        source=source,
        tokens=tokens,
        bbox=bbox,
        glints=glints,
        removed_border_white=removed_border,
        removed_interior_white=removed_gaps,
    )


def map_native_to_grid(
    frame: NativeFrame,
    *,
    width: int,
    height: int,
    scale: float,
    anchor_x: float,
    baseline_src: int,
    bounce_px: int = 0,
) -> np.ndarray:
    """Forward-map native art blocks onto the target grid by block center.

    Collisions resolve with the palette priority table (charcoal outlines and
    accent glyphs win over fills), and cream glints are restored explicitly so
    no 1-px eye highlight disappears when the shared scale is below 1:1.
    """
    grid = np.zeros((height, width), dtype=np.uint8)
    if width <= 0 or height <= 0:
        return grid

    def map_x(source_x: int) -> int:
        return int(math.floor((source_x + 0.5 - anchor_x) * scale + width / 2.0))

    def map_y(source_y: int) -> int:
        return (
            int(math.floor(height - (baseline_src - (source_y + 0.5)) * scale))
            - bounce_px
        )

    ys, xs = np.where(frame.tokens > 0)
    for source_y, source_x in zip(ys.tolist(), xs.tolist()):
        token = int(frame.tokens[source_y, source_x])
        grid_x = map_x(source_x)
        grid_y = map_y(source_y)
        if not (0 <= grid_x < width and 0 <= grid_y < height):
            continue
        current = int(grid[grid_y, grid_x])
        if TOKEN_PRIORITY[TOKEN_CHARS[token]] > TOKEN_PRIORITY[TOKEN_CHARS[current]]:
            grid[grid_y, grid_x] = token

    # Accent-priority pass: fine amber Z/?/sparkle pixels must survive even when
    # downsampling collides them with background or outline samples.
    accent_tokens = (TOKEN_CHARS.index("Y"), TOKEN_CHARS.index("R"))
    ys_accent, xs_accent = np.where(np.isin(frame.tokens, accent_tokens))
    for source_y, source_x in zip(ys_accent.tolist(), xs_accent.tolist()):
        token = int(frame.tokens[source_y, source_x])
        grid_x = map_x(source_x)
        grid_y = map_y(source_y)
        if 0 <= grid_x < width and 0 <= grid_y < height:
            grid[grid_y, grid_x] = token

    cream = TOKEN_CHARS.index("C")
    dark_tokens = (TOKEN_CHARS.index("K"), TOKEN_CHARS.index("B"))
    for source_x, source_y in frame.glints:
        grid_x = map_x(source_x)
        grid_y = map_y(source_y)
        if 0 <= grid_x < width and 0 <= grid_y < height:
            current = int(grid[grid_y, grid_x])
            if current == 0 or current in dark_tokens:
                grid[grid_y, grid_x] = cream
    return grid


def bake_tier(
    cleaned: dict[str, list[NativeFrame]],
    *,
    width: int,
    height: int,
    union_bbox: tuple[int, int, int, int],
) -> tuple[dict[str, list[np.ndarray]], float, float]:
    union_min_x, union_min_y, union_max_x, union_max_y = union_bbox
    union_width = union_max_x - union_min_x + 1
    union_height = union_max_y - union_min_y + 1
    scale = min(width / union_width, height / union_height)
    anchor_x = (union_min_x + union_max_x + 1) / 2.0

    grids: dict[str, list[np.ndarray]] = {}
    for state in STATE_ORDER:
        state_frames = cleaned[state]
        state_max_bottom = max(frame.bbox[3] for frame in state_frames)
        state_grids = []
        for frame in state_frames:
            baseline_src = frame.bbox[3] + 1
            # Lock every frame to the same bottom paw baseline. In WORKING,
            # frames whose paws sit one native block higher are shifted up one
            # target pixel so the 1-px running bounce survives every tier.
            bounce_px = 1 if state == "working" and frame.bbox[3] < state_max_bottom else 0
            state_grids.append(
                map_native_to_grid(
                    frame,
                    width=width,
                    height=height,
                    scale=scale,
                    anchor_x=anchor_x,
                    baseline_src=baseline_src,
                    bounce_px=bounce_px,
                )
            )
        grids[state] = state_grids
    return grids, scale, anchor_x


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
    dict[str, list[np.ndarray]],
    dict[str, list[np.ndarray]],
    dict[str, object],
]:
    frame_sources = discover_frames(assets_root)

    first_source = frame_sources[STATE_ORDER[0]][0]
    first_image = Image.open(first_source.path)
    stride = detect_block_stride(first_image)
    expected_size = first_image.size

    cleaned: dict[str, list[NativeFrame]] = {}
    for state in STATE_ORDER:
        state_frames = []
        for source in frame_sources[state]:
            image = Image.open(source.path)
            if image.size != expected_size:
                raise BakeError(
                    f"Source frame size mismatch for {source.path}: "
                    f"{image.size[0]}x{image.size[1]} != "
                    f"{expected_size[0]}x{expected_size[1]}"
                )
            state_frames.append(clean_native_frame(source, image, stride))
        cleaned[state] = state_frames

    all_boxes = [
        frame.bbox for state in STATE_ORDER for frame in cleaned[state]
    ]
    union_bbox = (
        min(box[0] for box in all_boxes),
        min(box[1] for box in all_boxes),
        max(box[2] for box in all_boxes),
        max(box[3] for box in all_boxes),
    )
    union_width = union_bbox[2] - union_bbox[0] + 1
    union_height = union_bbox[3] - union_bbox[1] + 1

    standard_grids, standard_scale, standard_anchor = bake_tier(
        cleaned,
        width=STANDARD_WIDTH,
        height=STANDARD_HEIGHT,
        union_bbox=union_bbox,
    )
    compact_grids, compact_scale, compact_anchor = bake_tier(
        cleaned,
        width=COMPACT_WIDTH,
        height=COMPACT_HEIGHT,
        union_bbox=union_bbox,
    )

    # Exact 1:1 native art grid cropped horizontally to the shared bbox and
    # bottom-aligned to the shared paw baseline. No resampling: every native
    # art pixel, including 1-px outlines, eye glints, amber Z/sparkle/? glyphs,
    # and the 1-px working bounce survives.
    crop_x0, _, crop_x1, _ = union_bbox
    native_width = union_width
    native_height = max(
        frame.bbox[3] - frame.bbox[1] + 1
        for state in STATE_ORDER
        for frame in cleaned[state]
    )
    native_grids: dict[str, list[np.ndarray]] = {}
    for state in STATE_ORDER:
        state_frames = cleaned[state]
        state_max_bottom = max(frame.bbox[3] for frame in state_frames)
        state_grids: list[np.ndarray] = []
        for frame in state_frames:
            bounce = 1 if state == "working" and frame.bbox[3] < state_max_bottom else 0
            source_rows = frame.tokens[:, crop_x0 : crop_x1 + 1]
            source_top = frame.bbox[1]
            source_bottom = frame.bbox[3]
            source_height = source_bottom - source_top + 1
            target_bottom = native_height - 1 - bounce
            grid = np.zeros((native_height, native_width), dtype=np.uint8)
            if source_height <= native_height:
                target_top = target_bottom + 1 - source_height
                grid[target_top : target_bottom + 1, :] = source_rows[
                    source_top : source_bottom + 1, :
                ]
            state_grids.append(grid)
        native_grids[state] = state_grids

    metadata: dict[str, object] = {
        "native_stride": stride,
        "native_grid": (expected_size[0] // stride, expected_size[1] // stride),
        "native_width": native_width,
        "native_height": native_height,
        "union_width": union_width,
        "union_height": union_height,
        "union_bbox": union_bbox,
        "scale": standard_scale,
        "anchor_x": standard_anchor,
        "compact_scale": compact_scale,
        "compact_anchor_x": compact_anchor,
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
    return standard_grids, compact_grids, native_grids, metadata


RUST_TEMPLATE = r'''// @generated by scripts/bake_sprites.py -- do not edit manually.
//
// Source: assets/sprites/ember/<state>/frame-*.png (__NATIVE_GRID__ native art
// blocks at __NATIVE_STRIDE__px stride, sampled on block centers).
// Offline pipeline: border/interior white cleanup, shared cross-state scale,
// bottom paw-baseline alignment, native-grid forward sampling, indexed palette.
// Native (1:1 art grid): __NATIVE__ px. Standard: __STANDARD__ px (__STANDARD_CELLS__ cells); Compact: __COMPACT__ px (__COMPACT_CELLS__ cells).
// Palette entries: __PALETTE_SUMMARY__
//
// Zero runtime PNG loading: all frames are embedded palette-token grids.
// WAITING_INPUT is explicitly shared by AlertKind::Input and AlertKind::Error.

use std::error::Error;
use std::fmt;

use crate::core_state::{AlertKind, PetState};
use crate::sprite_engine::palette::PixelToken;

pub const STANDARD_PIXEL_WIDTH: usize = __STANDARD_WIDTH__;
pub const STANDARD_PIXEL_HEIGHT: usize = __STANDARD_HEIGHT__;
pub const COMPACT_PIXEL_WIDTH: usize = __COMPACT_WIDTH__;
pub const COMPACT_PIXEL_HEIGHT: usize = __COMPACT_HEIGHT__;
pub const NATIVE_PIXEL_WIDTH: usize = __NATIVE_WIDTH__;
pub const NATIVE_PIXEL_HEIGHT: usize = __NATIVE_HEIGHT__;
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
            Self::Standard => (
                STANDARD_PIXEL_WIDTH as u16,
                STANDARD_PIXEL_HEIGHT as u16 / 2,
            ),
            Self::Compact => (COMPACT_PIXEL_WIDTH as u16, COMPACT_PIXEL_HEIGHT as u16 / 2),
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

const IDLE_COMPACT: [[&str; COMPACT_PIXEL_HEIGHT]; IDLE_FRAME_COUNT] = __IDLE_COMPACT__;
const WORKING_COMPACT: [[&str; COMPACT_PIXEL_HEIGHT]; WORKING_FRAME_COUNT] = __WORKING_COMPACT__;
const COMPLETED_COMPACT: [[&str; COMPACT_PIXEL_HEIGHT]; COMPLETED_FRAME_COUNT] = __COMPLETED_COMPACT__;
const WAITING_INPUT_COMPACT: [[&str; COMPACT_PIXEL_HEIGHT]; WAITING_INPUT_FRAME_COUNT] = __WAITING_COMPACT__;
const ERROR_COMPACT: [[&str; COMPACT_PIXEL_HEIGHT]; WAITING_INPUT_FRAME_COUNT] =
    WAITING_INPUT_COMPACT;

const IDLE_NATIVE: [[&str; NATIVE_PIXEL_HEIGHT]; IDLE_FRAME_COUNT] = __IDLE_NATIVE__;
const WORKING_NATIVE: [[&str; NATIVE_PIXEL_HEIGHT]; WORKING_FRAME_COUNT] = __WORKING_NATIVE__;
const COMPLETED_NATIVE: [[&str; NATIVE_PIXEL_HEIGHT]; COMPLETED_FRAME_COUNT] = __COMPLETED_NATIVE__;
const WAITING_INPUT_NATIVE: [[&str; NATIVE_PIXEL_HEIGHT]; WAITING_INPUT_FRAME_COUNT] = __WAITING_NATIVE__;
const ERROR_NATIVE: [[&str; NATIVE_PIXEL_HEIGHT]; WAITING_INPUT_FRAME_COUNT] = WAITING_INPUT_NATIVE;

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
        return if cols >= 40 && rows >= 14 {
            SpriteTier::Compact
        } else {
            SpriteTier::Minimal
        };
    }

    if cols >= 60 && rows >= 24 {
        SpriteTier::Standard
    } else if cols >= 40 && rows >= 14 {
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
    if frame_index >= frame_count(state) {
        return None;
    }

    let rows = match state {
        PetState::Idle => &IDLE_COMPACT[frame_index],
        PetState::Working => &WORKING_COMPACT[frame_index],
        PetState::Completed => &COMPLETED_COMPACT[frame_index],
        PetState::WaitingInput {
            kind: AlertKind::Input,
        } => &WAITING_INPUT_COMPACT[frame_index],
        PetState::WaitingInput {
            kind: AlertKind::Error,
        } => &ERROR_COMPACT[frame_index],
    };
    Some(TokenGrid::from_rows(rows).expect("baked Ember compact grid must be valid"))
}

pub fn native_grid(state: PetState, frame_index: usize) -> Option<TokenGrid> {
    if frame_index >= frame_count(state) {
        return None;
    }

    let rows = match state {
        PetState::Idle => &IDLE_NATIVE[frame_index],
        PetState::Working => &WORKING_NATIVE[frame_index],
        PetState::Completed => &COMPLETED_NATIVE[frame_index],
        PetState::WaitingInput {
            kind: AlertKind::Input,
        } => &WAITING_INPUT_NATIVE[frame_index],
        PetState::WaitingInput {
            kind: AlertKind::Error,
        } => &ERROR_NATIVE[frame_index],
    };
    Some(TokenGrid::from_rows(rows).expect("baked Ember native grid must be valid"))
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
'''


def render_preview(
    standard_grids: dict[str, list[np.ndarray]],
    compact_grids: dict[str, list[np.ndarray]],
    native_grids: dict[str, list[np.ndarray]],
) -> None:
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

    def print_grid(grid: np.ndarray, width: int, height: int) -> None:
        for cell_y in range(height // 2):
            line = ["  "]
            for x in range(width):
                top = int(grid[cell_y * 2, x])
                bottom = int(grid[cell_y * 2 + 1, x])
                if top == 0 and bottom == 0:
                    line.append("\x1b[0m ")
                elif top == bottom:
                    red, green, blue = palette[top]
                    line.append(
                        f"\x1b[0m\x1b[38;2;{red};{green};{blue}m\u2588"
                    )
                elif bottom == 0:
                    red, green, blue = palette[top]
                    line.append(
                        f"\x1b[0m\x1b[38;2;{red};{green};{blue}m\u2580"
                    )
                elif top == 0:
                    red, green, blue = palette[bottom]
                    line.append(
                        f"\x1b[0m\x1b[38;2;{red};{green};{blue}m\u2584"
                    )
                else:
                    tr, tg, tb = palette[top]
                    br, bg, bb = palette[bottom]
                    line.append(
                        f"\x1b[38;2;{tr};{tg};{tb}m\x1b[48;2;{br};{bg};{bb}m\u2580"
                    )
            print("".join(line) + "\x1b[0m")

    for state in STATE_ORDER:
        for frame_index, grid in enumerate(native_grids[state], start=1):
            print(
                f"\n=== {state_labels[state]} (Native 1:1 {grid.shape[1]}x"
                f"{grid.shape[0]} px, frame {frame_index}/"
                f"{len(native_grids[state])}) ==="
            )
            print_grid(grid, grid.shape[1], grid.shape[0])

        for frame_index, grid in enumerate(standard_grids[state], start=1):
            print(
                f"\n=== {state_labels[state]} (Standard {STANDARD_WIDTH}x{STANDARD_HEIGHT} px "
                f"-> {STANDARD_WIDTH}x{STANDARD_HEIGHT // 2} cells, frame {frame_index}/"
                f"{len(standard_grids[state])}) ==="
            )
            print_grid(grid, STANDARD_WIDTH, STANDARD_HEIGHT)

        for frame_index, grid in enumerate(compact_grids[state], start=1):
            print(
                f"\n=== {state_labels[state]} (Compact {COMPACT_WIDTH}x{COMPACT_HEIGHT} px "
                f"-> {COMPACT_WIDTH}x{COMPACT_HEIGHT // 2} cells, frame {frame_index}/"
                f"{len(compact_grids[state])}) ==="
            )
            print_grid(grid, COMPACT_WIDTH, COMPACT_HEIGHT)


def write_frames_rs(
    output_path: Path,
    standard_grids: dict[str, list[np.ndarray]],
    compact_grids: dict[str, list[np.ndarray]],
    native_grids: dict[str, list[np.ndarray]],
    metadata: dict[str, object],
) -> None:
    palette_summary = ", ".join(
        f"{index}={char} #{rgb[0]:02X}{rgb[1]:02X}{rgb[2]:02X}"
        for index, (char, _, rgb) in enumerate(PALETTE)
    )
    native_grid = metadata["native_grid"]
    assert isinstance(native_grid, tuple)
    content = (
        RUST_TEMPLATE.replace("__PALETTE_SUMMARY__", palette_summary)
        .replace("__NATIVE_GRID__", f"{native_grid[0]}x{native_grid[1]}")
        .replace("__NATIVE_WIDTH__", str(metadata["native_width"]))
        .replace("__NATIVE_HEIGHT__", str(metadata["native_height"]))
        .replace(
            "__NATIVE__",
            f"{metadata['native_width']}x{metadata['native_height']}",
        )
        .replace("__NATIVE_STRIDE__", str(metadata["native_stride"]))
        .replace("__STANDARD__", f"{STANDARD_WIDTH}x{STANDARD_HEIGHT}")
        .replace("__STANDARD_CELLS__", f"{STANDARD_WIDTH}x{STANDARD_HEIGHT // 2}")
        .replace("__COMPACT__", f"{COMPACT_WIDTH}x{COMPACT_HEIGHT}")
        .replace("__COMPACT_CELLS__", f"{COMPACT_WIDTH}x{COMPACT_HEIGHT // 2}")
        .replace("__STANDARD_WIDTH__", str(STANDARD_WIDTH))
        .replace("__STANDARD_HEIGHT__", str(STANDARD_HEIGHT))
        .replace("__COMPACT_WIDTH__", str(COMPACT_WIDTH))
        .replace("__COMPACT_HEIGHT__", str(COMPACT_HEIGHT))
        .replace("__IDLE__", format_grid_array(standard_grids["idle"]))
        .replace("__WORKING__", format_grid_array(standard_grids["working"]))
        .replace("__COMPLETED__", format_grid_array(standard_grids["completed"]))
        .replace("__WAITING__", format_grid_array(standard_grids["waiting_input"]))
        .replace("__IDLE_COMPACT__", format_grid_array(compact_grids["idle"]))
        .replace("__WORKING_COMPACT__", format_grid_array(compact_grids["working"]))
        .replace(
            "__COMPLETED_COMPACT__", format_grid_array(compact_grids["completed"])
        )
        .replace(
            "__WAITING_COMPACT__", format_grid_array(compact_grids["waiting_input"])
        )
        .replace("__IDLE_NATIVE__", format_grid_array(native_grids["idle"]))
        .replace("__WORKING_NATIVE__", format_grid_array(native_grids["working"]))
        .replace(
            "__COMPLETED_NATIVE__", format_grid_array(native_grids["completed"])
        )
        .replace(
            "__WAITING_NATIVE__", format_grid_array(native_grids["waiting_input"])
        )
    )
    # Guard against macro-style placeholder collisions after replacement.
    assert "__" not in content, "unresolved placeholder in generated frames.rs"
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
        help="Print ANSI truecolor half-block previews of every state and frame",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        standard_grids, compact_grids, native_grids, metadata = bake_all(args.assets_root)
    except BakeError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1

    write_frames_rs(
        args.output, standard_grids, compact_grids, native_grids, metadata
    )

    print("Baked Ember sprites successfully.")
    print(f"  Sources: {args.assets_root}")
    source_files = metadata["source_files"]
    assert isinstance(source_files, dict)
    for state in STATE_ORDER:
        names = source_files[state]
        print(f"  {state}: {len(standard_grids[state])} frames ({', '.join(names)})")
    print(f"  Output: {args.output}")
    print(f"  Palette: {metadata['palette_count']} entries (index 0 = transparent)")
    native_grid = metadata["native_grid"]
    assert isinstance(native_grid, tuple)
    print(
        f"  Native art grid: {native_grid[0]}x{native_grid[1]} "
        f"blocks at {metadata['native_stride']}px stride "
        f"(union bbox {metadata['union_width']}x{metadata['union_height']} blocks)"
    )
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
    print(
        "  Native 1:1 grid: "
        f"{metadata['native_width']}x{metadata['native_height']} px "
        "(zero downsampling)"
    )
    print(f"  Shared Standard scale: {metadata['scale']:.8f}")
    print(f"  Shared Compact scale:  {metadata['compact_scale']:.8f}")
    print(
        f"  Cleanup: removed {metadata['removed_border_white']} border-white blocks and "
        f"{metadata['removed_interior_white']} interior-gap white blocks; "
        f"preserved {metadata['preserved_glints']} tiny glint blocks and warm cream."
    )
    print(
        "  Alignment: one cross-state scale per tier, shared bottom paw baseline, "
        "working 1-px bounce preserved."
    )

    if args.preview:
        render_preview(standard_grids, compact_grids, native_grids)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
