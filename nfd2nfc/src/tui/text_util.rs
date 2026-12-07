use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_normalization::{UnicodeNormalization, is_nfc};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Text as drawn: in NFC, since terminals draw decomposed text (Hangul jamo above
/// all) badly. For display only (drawn cells, listing order, cut text): matching,
/// saving and converting use the text as stored.
pub fn display_text(text: &str) -> String {
    text.nfc().collect()
}

/// Every cell of `buffer` in NFC, as sent to the terminal (display only). ratatui
/// never splits a grapheme cluster across cells, and composing keeps the width
/// (canonically equivalent text has the same width), so nothing moves: not the
/// layout, not the cursor.
pub fn compose_cells(buffer: &mut Buffer) {
    for cell in &mut buffer.content {
        let symbol = cell.symbol();
        if symbol.is_ascii() || is_nfc(symbol) {
            continue;
        }
        let composed = display_text(symbol);
        debug_assert_eq!(composed.width(), symbol.width(), "{symbol:?}");
        cell.set_symbol(&composed);
    }
}

/// Number of lines `text` takes in a `Paragraph` wrapped (`Wrap { trim }`) to
/// `width` columns: the count of ratatui's own word wrapping, so a box sized by it
/// fits what is drawn. At least 1.
pub fn wrapped_height(text: &str, width: u16, trim: bool) -> u16 {
    let lines = Paragraph::new(text)
        .wrap(Wrap { trim })
        .line_count(width.max(1));
    u16::try_from(lines).unwrap_or(u16::MAX).max(1)
}

/// Wrap text to fit within max_width, respecting Unicode character boundaries. Line
/// breaks in the text start a new line (trailing ones are dropped). At least one
/// line.
pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.trim_end_matches(['\n', '\r']).split('\n') {
        wrap_line(
            line.strip_suffix('\r').unwrap_or(line),
            max_width,
            &mut lines,
        );
    }
    lines
}

/// Wrap one line of text into `lines`: at least one line, all of it at width 0.
fn wrap_line(text: &str, max_width: usize, lines: &mut Vec<String>) {
    if max_width == 0 {
        lines.push(text.to_string());
        return;
    }
    let start = lines.len();
    let mut current_line = String::new();
    let mut current_width = 0;

    for c in text.chars() {
        let char_width = c.width().unwrap_or(0);

        if current_width + char_width > max_width && !current_line.is_empty() {
            lines.push(current_line);
            current_line = String::new();
            current_width = 0;
        }

        current_line.push(c);
        current_width += char_width;
    }

    if !current_line.is_empty() || lines.len() == start {
        lines.push(current_line);
    }
}

