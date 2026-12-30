use ratatui::layout::Rect;

use crate::sprite_engine::{SpriteTier, select_tier};

pub const RESIZE_DEBOUNCE_MIN_MS: u64 = 16;
pub const RESIZE_DEBOUNCE_MAX_MS: u64 = 50;
pub const DEFAULT_RESIZE_DEBOUNCE_MS: u64 = 30;
pub const INPUT_BAND_HEIGHT: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutRects {
    pub area: Rect,
    pub tier: SpriteTier,
    pub transcript: Rect,
    pub mascot: Rect,
    pub input: Rect,
}

impl LayoutRects {
    pub fn is_disjoint(&self) -> bool {
        !rects_overlap(self.transcript, self.mascot)
            && !rects_overlap(self.transcript, self.input)
            && !rects_overlap(self.mascot, self.input)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchLayout {
    pub area: Rect,
    pub tier: SpriteTier,
    pub mascot: Rect,
}

pub fn solve(area: Rect, force_compact: bool, show_input: bool) -> LayoutRects {
    let tier = select_tier(area.width, area.height, force_compact);
    let mascot_height = tier.cell_dimensions().1.min(area.height);
    let input_height = if show_input {
        INPUT_BAND_HEIGHT.min(area.height)
    } else {
        0
    };
    let transcript_height = area
        .height
        .saturating_sub(mascot_height)
        .saturating_sub(input_height);

    let transcript = Rect::new(area.x, area.y, area.width, transcript_height);
    let mascot_y = area.y.saturating_add(transcript_height);
    let mascot = Rect::new(area.x, mascot_y, area.width, mascot_height);
    let input_y = mascot_y.saturating_add(mascot_height);
    let input = Rect::new(area.x, input_y, area.width, input_height);

    LayoutRects {
        area,
        tier,
        transcript,
        mascot,
        input,
    }
}

pub fn solve_watch(area: Rect, force_compact: bool) -> WatchLayout {
    let tier = select_tier(area.width, area.height, force_compact);
    let mascot_height = tier.cell_dimensions().1.min(area.height);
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
