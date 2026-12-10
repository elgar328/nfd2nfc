use nfd2nfc_core::{compose, is_composed};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Text as drawn: composed (`nfd2nfc_core::compose`), since terminals draw
/// decomposed text (Hangul jamo above all) badly. Like a conversion, it keeps the
/// characters NFC would replace on their own (CJK compatibility ideographs, …), so
/// a name shows as stored. For display only (listing order, matching a drawn name):
/// matching, saving and converting use the text as stored. Text put in widgets goes
/// through `screen_text` instead.
pub fn display_text(text: &str) -> String {
    compose(text)
}

// Halfwidth katakana sound marks. unicode-width (and so ratatui) gives them no
// column, so "ﾃﾞ" is laid out in one, while terminals draw the pair in two (or in
// one: they differ). Laid out with a one-column stand-in each, they get their
// column; `compose_cells` puts the marks back, joined to their letter's cell.
const VOICED_MARK: char = '\u{FF9E}';
const SEMI_VOICED_MARK: char = '\u{FF9F}';
// Noncharacters: never meant to be shown, so taken for the stand-ins.
const VOICED_STAND_IN: char = '\u{FDD0}';
const SEMI_VOICED_STAND_IN: char = '\u{FDD1}';

/// A character as laid out (see `screen_text`): a halfwidth sound mark becomes its
/// one-column stand-in, and a stand-in found in the text becomes U+FFFD (it has no
/// glyph anyway), so that every stand-in on screen stands for a mark.
pub fn screen_char(c: char) -> char {
    match c {
        VOICED_MARK => VOICED_STAND_IN,
        SEMI_VOICED_MARK => SEMI_VOICED_STAND_IN,
        VOICED_STAND_IN | SEMI_VOICED_STAND_IN => char::REPLACEMENT_CHARACTER,
        c => c,
    }
}

/// Text to put in a widget: composed (`display_text`), with each halfwidth sound mark
/// as its stand-in (`screen_char`). Apply it once, to the text as stored: applied
/// again, it turns the stand-ins into U+FFFD. The cutting and wrapping helpers here
/// take the stored text and apply it themselves.
pub fn screen_text(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    display_text(text).chars().map(screen_char).collect()
}

/// A stand-in for a halfwidth sound mark (laid out, not yet drawn).
pub(crate) fn is_stand_in(c: char) -> bool {
    matches!(c, VOICED_STAND_IN | SEMI_VOICED_STAND_IN)
}

fn is_sound_mark(c: char) -> bool {
    matches!(c, VOICED_MARK | SEMI_VOICED_MARK)
}

/// The mark a stand-in stands for (other characters as they are).
fn mark_of(c: char) -> char {
    match c {
        VOICED_STAND_IN => VOICED_MARK,
        SEMI_VOICED_STAND_IN => SEMI_VOICED_MARK,
        c => c,
    }
}

/// Whether a stand-in may join the cell ending with `c`: a halfwidth katakana
/// letter, or a mark joined to one already.
fn takes_sound_mark(c: char) -> bool {
    ('\u{FF66}'..='\u{FF9D}').contains(&c) || is_sound_mark(c)
}

/// Whether a drawn cell holds a halfwidth sound mark: a letter with the marks
/// joined to it by `compose_cells`.
pub fn has_sound_mark(symbol: &str) -> bool {
    symbol.contains([VOICED_MARK, SEMI_VOICED_MARK])
}

/// Columns a drawn cell was laid out in: its width, plus one per joined sound mark
/// (each had a stand-in's column).
pub fn layout_width(symbol: &str) -> usize {
    symbol.width() + symbol.chars().filter(|&c| is_sound_mark(c)).count()
}