/// Keep the end of `text` within `max_width` columns, with "…" in front when cut.
/// The text is shown in NFC, and a cut never leaves a combining mark in front.
pub fn truncate_start(text: &str, max_width: usize) -> String {
    let text = display_text(text);
    if UnicodeWidthStr::width(text.as_str()) <= max_width {
        return text;
    }
    if max_width == 0 {
        return String::new();
    }
    let mut kept = Vec::new();
    let mut width = 1; // the "…"
    for c in text.chars().rev() {
        let w = c.width().unwrap_or(0);
        if width + w > max_width {
            break;
        }
        width += w;
        kept.push(c);
    }
    // A mark whose base was cut off would show on its own.
    while kept.last().is_some_and(|c| c.width() == Some(0)) {
        kept.pop();
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

/// The start of `text` that fits in `max_width` columns (no marker added).
pub fn truncate_end(text: &str, max_width: usize) -> String {
    let mut width = 0;
    text.chars()
        .take_while(|c| {
            width += c.width().unwrap_or(0);
            width <= max_width
        })
        .collect()
}

/// The start of `text` within `max_width` columns, ending with "…" when cut. Shown
/// in NFC, so a cut never splits a composed character.
pub fn ellipsize_end(text: &str, max_width: usize) -> String {
    let text = display_text(text);
    if text.width() <= max_width {
        return text;
    }
    if max_width == 0 {
        return String::new();
    }
    let mut head = truncate_end(&text, max_width - 1);
    head.push('…');
    head
}

/// Resolve a mouse click to a list item index.
///
/// `rows` is the area the list items were drawn in (one line each), `offset` the
/// index of the first item drawn and `count` the number of items. Returns the
/// index of the clicked item, or `None` if the click is outside the items.
pub fn clicked_list_index(pos: Position, rows: Rect, offset: usize, count: usize) -> Option<usize> {
    if !rows.contains(pos) {
        return None;
    }
    let idx = (pos.y - rows.y) as usize + offset;
    (idx < count).then_some(idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_text_composes_but_keeps_compatibility_characters() {
        assert_eq!(display_text("\u{1100}\u{1161}"), "\u{AC00}");
        assert_eq!(display_text("e\u{0301}"), "\u{E9}");
        // Halfwidth katakana with its sound mark has no canonical composition.
        assert_eq!(display_text("\u{FF83}\u{FF9E}"), "\u{FF83}\u{FF9E}");
    }

    #[test]
    fn compose_cells_keeps_every_cell_in_place() {
        use ratatui::style::{Color, Style};
        use ratatui::widgets::Widget;

        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = Buffer::empty(area);
        let style = Style::default().fg(Color::Cyan);
        // NFD "가", "b", NFD "é", halfwidth "ﾃﾞ" (no canonical composition).
        Paragraph::new("\u{1100}\u{1161}b e\u{0301} \u{FF83}\u{FF9E}")
            .style(style)
            .render(area, &mut buffer);
        let widths =
            |b: &Buffer| -> Vec<usize> { b.content.iter().map(|c| c.symbol().width()).collect() };
        let before = widths(&buffer);

        compose_cells(&mut buffer);
        let symbols: Vec<&str> = buffer.content.iter().map(|c| c.symbol()).collect();
        assert_eq!(
            symbols,
            [
                "\u{AC00}",
                " ",
                "b",
                " ",
                "\u{E9}",
                " ",
                "\u{FF83}\u{FF9E}",
                " ",
                " ",
                " "
            ]
        );
        assert_eq!(widths(&buffer), before);
        assert_eq!(buffer.content[0].fg, Color::Cyan);
    }

    /// Tables and lists (the Config table, Browser and Add Path) draw through spans,
    /// which place clusters on their own: their cells are composed too.
    #[test]
    fn compose_cells_covers_tables_and_lists() {
        use ratatui::widgets::{Cell, List, ListItem, Row, Table, Widget};

        let nfd = "~/\u{1103}\u{1173}\u{1105}\u{1161}e\u{0301}";
        let area = Rect::new(0, 0, 20, 2);
        let mut buffer = Buffer::empty(area);
        Widget::render(
            Table::new(
                [Row::new([Cell::from(nfd)])],
                [ratatui::layout::Constraint::Length(20)],
            ),
            Rect::new(0, 0, 20, 1),
            &mut buffer,
        );
        Widget::render(
            List::new([ListItem::new(nfd)]),
            Rect::new(0, 1, 20, 1),
            &mut buffer,
        );
        compose_cells(&mut buffer);
        for y in 0..2 {
            let row: String = (0..20).map(|x| buffer[(x, y)].symbol()).collect();
            assert!(row.starts_with("~/\u{B4DC} \u{B77C} \u{E9}"), "{row:?}");
        }
    }

    #[test]
    fn ellipsize_end_keeps_the_start_in_nfc() {
        assert_eq!(ellipsize_end("가나다", 5), "가나…");
        assert_eq!(ellipsize_end("가나다", 4), "가…");
        assert_eq!(ellipsize_end("\u{1100}\u{1161}\u{1102}\u{1161}", 4), "가나");
        assert_eq!(ellipsize_end("\u{1100}\u{1161}\u{1102}\u{1161}", 3), "가…");
        assert_eq!(ellipsize_end("abc", 3), "abc");
        assert_eq!(ellipsize_end("abc", 0), "");
        assert_eq!(ellipsize_end("abc", 1), "…");
    }

    #[test]
    fn truncate_start_keeps_the_end_by_display_width() {
        assert_eq!(truncate_start("~/Desktop", 20), "~/Desktop");
        assert_eq!(truncate_start("~/a/b/Desktop", 8), "…Desktop");
        // Wide characters take two columns; one that does not fit whole is left out.
        assert_eq!(truncate_start("~/문서/바탕화면", 9), "…바탕화면");
        assert_eq!(truncate_start("~/문서/바탕화면", 10), "…/바탕화면");
        assert_eq!(
            UnicodeWidthStr::width(truncate_start("가나다라", 4).as_str()),
            3
        );
    }

    #[test]
    fn truncate_start_never_leaves_a_lone_mark() {
        assert_eq!(truncate_start("abc", 0), "");
        // "가나" decomposed: shown composed, and never "…ᅡ나".
        let nfd = "\u{1100}\u{1161}\u{1102}\u{1161}";
        assert_eq!(truncate_start(nfd, 3), "…\u{B098}");
        assert_eq!(truncate_start(nfd, 4), "\u{AC00}\u{B098}");
        // A mark without a composed form goes with its base.
        assert_eq!(truncate_start("xa\u{0328}\u{0301}", 1), "…");
    }

    #[test]
    fn truncate_end_keeps_the_start_by_display_width() {
        assert_eq!(truncate_end("abc", 2), "ab");
        assert_eq!(truncate_end("abc", 5), "abc");
        assert_eq!(truncate_end("가나", 3), "가");
        assert_eq!(truncate_end("x", 0), "");
    }

    #[test]
    fn wrap_text_breaks_at_newlines() {
        assert_eq!(wrap_text("one\ntwo", 10), ["one", "two"]);
        assert_eq!(wrap_text("one\n\ntwo\n", 10), ["one", "", "two"]);
        assert_eq!(wrap_text("abcdef\r\ngh", 4), ["abcd", "ef", "gh"]);
        assert_eq!(wrap_text("", 4), [""]);
        assert_eq!(wrap_text("a\nb", 0), ["a", "b"]);
    }

    #[test]
    fn clicked_list_index_uses_the_drawn_rows() {
        let rows = Rect::new(2, 5, 10, 3);
        let at = |x, y| Position { x, y };
        assert_eq!(clicked_list_index(at(2, 5), rows, 0, 10), Some(0));
        assert_eq!(clicked_list_index(at(11, 7), rows, 0, 10), Some(2));
        // Outside the rows: above, below, left and right.
        assert_eq!(clicked_list_index(at(2, 4), rows, 0, 10), None);
        assert_eq!(clicked_list_index(at(2, 8), rows, 0, 10), None);
        assert_eq!(clicked_list_index(at(1, 5), rows, 0, 10), None);
        assert_eq!(clicked_list_index(at(12, 5), rows, 0, 10), None);
        // The scroll offset is added; rows past the last item are empty.
        assert_eq!(clicked_list_index(at(3, 6), rows, 4, 10), Some(5));
        assert_eq!(clicked_list_index(at(3, 7), rows, 0, 2), None);
    }

    #[test]
    fn wrapped_height_counts_word_wrapping() {
        // 3 lines by characters (67 / 30), but 4 when wrapped at word boundaries.
        let word = "x".repeat(16);
        let text = [word.as_str(); 4].join(" ");
        assert_eq!(wrapped_height(&text, 30, false), 4);
        assert_eq!(wrapped_height("one\ntwo", 30, false), 2);
        assert_eq!(wrapped_height("", 30, true), 1);
        assert_eq!(wrapped_height("abc", 0, true), 3);
    }
}
