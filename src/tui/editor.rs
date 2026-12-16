use std::path::PathBuf;
use std::time::SystemTime;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Lightweight, UTF-8-safe multi-line inline markdown editor for quick in-TUI edits.
#[derive(Debug, Clone)]
pub struct InlineEditor {
    pub target_slug: String,
    pub target_path: PathBuf,
    pub loaded_mtime: Option<SystemTime>,
    pub lines: Vec<String>,
    /// Current line index (`0..lines.len()`).
    pub row: usize,
    /// Current character (not byte) offset within `lines[row]`.
    pub col: usize,
    pub scroll: u16,
    /// Set true on keyboard movement/editing so viewport follows cursor; cleared on mouse scroll so mouse panning sticks.
    pub follow_cursor: bool,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    None,
    Save,
    Cancel,
}

impl InlineEditor {
    pub fn open(
        slug: String,
        path: PathBuf,
        loaded_mtime: Option<SystemTime>,
        content: &str,
    ) -> Self {
        let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        Self {
            target_slug: slug,
            target_path: path,
            loaded_mtime,
            lines,
            row: 0,
            col: 0,
            scroll: 0,
            follow_cursor: true,
            dirty: false,
        }
    }

    pub fn text(&self) -> String {
        let mut out = self.lines.join("\n");
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> EditorAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('s') => return EditorAction::Save,
                KeyCode::Char('a') => {
                    self.col = 0;
                    self.follow_cursor = true;
                    return EditorAction::None;
                }
                KeyCode::Char('e') => {
                    self.col = self.current_line_chars();
                    self.follow_cursor = true;
                    return EditorAction::None;
                }
                _ => return EditorAction::None,
            }
        }

        self.follow_cursor = true;
        match key.code {
            KeyCode::Esc => return EditorAction::Cancel,
            KeyCode::Up => self.move_up(1),
            KeyCode::Down => self.move_down(1),
            KeyCode::PageUp => self.move_up(12),
            KeyCode::PageDown => self.move_down(12),
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.current_line_chars(),
            KeyCode::Enter => self.insert_newline(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_char(),
            KeyCode::Tab => self.insert_str("  "),
            KeyCode::Char(c) => self.insert_char(c),
            _ => {}
        }

        EditorAction::None
    }

    pub fn insert_paste(&mut self, text: &str) {
        self.follow_cursor = true;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut parts = normalized.split('\n');
        if let Some(first) = parts.next() {
            self.insert_str(first);
        }
        for part in parts {
            self.insert_newline();
            self.insert_str(part);
        }
    }

    pub fn ensure_visual_row_visible(&mut self, cursor_visual_row: usize, viewport_height: u16) {
        if !self.follow_cursor {
            return;
        }
        let height = viewport_height.max(1) as usize;
        let scroll = self.scroll as usize;
        if cursor_visual_row < scroll {
            self.scroll = cursor_visual_row.min(u16::MAX as usize) as u16;
        } else if cursor_visual_row >= scroll + height {
            self.scroll = (cursor_visual_row + 1 - height).min(u16::MAX as usize) as u16;
        }
    }

    fn current_line_chars(&self) -> usize {
        self.lines[self.row].chars().count()
    }

    fn byte_index_at_col(line: &str, char_col: usize) -> usize {
        line.char_indices()
            .nth(char_col)
            .map(|(idx, _)| idx)
            .unwrap_or(line.len())
    }

    fn clamp_col(&mut self) {
        let max = self.current_line_chars();
        if self.col > max {
            self.col = max;
        }
    }

    fn move_up(&mut self, amount: usize) {
        self.row = self.row.saturating_sub(amount);
        self.clamp_col();
    }

    fn move_down(&mut self, amount: usize) {
        self.row = (self.row + amount).min(self.lines.len().saturating_sub(1));
        self.clamp_col();
    }

    fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.current_line_chars();
        }
    }

    fn move_right(&mut self) {
        if self.col < self.current_line_chars() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    fn insert_char(&mut self, c: char) {
        let byte_idx = Self::byte_index_at_col(&self.lines[self.row], self.col);
        self.lines[self.row].insert(byte_idx, c);
        self.col += 1;
        self.dirty = true;
    }

    fn insert_str(&mut self, s: &str) {
        let byte_idx = Self::byte_index_at_col(&self.lines[self.row], self.col);
        self.lines[self.row].insert_str(byte_idx, s);
        self.col += s.chars().count();
        self.dirty = true;
    }

    fn insert_newline(&mut self) {
        let byte_idx = Self::byte_index_at_col(&self.lines[self.row], self.col);
        let tail = self.lines[self.row].split_off(byte_idx);
        self.row += 1;
        self.lines.insert(self.row, tail);
        self.col = 0;
        self.dirty = true;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let start = Self::byte_index_at_col(&self.lines[self.row], self.col - 1);
            let end = Self::byte_index_at_col(&self.lines[self.row], self.col);
            self.lines[self.row].replace_range(start..end, "");
            self.col -= 1;
            self.dirty = true;
        } else if self.row > 0 {
            let current = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.current_line_chars();
            self.lines[self.row].push_str(&current);
            self.dirty = true;
        }
    }

    fn delete_char(&mut self) {
        let len = self.current_line_chars();
        if self.col < len {
            let start = Self::byte_index_at_col(&self.lines[self.row], self.col);
            let end = Self::byte_index_at_col(&self.lines[self.row], self.col + 1);
            self.lines[self.row].replace_range(start..end, "");
            self.dirty = true;
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
            self.dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_utf8_and_multiline_cleanly() {
        let mut ed = InlineEditor::open(
            "demo".into(),
            PathBuf::from("demo.md"),
            None,
            "Hello café\nWorld",
        );
        ed.col = 10; // end of "Hello café"
        ed.insert_char('!');
        assert_eq!(ed.lines[0], "Hello café!");
        ed.insert_newline();
        ed.insert_paste("line A\nline B");
        assert_eq!(ed.lines, vec!["Hello café!", "line A", "line B", "World"]);
        ed.backspace();
        assert_eq!(ed.lines[2], "line ");
    }
}
