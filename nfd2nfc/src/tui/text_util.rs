use ratatui::layout::{Position, Rect};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Calculate the number of wrapped lines for a message given inner width (unicode-aware).
pub fn wrapped_line_count(text: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let text_width = UnicodeWidthStr::width(text);
    if text_width == 0 {
        return 1;
    }
    text_width.div_ceil(width)
}

/// Wrap text to fit within max_width, respecting Unicode character boundaries.
pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![text.to_string()];
    }

    let mut lines = Vec::new();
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

    if !current_line.is_empty() {
        lines.push(current_line);
    }

    if lines.is_empty() {
        lines.push(String::new());
    }

    lines
}

/// Keep the end of `text` within `max_width` columns, with "…" in front when cut.
pub fn truncate_start(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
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
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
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
}
