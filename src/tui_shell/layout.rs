use ratatui::layout::Rect;

use crate::cli::DockMode;
use crate::sprite_engine::{SpriteTier, select_tier};

pub const RESIZE_DEBOUNCE_MIN_MS: u64 = 16;
pub const RESIZE_DEBOUNCE_MAX_MS: u64 = 50;
pub const DEFAULT_RESIZE_DEBOUNCE_MS: u64 = 30;

/// Auto mode docks Ember on the right once the terminal is wide enough for a
/// crisp Standard sprite beside a comfortable Codex viewport.
pub const RUN_AUTO_RIGHT_MIN_COLS: u16 = 100;
/// Two-column gutter between Codex and a right-docked Ember.
pub const RUN_RIGHT_DOCK_PADDING: u16 = 2;
/// Minimum Codex pane width preserved when choosing a right-docked tier.
pub const RUN_MIN_CODEX_COLS: u16 = 24;
/// Compact cell footprint used when a real pixel-graphics protocol is active.
pub const GRAPHICS_STANDARD_CELLS: (u16, u16) = (24, 12);
pub const GRAPHICS_COMPACT_CELLS: (u16, u16) = (16, 8);

const fn tier_cell_dimensions(tier: SpriteTier, graphics: bool) -> (u16, u16) {
    if graphics {
        match tier {
            SpriteTier::Standard => GRAPHICS_STANDARD_CELLS,
            SpriteTier::Compact => GRAPHICS_COMPACT_CELLS,
            SpriteTier::Minimal => tier.cell_dimensions(),
            SpriteTier::Hidden => (0, 0),
        }
    } else {
        tier.cell_dimensions()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLayout {
    pub area: Rect,
    pub tier: SpriteTier,
    pub codex: Rect,
    pub mascot: Rect,
}

impl RunLayout {
    pub fn is_disjoint(&self) -> bool {
        !rects_overlap(self.codex, self.mascot)
    }

    pub fn covers_area(&self) -> bool {
        self.codex.union(self.mascot) == self.area
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchLayout {
    pub area: Rect,
    pub tier: SpriteTier,
    pub mascot: Rect,
}

pub fn solve_run(area: Rect, dock: DockMode, force_compact: bool) -> RunLayout {
    solve_run_for(area, dock, force_compact, false)
}

pub fn solve_run_for(area: Rect, dock: DockMode, force_compact: bool, graphics: bool) -> RunLayout {
    if area.width == 0 || area.height == 0 {
        return RunLayout {
            area,
            tier: SpriteTier::Hidden,
            codex: area,
            mascot: Rect::new(area.x, area.y, 0, 0),
        };
    }

    let arrangement = match dock {
        DockMode::Auto => {
            if !force_compact && auto_prefers_right(area, graphics) {
                DockMode::Right
            } else {
                DockMode::Bottom
            }
        }
        explicit => explicit,
    };

    match arrangement {
        DockMode::Right => solve_right_dock(area, force_compact, graphics),
        DockMode::Top => {
            solve_vertical_dock(area, true, force_compact, dock != DockMode::Auto, graphics)
        }
        DockMode::Bottom | DockMode::Auto => {
            solve_vertical_dock(area, false, force_compact, dock != DockMode::Auto, graphics)
        }
    }
}

fn auto_prefers_right(area: Rect, graphics: bool) -> bool {
    let (standard_width, standard_height) = tier_cell_dimensions(SpriteTier::Standard, graphics);
    area.width >= RUN_AUTO_RIGHT_MIN_COLS
        && area.height >= standard_height
        && area.width
            >= standard_width
                .saturating_add(RUN_RIGHT_DOCK_PADDING)
                .saturating_add(RUN_MIN_CODEX_COLS)
}

fn right_dock_tier(area: Rect, force_compact: bool, graphics: bool) -> SpriteTier {
    if area.width < 25 || area.height < 8 {
        return SpriteTier::Hidden;
    }

    let fits = |tier: SpriteTier| -> bool {
        let (width, height) = tier_cell_dimensions(tier, graphics);
        let dock_width = width.saturating_add(RUN_RIGHT_DOCK_PADDING);
        height >= 1
            && area.height >= height
            && area.width >= dock_width.saturating_add(RUN_MIN_CODEX_COLS)
    };

    if force_compact {
        if fits(SpriteTier::Compact) {
            return SpriteTier::Compact;
        }
        return if fits(SpriteTier::Minimal) {
            SpriteTier::Minimal
        } else {
            SpriteTier::Hidden
        };
    }

    for tier in [
        SpriteTier::Standard,
        SpriteTier::Compact,
        SpriteTier::Minimal,
    ] {
        if fits(tier) {
            return tier;
        }
    }
    SpriteTier::Hidden
}

fn solve_right_dock(area: Rect, force_compact: bool, graphics: bool) -> RunLayout {
    let tier = right_dock_tier(area, force_compact, graphics);
    if tier == SpriteTier::Hidden {
        return RunLayout {
            area,
            tier,
            codex: area,
            mascot: Rect::new(area.x, area.y, 0, 0),
        };
    }

    let (cell_width, cell_height) = tier_cell_dimensions(tier, graphics);
    let dock_width = cell_width
        .saturating_add(RUN_RIGHT_DOCK_PADDING)
        .min(area.width);
    let mascot_height = cell_height.min(area.height);
    let codex_width = area.width.saturating_sub(dock_width);

    let codex = Rect::new(area.x, area.y, codex_width, area.height);
    let mascot = Rect::new(
        area.x.saturating_add(codex_width),
        area.y
            .saturating_add(area.height.saturating_sub(mascot_height)),
        dock_width,
        mascot_height,
    );
    RunLayout {
        area,
        tier,
        codex,
        mascot,
    }
}

fn solve_vertical_dock(
    area: Rect,
    top: bool,
    force_compact: bool,
    allow_standard: bool,
    graphics: bool,
) -> RunLayout {
    let mut tier = select_tier(area.width, area.height, force_compact);
    if !allow_standard && tier == SpriteTier::Standard {
        // Auto/narrow fallback uses a compact bottom strip so Codex keeps a
        // comfortable number of rows instead of losing a tall Standard dock.
        tier = SpriteTier::Compact;
    }

    if tier == SpriteTier::Hidden {
        return RunLayout {
            area,
            tier,
            codex: area,
            mascot: Rect::new(area.x, area.y, 0, 0),
        };
    }

    let (_, cell_height) = tier_cell_dimensions(tier, graphics);
    let mascot_height = cell_height.min(area.height);
    let codex_height = area.height.saturating_sub(mascot_height);

    let (mascot, codex) = if top {
        (
            Rect::new(area.x, area.y, area.width, mascot_height),
            Rect::new(
                area.x,
                area.y.saturating_add(mascot_height),
                area.width,
                codex_height,
            ),
        )
    } else {
        (
            Rect::new(
                area.x,
                area.y.saturating_add(codex_height),
                area.width,
                mascot_height,
            ),
            Rect::new(area.x, area.y, area.width, codex_height),
        )
    };

    RunLayout {
        area,
        tier,
        codex,
        mascot,
    }
}

pub fn solve_watch(area: Rect, force_compact: bool) -> WatchLayout {
    solve_watch_for(area, force_compact, false)
}

pub fn solve_watch_for(area: Rect, force_compact: bool, graphics: bool) -> WatchLayout {
    let tier = select_tier(area.width, area.height, force_compact);
    if tier == SpriteTier::Hidden || area.width == 0 || area.height == 0 {
        return WatchLayout {
            area,
            tier,
            mascot: Rect::new(area.x, area.y, 0, 0),
        };
    }
    let mascot_height = tier_cell_dimensions(tier, graphics).1.min(area.height);
    let mascot_y = area
        .y
        .saturating_add(area.height.saturating_sub(mascot_height));
    let mascot = Rect::new(area.x, mascot_y, area.width, mascot_height);
    WatchLayout { area, tier, mascot }
}

pub fn rects_overlap(first: Rect, second: Rect) -> bool {
    let overlap = first.intersection(second);
    overlap.width > 0 && overlap.height > 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeDebouncer {
    debounce_ms: u64,
    pending: Option<(u16, u16)>,
    deadline_ms: Option<u64>,
    applied: Option<(u16, u16)>,
}

impl ResizeDebouncer {
    pub fn new(debounce_ms: u64) -> Self {
        Self {
            debounce_ms: debounce_ms.clamp(RESIZE_DEBOUNCE_MIN_MS, RESIZE_DEBOUNCE_MAX_MS),
            pending: None,
            deadline_ms: None,
            applied: None,
        }
    }

    pub fn reset(&mut self, cols: u16, rows: u16) {
        self.pending = None;
        self.deadline_ms = None;
        self.applied = Some((cols, rows));
    }

    pub fn on_resize(&mut self, cols: u16, rows: u16, now_ms: u64) {
        if self.applied == Some((cols, rows)) && self.pending.is_none() {
            return;
        }
        self.pending = Some((cols, rows));
        self.deadline_ms = Some(now_ms.saturating_add(self.debounce_ms));
    }

    pub fn poll(&mut self, now_ms: u64) -> Option<(u16, u16)> {
        let deadline = self.deadline_ms?;
        if now_ms < deadline {
            return None;
        }
        let next = self.pending.take();
        self.deadline_ms = None;
        if next != self.applied {
            self.applied = next;
            next
        } else {
            None
        }
    }

    pub fn next_wakeup_ms(&self) -> Option<u64> {
        self.deadline_ms
    }

    pub const fn applied(&self) -> Option<(u16, u16)> {
        self.applied
    }

    pub const fn debounce_ms(&self) -> u64 {
        self.debounce_ms
    }
}
