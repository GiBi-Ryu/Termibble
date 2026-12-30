use std::collections::VecDeque;

pub const DEFAULT_TRANSCRIPT_CAPACITY: usize = 1000;
pub const MAX_TRANSCRIPT_LINE_CHARS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBuffer {
    lines: VecDeque<String>,
    capacity: usize,
    scroll_offset: usize,
    open_stream: Option<String>,
}

impl Default for TranscriptBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_TRANSCRIPT_CAPACITY)
    }
}

impl TranscriptBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            capacity: capacity.max(1),
            scroll_offset: 0,
            open_stream: None,
        }
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub const fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }

    pub fn push_line(&mut self, text: &str) {
        self.open_stream = None;
        let sanitized = sanitize_text(text);
        if sanitized.is_empty() {
            return;
        }
        for part in sanitized.split('\n') {
            let part = part.trim_end_matches('\r');
            if part.is_empty() {
                continue;
            }
            self.push_raw_line(truncate_chars(part, MAX_TRANSCRIPT_LINE_CHARS));
        }
    }

    pub fn push_delta(&mut self, stream: &str, text: &str) {
        let sanitized = sanitize_text(text);
        if sanitized.is_empty() {
            return;
        }
        let stream = stream.trim();
        let stream = if stream.is_empty() { "codex" } else { stream };
        let continues = self.open_stream.as_deref() == Some(stream);
        let mut parts = sanitized.split('\n').peekable();
        let first = parts.next().unwrap_or_default();

        if !first.is_empty() {
            if continues {
                if let Some(last) = self.lines.back_mut() {
                    append_truncated(last, first, MAX_TRANSCRIPT_LINE_CHARS);
                }
            } else {
                self.push_raw_line(truncate_chars(first, MAX_TRANSCRIPT_LINE_CHARS));
            }
        }

        let had_newline = parts.peek().is_some();
        if had_newline {
            for part in parts {
                let part = part.trim_end_matches('\r');
                if part.is_empty() {
                    continue;
                }
                self.push_raw_line(truncate_chars(part, MAX_TRANSCRIPT_LINE_CHARS));
            }
        }

        if sanitized.ends_with('\n') {
            self.open_stream = None;
        } else {
            self.open_stream = Some(stream.to_owned());
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        let max_offset = self.lines.len().saturating_sub(1);
        self.scroll_offset = self.scroll_offset.saturating_add(lines).min(max_offset);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
    }

    pub fn scroll_to_top(&mut self) {
        self.scroll_offset = self.lines.len().saturating_sub(1);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
    }

    pub fn visible_lines(&self, height: usize) -> Vec<&str> {
        if height == 0 || self.lines.is_empty() {
            return Vec::new();
        }
        let max_scroll = self.lines.len().saturating_sub(height);
        let offset = self.scroll_offset.min(max_scroll);
        let end = self.lines.len().saturating_sub(offset);
        let start = end.saturating_sub(height);
        self.lines
            .iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .map(String::as_str)
            .collect()
    }

    fn push_raw_line(&mut self, line: String) {
        if line.is_empty() {
            return;
        }
        if self.lines.len() >= self.capacity {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        if self.scroll_offset > 0 {
            self.scroll_offset = self.scroll_offset.saturating_add(1);
        }
    }
}

fn append_truncated(existing: &mut String, addition: &str, max_chars: usize) {
    let current = existing.chars().count();
    if current >= max_chars {
        return;
    }
    let remaining = max_chars.saturating_sub(current);
    existing.extend(addition.chars().take(remaining));
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut output = text.chars().take(max_chars).collect::<String>();
    if text.chars().count() > max_chars && max_chars >= 3 {
        let mut chars = output.chars().collect::<Vec<_>>();
        chars.truncate(max_chars - 3);
        output = chars.into_iter().collect();
        output.push_str("...");
    }
    output
}

/// Strips terminal control/escape sequences and control characters before
/// transcript text is rendered. Keeps printable Unicode and newlines.
pub fn sanitize_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut escaped = false;
                    for next in chars.by_ref() {
                        if next == '\u{7}' {
                            break;
                        }
                        if escaped && next == '\\' {
                            break;
                        }
                        escaped = next == '\u{1b}';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' => output.push('\n'),
            '\r' => {}
            '\t' => output.push_str("    "),
            character if character.is_control() => {}
            character => output.push(character),
        }
    }
    output
}