/// Every cell of `buffer` as sent to the terminal (display only), row by row:
///
/// - Composed (`display_text`). ratatui never splits a grapheme cluster across
///   cells, and composing keeps the width (canonically equivalent text has the same
///   width), so nothing moves: not the layout, not the cursor.
/// - A sound mark not laid out by a stand-in (text that skipped `screen_text`) is
///   left out: it had no column.
/// - A stand-in goes back to its mark, joined to the cell of its letter (the cell
///   before it, a halfwidth katakana letter), and its own cell is skipped. The pair
///   is then printed at once, and the backend moves the cursor to the next cell, so
///   whatever width the terminal gives the pair, what follows stays in place
///   (`terminal::SoundMarkBackend` clears the columns first). A stand-in with no
///   letter before it (a line broken or covered between them) shows as a space: a
///   lone mark printed after a cursor move hides the next cell in some terminals.
pub fn compose_cells(buffer: &mut Buffer) {
    let width = usize::from(buffer.area.width);
    if width == 0 {
        return;
    }
    for row in buffer.content.chunks_mut(width) {
        // The cell a stand-in in the next cell would join.
        let mut owner: Option<usize> = None;
        for x in 0..row.len() {
            let symbol = row[x].symbol();
            let marked = |c: char| is_sound_mark(c) || is_stand_in(c);
            if symbol.is_ascii() || (is_composed(symbol) && !symbol.contains(marked)) {
                owner = Some(x);
                continue;
            }
            let mut text = if is_composed(symbol) {
                symbol.to_string()
            } else {
                let composed = display_text(symbol);
                debug_assert_eq!(composed.width(), symbol.width(), "{symbol:?}");
                composed
            };
            text.retain(|c| !is_sound_mark(c));
            if text.starts_with(is_stand_in) {
                let marks: String = text.chars().map(mark_of).collect();
                let joins = owner.is_some_and(|o| {
                    row[o]
                        .symbol()
                        .chars()
                        .next_back()
                        .is_some_and(takes_sound_mark)
                });
                row[x].set_symbol(" ");
                match owner {
                    Some(o) if joins => {
                        let joined = format!("{}{marks}", row[o].symbol());
                        row[o].set_symbol(&joined);
                        row[x].set_skip(true);
                    }
                    _ => owner = Some(x),
                }
                continue;
            }
            // A stand-in inside a cluster (after a prepended character): left out.
            text.retain(|c| !is_stand_in(c));
            if text.is_empty() {
                text.push(' ');
            }
            if text != row[x].symbol() {
                row[x].set_symbol(&text);
            }
            owner = Some(x);
        }
    }
}

/// Number of lines `text` (as drawn: from `screen_text`) takes in a `Paragraph`
/// wrapped (`Wrap { trim }`) to `width` columns: the count of ratatui's own word
/// wrapping, so a box sized by it fits what is drawn. At least 1.
pub fn wrapped_height(text: &str, width: u16, trim: bool) -> u16 {
    let lines = Paragraph::new(text)
        .wrap(Wrap { trim })
        .line_count(width.max(1));
    u16::try_from(lines).unwrap_or(u16::MAX).max(1)
}

/// Wrap text to fit within max_width, respecting Unicode character boundaries, as
/// drawn (`screen_text`). Line breaks in the text start a new line (trailing ones
/// are dropped). At least one line.
pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let text = screen_text(text);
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
            // A sound mark goes to the next line with its letter, where they fit
            // and the letter is not all the line holds.
            let mut carried = String::new();
            if is_stand_in(c) {
                let group = mark_group_start(&current_line);
                let moved = current_line[group..].width();
                if group > 0 && moved + char_width <= max_width {
                    carried = current_line.split_off(group);
                }
            }
            lines.push(current_line);
            current_width = carried.width();
            current_line = carried;
        }

        current_line.push(c);
        current_width += char_width;
    }

    if !current_line.is_empty() || lines.len() == start {
        lines.push(current_line);
    }
}

/// Where the last letter of `text` starts, with the sound mark stand-ins after it:
/// the byte index of that letter (or of the first stand-in, without one).
fn mark_group_start(text: &str) -> usize {
    let mut start = text.len();
    for (i, c) in text.char_indices().rev() {
        start = i;
        if !is_stand_in(c) {
            break;
        }
    }
    start
}

/// The start of `text` (as drawn: from `screen_text`) that fits in `max_width`
/// columns. A sound mark that does not fit takes its letter out with it.
fn cut_end(text: &str, max_width: usize) -> String {
    let mut width = 0;
    let mut head: String = text
        .chars()
        .take_while(|c| {
            width += c.width().unwrap_or(0);
            width <= max_width
        })
        .collect();
    if text[head.len()..].starts_with(is_stand_in) {
        head.truncate(mark_group_start(&head));
    }
    head
}

