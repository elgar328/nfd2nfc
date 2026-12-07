//! Single-line text input with a char-based cursor (wide-character aware).

use crossterm::event::KeyCode;
use unicode_width::UnicodeWidthChar;

use crate::tui::text_util;

#[derive(Debug, Default, Clone)]
pub struct TextInput {
    value: String,
    /// Cursor position in chars (0..=len).
    cursor: usize,
}

impl TextInput {
    pub fn new(value: &str) -> Self {
        Self {
            value: value.to_string(),
            cursor: value.chars().count(),
        }
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    fn len(&self) -> usize {
        self.value.chars().count()
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.value.len())
    }

    pub fn insert(&mut self, c: char) {
        let i = self.byte_index(self.cursor);
        self.value.insert(i, c);
        self.cursor += 1;
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            let i = self.byte_index(self.cursor);
            self.value.remove(i);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.len() {
            let i = self.byte_index(self.cursor);
            self.value.remove(i);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.len();
    }

    /// Apply an editing key. Returns false if the key is not an editing key.
    pub fn handle_key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char(c) => self.insert(c),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            _ => return false,
        }
        true
    }

    /// The part of the value that fits in `width` columns with the cursor in view,
    /// and the cursor column within it. As drawn (`text_util::screen_char`, one for
    /// one, so the cursor stays on its character).
    pub fn visible(&self, width: usize) -> (String, usize) {
        if width == 0 {
            return (String::new(), 0);
        }
        let chars: Vec<char> = self.value.chars().map(text_util::screen_char).collect();
        let char_w = |c: &char| c.width().unwrap_or(0);
        let width_between =
            |from: usize, to: usize| -> usize { chars[from..to].iter().map(char_w).sum() };

        // Scroll so that the text before the cursor plus the cursor cell (the character
        // under it, or one column at the end) fits.
        let cursor_w = chars.get(self.cursor).map_or(1, |c| char_w(c).max(1));
        let mut start = 0;
        while start < self.cursor && width_between(start, self.cursor) + cursor_w > width {
            start += 1;
        }
        // Never start with a mark whose base was scrolled off (stops at the cursor).
        let is_mark = |c: &char| char_w(c) == 0 || text_util::is_stand_in(*c);
        while start < self.cursor && chars.get(start).is_some_and(is_mark) {
            start += 1;
        }

        let mut end = start;
        let mut used = 0;
        while let Some(c) = chars.get(end) {
            let w = char_w(c);
            if used + w > width {
                break;
            }
            used += w;
            end += 1;
        }
        // A sound mark that does not fit takes its letter out with it.
        if chars.get(end).is_some_and(|&c| text_util::is_stand_in(c)) {
            while end > start && text_util::is_stand_in(chars[end - 1]) {
                end -= 1;
            }
            end = end.saturating_sub(1).max(start);
        }
        let out = chars[start..end].iter().collect();
        (out, width_between(start, self.cursor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_at_cursor() {
        let mut t = TextInput::new("ac");
        t.left();
        t.insert('b');
        assert_eq!(t.value(), "abc");
        t.home();
        t.delete();
        assert_eq!(t.value(), "bc");
        t.end();
        t.backspace();
        assert_eq!(t.value(), "b");
    }

    #[test]
    fn handles_wide_characters() {
        let mut t = TextInput::new("");
        for c in "한글.app".chars() {
            t.handle_key(KeyCode::Char(c));
        }
        assert_eq!(t.value(), "한글.app");
        t.home();
        t.right();
        t.backspace();
        assert_eq!(t.value(), "글.app");
        let (text, col) = t.visible(20);
        assert_eq!(text, "글.app");
        assert_eq!(col, 0);
    }

    #[test]
    fn scrolls_to_keep_cursor_visible() {
        let t = TextInput::new("가나다라마");
        // 5 wide chars = 10 columns; with 6 columns the cursor (at the end) must stay visible.
        let (text, col) = t.visible(6);
        assert_eq!(text, "라마");
        assert_eq!(col, 4);
    }

    #[test]
    fn keeps_a_wide_character_under_the_cursor_in_view() {
        let mut t = TextInput::new("ab가");
        t.left();
        assert_eq!(t.visible(3), ("b가".to_string(), 1));
    }

    #[test]
    fn never_starts_with_a_combining_mark() {
        let t = TextInput::new("e\u{301}xyz");
        assert_eq!(t.visible(4), ("xyz".to_string(), 3));
    }

    #[test]
    fn a_sound_mark_takes_a_column_and_stays_with_its_letter() {
        // "ﾃﾞｽ": the mark is laid out by its stand-in, one column.
        let mut t = TextInput::new("\u{FF83}\u{FF9E}\u{FF7D}");
        assert_eq!(t.visible(10), ("\u{FF83}\u{FDD0}\u{FF7D}".to_string(), 3));
        t.left();
        assert_eq!(t.visible(10).1, 2);
        // Cut at the end: the letter goes with its mark.
        t.home();
        assert_eq!(t.visible(1), (String::new(), 0));
        // Scrolled: never starts with the mark.
        let t = TextInput::new("\u{FF83}\u{FF9E}ab");
        assert_eq!(t.visible(3), ("ab".to_string(), 2));
    }

    #[test]
    fn a_wide_character_in_one_column_shows_nothing() {
        let mut t = TextInput::new("a가");
        t.left();
        assert_eq!(t.visible(1), (String::new(), 0));
        t.home();
        assert_eq!(t.visible(1), ("a".to_string(), 0));
    }

    #[test]
    fn ignores_non_editing_keys() {
        let mut t = TextInput::new("x");
        assert!(!t.handle_key(KeyCode::Enter));
        assert!(!t.handle_key(KeyCode::Esc));
        assert_eq!(t.value(), "x");
    }
}
