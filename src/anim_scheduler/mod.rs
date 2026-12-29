use crate::core_state::PetState;

pub const IDLE_FRAME_COUNT: usize = 4;
pub const WORKING_FRAME_COUNT: usize = 6;
pub const COMPLETED_FRAME_COUNT: usize = 4;
pub const WAITING_INPUT_FRAME_COUNT: usize = 4;

pub const IDLE_FRAME_INTERVAL_MS: u64 = 750;
pub const WORKING_FRAME_INTERVAL_MS: u64 = 125;
pub const COMPLETED_FRAME_INTERVAL_MS: u64 = 200;
pub const WAITING_INPUT_FRAME_INTERVAL_MS: u64 = 333;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnimationSpec {
    pub frame_count: usize,
    pub frame_duration_ms: u64,
}

pub const fn animation_spec(state: PetState) -> AnimationSpec {
    match state {
        PetState::Idle => AnimationSpec {
            frame_count: IDLE_FRAME_COUNT,
            frame_duration_ms: IDLE_FRAME_INTERVAL_MS,
        },
        PetState::Working => AnimationSpec {
            frame_count: WORKING_FRAME_COUNT,
            frame_duration_ms: WORKING_FRAME_INTERVAL_MS,
        },
        PetState::Completed => AnimationSpec {
            frame_count: COMPLETED_FRAME_COUNT,
            frame_duration_ms: COMPLETED_FRAME_INTERVAL_MS,
        },
        PetState::WaitingInput { .. } => AnimationSpec {
            frame_count: WAITING_INPUT_FRAME_COUNT,
            frame_duration_ms: WAITING_INPUT_FRAME_INTERVAL_MS,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimTick {
    Redraw { frame_index: usize },
    Unchanged { frame_index: usize },
}

impl AnimTick {
    pub const fn frame_index(self) -> usize {
        match self {
            Self::Redraw { frame_index } | Self::Unchanged { frame_index } => frame_index,
        }
    }

    pub const fn should_redraw(self) -> bool {
        matches!(self, Self::Redraw { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnimScheduler {
    state: PetState,
    frame_index: usize,
    last_step_ms: Option<u64>,
    reduced_motion: bool,
}

impl AnimScheduler {
    pub const fn new(reduced_motion: bool) -> Self {
        Self {
            state: PetState::Idle,
            frame_index: 0,
            last_step_ms: None,
            reduced_motion,
        }
    }

    pub const fn new_at(state: PetState, now_ms: u64, reduced_motion: bool) -> Self {
        Self {
            state,
            frame_index: 0,
            last_step_ms: Some(now_ms),
            reduced_motion,
        }
    }

    pub const fn state(&self) -> PetState {
        self.state
    }

    pub const fn frame_index(&self) -> usize {
        self.frame_index
    }

    pub const fn reduced_motion(&self) -> bool {
        self.reduced_motion
    }

    pub const fn animation_spec(&self) -> AnimationSpec {
        animation_spec(self.state)
    }

    pub const fn frame_count(&self) -> usize {
        self.animation_spec().frame_count
    }

    pub const fn frame_duration_ms(&self) -> u64 {
        self.animation_spec().frame_duration_ms
    }

    pub fn sync_state(&mut self, state: PetState, now_ms: u64) -> AnimTick {
        if state == self.state {
            return AnimTick::Unchanged {
                frame_index: self.frame_index,
            };
        }

        self.state = state;
        self.frame_index = 0;
        self.last_step_ms = Some(now_ms);
        AnimTick::Redraw { frame_index: 0 }
    }

    pub fn tick(&mut self, state: PetState, now_ms: u64) -> AnimTick {
        if state != self.state {
            return self.sync_state(state, now_ms);
        }

        let Some(last_step_ms) = self.last_step_ms else {
            self.last_step_ms = Some(now_ms);
            return AnimTick::Redraw {
                frame_index: self.frame_index,
            };
        };

        if self.reduced_motion {
            self.frame_index = 0;
            return AnimTick::Unchanged { frame_index: 0 };
        }

        let spec = animation_spec(state);
        let elapsed_ms = now_ms.saturating_sub(last_step_ms);
        let steps = elapsed_ms / spec.frame_duration_ms;
        if steps == 0 {
            return AnimTick::Unchanged {
                frame_index: self.frame_index,
            };
        }

        let previous_frame = self.frame_index;
        self.frame_index =
            ((previous_frame as u128 + u128::from(steps)) % spec.frame_count as u128) as usize;
        self.last_step_ms =
            Some(last_step_ms.saturating_add(steps.saturating_mul(spec.frame_duration_ms)));

        if self.frame_index == previous_frame {
            AnimTick::Unchanged {
                frame_index: self.frame_index,
            }
        } else {
            AnimTick::Redraw {
                frame_index: self.frame_index,
            }
        }
    }

    pub fn next_wakeup_delay_ms(&self, now_ms: u64) -> Option<u64> {
        if self.reduced_motion {
            return None;
        }

        let Some(last_step_ms) = self.last_step_ms else {
            return Some(0);
        };

        let interval_ms = animation_spec(self.state).frame_duration_ms;
        let elapsed_ms = now_ms.saturating_sub(last_step_ms);
        let remainder_ms = elapsed_ms % interval_ms;
        if remainder_ms == 0 {
            Some(interval_ms)
        } else {
            Some(interval_ms - remainder_ms)
        }
    }
}