/// Keep the end of `text` within `max_width` columns, with "…" in front when cut.
/// The text is shown as drawn (`screen_text`), and a cut never leaves a combining
/// mark (or a sound mark) in front.
pub fn truncate_start(text: &str, max_width: usize) -> String {
    let text = screen_text(text);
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
    while kept
        .last()
        .is_some_and(|&c| c.width() == Some(0) || is_stand_in(c))
    {
        kept.pop();
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

/// The start of `text` that fits in `max_width` columns (no marker added), as drawn
/// (`screen_text`).
pub fn truncate_end(text: &str, max_width: usize) -> String {
    cut_end(&screen_text(text), max_width)
}

/// The start of `text` within `max_width` columns, ending with "…" when cut. Shown
/// as drawn (`screen_text`), so a cut never splits a composed character.
pub fn ellipsize_end(text: &str, max_width: usize) -> String {
    let text = screen_text(text);
    if text.width() <= max_width {
        return text;
    }
    if max_width == 0 {
        return String::new();
    }
    let mut head = cut_end(&text, max_width - 1);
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
        // CJK compatibility ideographs and signs NFC would replace stay as stored.
        assert_eq!(display_text("\u{FA19}\u{212B}"), "\u{FA19}\u{212B}");
        assert_eq!(display_text("\u{1100}\u{1161}\u{FA19}"), "\u{AC00}\u{FA19}");
    }

    #[test]
    fn compose_cells_keeps_compatibility_ideographs() {
        use ratatui::widgets::Widget;

        let area = Rect::new(0, 0, 6, 1);
        let mut buffer = Buffer::empty(area);
        // NFD "가", U+FA19 (a CJK compatibility ideograph), the Angstrom sign.
        Paragraph::new("\u{1100}\u{1161}\u{FA19}\u{212B}").render(area, &mut buffer);
        compose_cells(&mut buffer);
        let symbols: Vec<&str> = buffer.content.iter().map(|c| c.symbol()).collect();
        assert_eq!(symbols, ["\u{AC00}", " ", "\u{FA19}", " ", "\u{212B}", " "]);
    }

    #[test]
    fn compose_cells_keeps_every_cell_in_place() {
        use ratatui::style::{Color, Style};
        use ratatui::widgets::Widget;

        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = Buffer::empty(area);
        let style = Style::default().fg(Color::Cyan);
        // NFD "가", "b", NFD "é", halfwidth "ﾃﾞ" not from `screen_text` (laid out
        // in one column: its mark is left out).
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
                "\u{AC00}", " ", "b", " ", "\u{E9}", " ", "\u{FF83}", " ", " ", " "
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

    /// Symbols of row `y`, with "~" for a skipped cell.
    fn row_symbols(buffer: &Buffer, y: u16) -> Vec<String> {
        (0..buffer.area.width)
            .map(|x| {
                let cell = &buffer[(x, y)];
                if cell.skip {
                    "~".to_string()
                } else {
                    cell.symbol().to_string()
                }
            })
            .collect()
    }

    #[test]
    fn unicode_width_gives_sound_marks_no_column() {
        // What the stand-ins are for. unicode-width 0.2.3 gives the marks a column
        // (ratatui 0.30.0 allows at most 0.2.2): laid out by it, "ﾃﾞ" no longer
        // needs a stand-in, and stand-in, join and `layout_width` must be revisited
        // (measured in WezTerm: plain ratatui with it is still off, differently).
        assert_eq!(VOICED_MARK.width(), Some(0));
        assert_eq!(SEMI_VOICED_MARK.width(), Some(0));
        assert_eq!("\u{FF83}\u{FF9E}".width(), 1);
    }

    #[test]
    fn screen_text_lays_sound_marks_out_with_stand_ins() {
        // "ﾃﾞ": one column per character, as terminals draw at least.
        let shown = screen_text("\u{FF83}\u{FF9E}\u{FF8A}\u{FF9F}");
        assert_eq!(shown, "\u{FF83}\u{FDD0}\u{FF8A}\u{FDD1}");
        assert_eq!(shown.width(), 4);
        // A stand-in already in the text is never taken for a mark.
        assert_eq!(screen_text("a\u{FDD0}\u{FDD1}"), "a\u{FFFD}\u{FFFD}");
        // In NFC too.
        assert_eq!(screen_text("\u{1100}\u{1161}"), "\u{AC00}");
        assert_eq!(screen_text("abc"), "abc");
    }

    #[test]
    fn compose_cells_joins_each_mark_to_its_letter() {
        use ratatui::widgets::Widget;

        let area = Rect::new(0, 0, 8, 1);
        let mut buffer = Buffer::empty(area);
        // "|ﾃﾞｽﾞﾞ|": the marks laid out in their own columns.
        Paragraph::new(screen_text("|\u{FF83}\u{FF9E}\u{FF7D}\u{FF9E}\u{FF9F}|"))
            .render(area, &mut buffer);
        compose_cells(&mut buffer);
        assert_eq!(
            row_symbols(&buffer, 0),
            [
                "|",
                "\u{FF83}\u{FF9E}",
                "~",
                "\u{FF7D}\u{FF9E}\u{FF9F}",
                "~",
                "~",
                "|",
                " "
            ]
        );
        // The border after it keeps its column, laid out as the terminal draws it.
        assert_eq!(layout_width(buffer[(1, 0)].symbol()), 2);
        assert_eq!(layout_width(buffer[(3, 0)].symbol()), 3);
        assert!(has_sound_mark(buffer[(3, 0)].symbol()));
    }

    #[test]
    fn compose_cells_shows_a_mark_without_its_letter_as_a_space() {
        use ratatui::widgets::{Block, Borders, Widget, Wrap};

        // At the start of a row, after a border, a space and a wide character.
        let area = Rect::new(0, 0, 8, 1);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(screen_text("\u{FF9E}|\u{FF9E} \u{FF9E}\u{AC00}\u{FF9E}"))
            .render(area, &mut buffer);
        compose_cells(&mut buffer);
        assert_eq!(
            row_symbols(&buffer, 0),
            [" ", "|", " ", " ", " ", "\u{AC00}", " ", " "]
        );
        assert!(!buffer.content.iter().any(|c| c.skip));

        // ratatui breaking a word between the letter and its mark: the border stays.
        let area = Rect::new(0, 0, 7, 4);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(screen_text("/abc\u{FF83}\u{FF9E}\u{FF7D}\u{FF84}"))
            .block(Block::default().borders(Borders::ALL))
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);
        compose_cells(&mut buffer);
        assert_eq!(row_symbols(&buffer, 1).concat(), "│/abc\u{FF83}│");
        assert_eq!(row_symbols(&buffer, 2).concat(), "│ \u{FF7D}\u{FF84}  │");
    }

    #[test]
    fn compose_cells_joins_marks_in_tables_and_lists() {
        use ratatui::widgets::{Cell, List, ListItem, Row, Table, Widget};

        let name = screen_text("\u{FF83}\u{FF9E}\u{FF7D}\u{FF84}|");
        let area = Rect::new(0, 0, 10, 2);
        let mut buffer = Buffer::empty(area);
        Widget::render(
            Table::new(
                [Row::new([Cell::from(name.as_str())])],
                [ratatui::layout::Constraint::Length(10)],
            ),
            Rect::new(0, 0, 10, 1),
            &mut buffer,
        );
        Widget::render(
            List::new([ListItem::new(name.as_str())]),
            Rect::new(0, 1, 10, 1),
            &mut buffer,
        );
        compose_cells(&mut buffer);
        for y in 0..2 {
            assert_eq!(
                row_symbols(&buffer, y)[..5],
                ["\u{FF83}\u{FF9E}", "~", "\u{FF7D}", "\u{FF84}", "|"]
            );
        }
    }

    #[test]
    fn helpers_keep_a_mark_with_its_letter() {
        // "ﾃﾞ" is two columns: never cut or broken between the letter and its mark.
        let te = "\u{FF83}\u{FF9E}";
        assert_eq!(truncate_end(&format!("a{te}"), 2), "a");
        assert_eq!(truncate_end(&format!("a{te}"), 3), "a\u{FF83}\u{FDD0}");
        assert_eq!(ellipsize_end(&format!("a{te}b"), 3), "a…");
        assert_eq!(truncate_start(&format!("{te}ab"), 3), "…ab");
        assert_eq!(truncate_start(&format!("{te}ab"), 5), "\u{FF83}\u{FDD0}ab");
        assert_eq!(wrap_text(&format!("ab{te}"), 3), ["ab", "\u{FF83}\u{FDD0}"]);
        // Alone on its line, the letter stays where it is.
        assert_eq!(wrap_text(te, 1), ["\u{FF83}", "\u{FDD0}"]);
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
