use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::Value;

use crate::sprite_engine::ColorTier;

pub const DEFAULT_HISTORY_CAPACITY: usize = 100;
pub const MAX_INPUT_CHARS: usize = 8192;
pub const APPROVAL_CONTROLS: &str = " [Y] Approve  [N] Deny";

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalPrompt {
    pub request_id: Value,
    pub method: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputBar {
    chars: Vec<char>,
    cursor: usize,
    history: VecDeque<String>,
    history_capacity: usize,
    history_index: Option<usize>,
    draft: String,
}

impl Default for InputBar {
    fn default() -> Self {
        Self::new()
    }
}

impl InputBar {
    pub fn new() -> Self {
        Self::with_history_capacity(DEFAULT_HISTORY_CAPACITY)
    }

    pub fn with_history_capacity(history_capacity: usize) -> Self {
        Self {
            chars: Vec::new(),
            cursor: 0,
            history: VecDeque::new(),
            history_capacity: history_capacity.max(1),
            history_index: None,
            draft: String::new(),
        }
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn char_count(&self) -> usize {
        self.chars.len()
    }

    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn insert_char(&mut self, character: char) -> bool {
        if character.is_control() || self.chars.len() >= MAX_INPUT_CHARS {
            return false;
        }
        self.chars.insert(self.cursor, character);
        self.cursor = self.cursor.saturating_add(1);
        self.history_index = None;
        true
    }

    pub fn insert_paste(&mut self, text: &str) -> bool {
        let mut changed = false;
        for character in text.chars() {
            let character = match character {
                '\r' => continue,
                '\n' | '\t' => ' ',
                character if character.is_control() => continue,
                character => character,
            };
            if self.chars.len() >= MAX_INPUT_CHARS {
                break;
            }
            self.chars.insert(self.cursor, character);
            self.cursor = self.cursor.saturating_add(1);
            changed = true;
        }
        if changed {
            self.history_index = None;
        }
        changed
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = self.cursor.saturating_sub(1);
        self.chars.remove(self.cursor);
        self.history_index = None;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        self.chars.remove(self.cursor);
        self.history_index = None;
        true
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = self.cursor.saturating_sub(1);
        true
    }

    pub fn move_right(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        self.cursor = self.cursor.saturating_add(1);
        true
    }

    pub fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    pub fn move_end(&mut self) -> bool {
        if self.cursor == self.chars.len() {
            return false;
        }
        self.cursor = self.chars.len();
        true
    }

    pub fn clear(&mut self) -> bool {
        if self.chars.is_empty() && self.cursor == 0 {
            return false;
        }
        self.chars.clear();
        self.cursor = 0;
        self.history_index = None;
        true
    }

    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        match self.history_index {
            None => {
                self.draft = self.text();
                let index = self.history.len().saturating_sub(1);
                self.history_index = Some(index);
                self.load_history(index);
                true
            }
            Some(0) => false,
            Some(index) => {
                let next = index.saturating_sub(1);
                self.history_index = Some(next);
                self.load_history(next);
                true
            }
        }
    }

    pub fn history_next(&mut self) -> bool {
        let Some(index) = self.history_index else {
            return false;
        };
        if index.saturating_add(1) >= self.history.len() {
            self.history_index = None;
            let draft = std::mem::take(&mut self.draft);
            self.set_text(draft);
            true
        } else {
            let next = index.saturating_add(1);
            self.history_index = Some(next);
            self.load_history(next);
            true
        }
    }

    pub fn take_input(&mut self) -> Option<String> {
        if self.chars.is_empty() {
            return None;
        }
        let prompt = self.text().trim().to_owned();
        self.chars.clear();
        self.cursor = 0;
        self.history_index = None;
        self.draft.clear();
        if prompt.is_empty() {
            return None;
        }
        self.push_history(&prompt);
        Some(prompt)
    }

    pub fn push_history(&mut self, entry: &str) {
        if entry.is_empty() || self.history.back().is_some_and(|last| last == entry) {
            return;
        }
        if self.history.len() >= self.history_capacity {
            self.history.pop_front();
        }
        self.history.push_back(entry.to_owned());
    }

    pub fn history_entries(&self) -> impl Iterator<Item = &str> {
        self.history.iter().map(String::as_str)
    }

    fn load_history(&mut self, index: usize) {
        if let Some(entry) = self.history.get(index) {
            let text = entry.clone();
            self.set_text(text);
        }
    }

    fn set_text(&mut self, text: String) {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
    }
}

pub fn render_input_bar(
    frame: &mut Frame,
    area: Rect,
    input: &InputBar,
    approval: Option<&ApprovalPrompt>,
    _color_tier: ColorTier,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = Style::default();
    let width = area.width as usize;

    if approval.is_some() {
        frame
            .buffer_mut()
            .set_stringn(area.x, area.y, APPROVAL_CONTROLS, width, style);
        return;
    }

    let prefix = "> ";
    let text_width = width.saturating_sub(prefix.len());
    let cursor = input.cursor.min(input.chars.len());
    let scroll = if text_width > 0 && cursor >= text_width {
        cursor.saturating_add(1).saturating_sub(text_width)
    } else {
        0
    };
    let end = input.chars.len().min(scroll.saturating_add(text_width));
    let visible = input
        .chars
        .get(scroll..end)
        .unwrap_or(&[])
        .iter()
        .collect::<String>();
    let line = format!("{prefix}{visible}");
    frame
        .buffer_mut()
        .set_stringn(area.x, area.y, line, width, style);

    let cursor_offset = if width <= prefix.len() {
        width.saturating_sub(1)
    } else {
        prefix
            .len()
            .saturating_add(cursor.saturating_sub(scroll))
            .min(width.saturating_sub(1))
    };
    frame.set_cursor_position((area.x.saturating_add(cursor_offset as u16), area.y));
}
