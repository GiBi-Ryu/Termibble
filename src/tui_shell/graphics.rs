use ratatui::layout::Rect;

use crate::core_state::PetState;
use crate::sprite_engine::capability::GraphicsProtocol;
use crate::sprite_engine::frames::{SpriteTier, native_grid};
use crate::sprite_engine::graphics::{
    CellPixels, GraphicsPlacement, choose_graphics_placement, clear_rect_sequence,
    position_and_encode,
};
use crate::tui_shell::guard;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DrawnKey {
    state: PetState,
    frame_index: usize,
    tier: SpriteTier,
    placement: GraphicsPlacement,
    protocol: GraphicsProtocol,
}

#[derive(Debug)]
struct DrawnGraphics {
    key: DrawnKey,
    cleanup: Vec<u8>,
}

/// Stateful presenter that emits graphics-protocol image sequences only when
/// Ember's state, frame, tier, or dock placement actually changes. Repeating
/// the same presentation returns no bytes, so Codex PTY traffic never forces a
/// mascot redraw and can never clobber the Sixel/Kitty/iTerm2 image.
#[derive(Debug)]
pub struct GraphicsPresenter {
    protocol: GraphicsProtocol,
    cell_pixels: CellPixels,
    last: Option<DrawnGraphics>,
}

impl GraphicsPresenter {
    pub fn new(protocol: GraphicsProtocol) -> Self {
        Self::with_cell_pixels(protocol, CellPixels::detect())
    }

    pub fn with_cell_pixels(protocol: GraphicsProtocol, cell_pixels: CellPixels) -> Self {
        Self {
            protocol,
            cell_pixels,
            last: None,
        }
    }

    pub const fn protocol(&self) -> GraphicsProtocol {
        self.protocol
    }

    pub const fn uses_graphics(&self) -> bool {
        self.protocol.supports_graphics()
    }

    pub fn is_graphics_tier(tier: SpriteTier) -> bool {
        matches!(tier, SpriteTier::Standard | SpriteTier::Compact)
    }

    pub fn present(
        &mut self,
        state: PetState,
        frame_index: usize,
        tier: SpriteTier,
        mascot: Rect,
    ) -> Vec<u8> {
        if !self.uses_graphics() || !Self::is_graphics_tier(tier) {
            return self.clear();
        }
        let Some(grid) = native_grid(state, frame_index) else {
            return self.clear();
        };
        let Some(placement) =
            choose_graphics_placement(mascot, grid.width(), grid.height(), self.cell_pixels)
        else {
            return self.clear();
        };
        let key = DrawnKey {
            state,
            frame_index,
            tier,
            placement,
            protocol: self.protocol,
        };
        if self.last.as_ref().is_some_and(|drawn| drawn.key == key) {
            return Vec::new();
        }

        let mut bytes = Vec::new();
        if let Some(previous) = self.last.take() {
            bytes.extend_from_slice(&previous.cleanup);
        }
        let image = position_and_encode(self.protocol, &grid, &placement);
        if image.is_empty() {
            guard::set_graphics_cleanup(Vec::new());
            return bytes;
        }
        bytes.extend_from_slice(&image);

        let image_rect = Rect::new(
            placement.origin.0,
            placement.origin.1,
            placement.cells.0,
            placement.cells.1,
        );
        let cleanup = clear_rect_sequence(self.protocol, image_rect);
        guard::set_graphics_cleanup(cleanup.clone());
        self.last = Some(DrawnGraphics { key, cleanup });
        bytes
    }

    /// Erase the currently presented image and unregister its teardown
    /// cleanup. Used on resize, state-to-halfblock transitions, and shutdown.
    pub fn clear(&mut self) -> Vec<u8> {
        let bytes = match self.last.take() {
            Some(drawn) => drawn.cleanup,
            None => Vec::new(),
        };
        guard::set_graphics_cleanup(Vec::new());
        bytes
    }
}
