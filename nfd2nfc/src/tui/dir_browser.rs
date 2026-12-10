use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{ListState, Paragraph, Wrap};

use nfd2nfc_core::constants::HOME_DIR;
use nfd2nfc_core::file_stamp::FileStamp;
use nfd2nfc_core::normalizer::NormalizationTarget;

use crate::tui::component::{next_index, prev_index};
use crate::tui::text_util;
use crate::tui::tick_timer::TickTimer;

const AUTO_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
/// The folder is read again at least this often, even if it looks unchanged: some
/// file systems keep coarse modification times (exFAT) or cache them (SMB).
const FULL_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
pub enum UnicodeForm {
    NFC,
    NFD,
    /// Nothing to convert either way (ASCII, CJK ideographs, emoji, characters a
    /// conversion leaves alone such as CJK compatibility ideographs, …), or not UTF-8.
    Invariant,
    Mixed,
}

impl UnicodeForm {
    pub fn as_str(&self) -> &'static str {
        match self {
            UnicodeForm::NFC => "NFC",
            UnicodeForm::NFD => "NFD",
            UnicodeForm::Invariant => "",
            UnicodeForm::Mixed => "Mixed",
        }
    }

    pub fn color(&self) -> Color {
        match self {
            UnicodeForm::NFC => Color::Green,
            UnicodeForm::NFD => Color::Yellow,
            UnicodeForm::Invariant => Color::White,
            UnicodeForm::Mixed => Color::Magenta,
        }
    }
}

/// Classification of the selected entry (used for bottom menu display and key behavior)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    /// ../
    Parent,
    /// Folder whose name changes in NFC or NFD (an NFD, NFC or mixed name)
    DirUnicode,
    /// Folder whose name has nothing to convert (`UnicodeForm::Invariant`)
    DirInvariant,
    /// File whose name changes in NFC or NFD: the action follows the name
    FileUnicode,
    /// File whose name has nothing to convert (`UnicodeForm::Invariant`)
    FileInvariant,
    /// No selection
    None,
}

impl SelectionKind {
    pub fn is_dir(&self) -> bool {
        matches!(self, Self::DirUnicode | Self::DirInvariant)
    }

    pub fn is_inactive(&self) -> bool {
        matches!(self, Self::Parent | Self::FileInvariant | Self::None)
    }
}

#[derive(Debug, Clone)]
pub struct BrowserEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_parent: bool,
    pub form: UnicodeForm,
}

pub struct DirBrowser {
    pub current_dir: PathBuf,
    pub entries: Vec<BrowserEntry>,
    pub list_state: ListState,
    pub show_hidden: bool,
    /// Why the folder could not be read at the last refresh.
    pub read_error: Option<String>,
    /// List folders only (the Add Path browser).
    dirs_only: bool,
    /// Where the list items were drawn in the last render, for mouse hit tests.
    pub list_rows: Rect,
    /// The entry the last single click selected (see `open_clicked`).
    clicked: Option<PathBuf>,
    auto_refresh_timer: TickTimer,
    /// The folder's stamp when it was last read, and when that was. The stamp
    /// moves on a permission change too, which can make the folder readable.
    read_stamp: Option<FileStamp>,
    read_at: Instant,
}

impl std::fmt::Debug for DirBrowser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirBrowser")
            .field("current_dir", &self.current_dir)
            .field("entries_count", &self.entries.len())
            .field("show_hidden", &self.show_hidden)
            .finish()
    }
}

impl DirBrowser {
    pub fn new() -> Self {
        Self::with_dirs_only(false)
    }

    /// A browser that lists folders only.
    pub fn folders() -> Self {
        Self::with_dirs_only(true)
    }

    fn with_dirs_only(dirs_only: bool) -> Self {
        let mut browser = Self {
            current_dir: HOME_DIR.clone(),
            entries: Vec::new(),
            list_state: ListState::default(),
            show_hidden: false,
            read_error: None,
            dirs_only,
            list_rows: Rect::default(),
            clicked: None,
            auto_refresh_timer: TickTimer::new(AUTO_REFRESH_INTERVAL),
            read_stamp: None,
            read_at: Instant::now(),
        };
        browser.refresh();
        browser
    }

    /// While shown, read the folder again when it changed (one stat every tick
    /// interval rather than reading every entry).
    pub fn tick(&mut self, active: bool) {
        if active && self.auto_refresh_timer.ready() {
            self.refresh_if_changed();
        }
    }

    /// Read the folder again if it changed (or the full refresh is due), whatever
    /// the tick timer says: used when the list is shown again.
    pub fn refresh_if_changed(&mut self) {
        if self.needs_refresh() {
            self.refresh();
        }
    }

    fn needs_refresh(&self) -> bool {
        self.read_at.elapsed() >= FULL_REFRESH_INTERVAL
            || FileStamp::of(&self.current_dir) != self.read_stamp
    }

    pub fn refresh(&mut self) {
        // Sync current_dir with actual disk path, or fallback to ancestor if invalid
        match self.current_dir.canonicalize() {
            Ok(canonical) => {
                self.current_dir = canonical;
            }
            Err(_) => {
                let mut fallback = self.current_dir.clone();
                loop {
                    if let Some(parent) = fallback.parent() {
                        fallback = parent.to_path_buf();
                        if fallback.is_dir() {
                            break;
                        }
                    } else {
                        fallback = HOME_DIR.clone();
                        break;
                    }
                }
                self.current_dir = fallback;
                self.list_state = ListState::default().with_selected(Some(0));
            }
        }

        let prev_selected_name = self
            .selected_entry()
            .map(|e| text_util::display_text(&e.name));

        self.entries.clear();

        // Taken before reading, so that a change during the read is seen next time.
        self.read_stamp = FileStamp::of(&self.current_dir);
        self.read_at = Instant::now();
        match fs::read_dir(&self.current_dir) {
            Ok(entries) => {
                self.read_error = None;
                let show_hidden = self.show_hidden;
                let dirs_only = self.dirs_only;
                let mut items: Vec<BrowserEntry> = entries
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| {
                        // Hidden items first, by the listed name: a leading dot is the
                        // same in every normalization form.
                        if !show_hidden && entry.file_name().as_bytes().first() == Some(&b'.') {
                            return None;
                        }
                        let path = entry.path();
                        // The type from the listing; only a symlink needs a stat (a link
                        // to a folder is shown as a folder).
                        let is_dir = match entry.file_type() {
                            Ok(t) if !t.is_symlink() => t.is_dir(),
                            _ => path.is_dir(),
                        };
                        if dirs_only && !is_dir {
                            return None;
                        }

                        let (name, form) = listed_name(entry.file_name());
                        Some(BrowserEntry {
                            path,
                            name,
                            is_dir,
                            is_parent: false,
                            form,
                        })
                    })
                    .collect();

                // Sort: directories first, then by the name as drawn
                items.sort_by_cached_key(|e| {
                    (!e.is_dir, text_util::display_text(&e.name).to_lowercase())
                });

                self.entries = items;
            }
            Err(e) => self.read_error = Some(e.to_string()),
        }

        // Insert parent entry at index 0
        if let Some(parent) = self.current_dir.parent() {
            self.entries.insert(
                0,
                BrowserEntry {
                    path: parent.to_path_buf(),
                    name: "..".to_string(),
                    is_dir: true,
                    is_parent: true,
                    form: UnicodeForm::Invariant,
                },
            );
        }

        // Restore selection by NFC-normalized filename, or clamp index as fallback
        if self.entries.is_empty() {
            self.list_state.select(None);
        } else if let Some(prev_name) = &prev_selected_name {
            if let Some(new_idx) = self
                .entries
                .iter()
                .position(|e| text_util::display_text(&e.name) == *prev_name)
            {
                self.list_state.select(Some(new_idx));
            } else if let Some(idx) = self.list_state.selected() {
                self.list_state
                    .select(Some(idx.min(self.entries.len() - 1)));
            }
        } else if self.list_state.selected().is_none() {
            self.list_state.select(Some(0));
        }
    }

    pub fn selected_entry(&self) -> Option<&BrowserEntry> {
        self.list_state
            .selected()
            .and_then(|idx| self.entries.get(idx))
    }

    pub fn selection_kind(&self) -> SelectionKind {
        match self.selected_entry() {
            None => SelectionKind::None,
            Some(e) if e.is_parent => SelectionKind::Parent,
            Some(e) if e.is_dir => match e.form {
                UnicodeForm::Invariant => SelectionKind::DirInvariant,
                _ => SelectionKind::DirUnicode,
            },
            Some(e) => match e.form {
                UnicodeForm::Invariant => SelectionKind::FileInvariant,
                _ => SelectionKind::FileUnicode,
            },
        }
    }

    pub fn select_next(&mut self) {
        if let Some(i) = next_index(self.list_state.selected(), self.entries.len()) {
            self.list_state.select(Some(i));
        }
    }

    pub fn select_previous(&mut self) {
        if let Some(i) = prev_index(self.list_state.selected(), self.entries.len()) {
            self.list_state.select(Some(i));
        }
    }

    pub fn try_enter_selected(&mut self) {
        let path = self
            .selected_entry()
            .filter(|e| e.is_dir && !e.is_parent)
            .map(|e| e.path.clone());
        if let Some(path) = path {
            self.enter_directory(&path);
        }
    }

    pub fn enter_directory(&mut self, path: &std::path::Path) {
        if path.is_dir() {
            self.current_dir = path.to_path_buf();
            self.list_state = ListState::default().with_selected(Some(0));
            self.refresh();
        }
    }

    pub fn go_parent(&mut self) {
        if let Some(parent) = self.current_dir.parent() {
            let old_dir = self.current_dir.clone();
            self.current_dir = parent.to_path_buf();
            *self.list_state.offset_mut() = 0;
            self.refresh();

            // Try to select the directory we came from
            if let Some(idx) = self.entries.iter().position(|e| e.path == old_dir) {
                self.list_state.select(Some(idx));
            }
        }
    }

    /// The entry drawn at `pos` in the last render.
    pub fn clicked_index(&self, pos: Position) -> Option<usize> {
        text_util::clicked_list_index(
            pos,
            self.list_rows,
            self.list_state.offset(),
            self.entries.len(),
        )
    }

    /// Select the entry drawn at `pos`, and remember it for a double-click.
    pub fn click(&mut self, pos: Position) {
        self.clicked = None;
        if let Some(idx) = self.clicked_index(pos) {
            self.list_state.select(Some(idx));
            self.clicked = self.entries.get(idx).map(|e| e.path.clone());
        }
    }

    /// Open the entry the last single click selected, if it is still selected (a
    /// double-click is two clicks at the same place; the list may have moved under
    /// the pointer since, as the path box grows with a long path).
    pub fn open_clicked(&mut self) {
        let Some(clicked) = self.clicked.take() else {
            return;
        };
        let Some(entry) = self.selected_entry().filter(|e| e.path == clicked) else {
            return;
        };
        if entry.is_parent {
            self.go_parent();
        } else if entry.is_dir {
            let path = entry.path.clone();
            self.enter_directory(&path);
        }
    }

    /// Under the listed rows (only ".." is listed then): why the folder cannot be
    /// read. Call after drawing the list (it uses `list_rows`).
    pub fn render_read_error(&self, f: &mut Frame) {
        let Some(error) = &self.read_error else {
            return;
        };
        let rows = self.list_rows;
        let listed = self.entries.len().saturating_sub(self.list_state.offset());
        let used = u16::try_from(listed).unwrap_or(u16::MAX).min(rows.height);
        let area = Rect {
            y: rows.y.saturating_add(used),
            height: rows.height - used,
            ..rows
        };
        if area.is_empty() {
            return;
        }
        f.render_widget(
            Paragraph::new(text_util::screen_text(&format!(
                "Cannot read this folder: {error}"
            )))
            .style(Style::default().fg(Color::Red))
            .wrap(Wrap { trim: true }),
            area,
        );
    }

    /// Nothing is drawn yet (a modal just opened): no hits until the next render.
    pub fn reset_hits(&mut self) {
        self.list_rows = Rect::default();
        self.clicked = None;
    }

    pub fn toggle_hidden(&mut self) {
        // The selection is kept by `refresh`.
        self.show_hidden = !self.show_hidden;
        self.refresh();
    }
}

/// The name as listed (readdir gives the stored bytes; no lookup per entry) and its
/// form. A name that is not UTF-8 is shown lossily and has nothing to convert.
fn listed_name(name: std::ffi::OsString) -> (String, UnicodeForm) {
    match name.into_string() {
        Ok(name) => {
            let form = detect_unicode_form(&name);
            (name, form)
        }
        Err(raw) => (raw.to_string_lossy().into_owned(), UnicodeForm::Invariant),
    }
}

pub fn detect_unicode_form(name: &str) -> UnicodeForm {
    let is_ascii = name.is_ascii();
    if is_ascii {
        return UnicodeForm::Invariant;
    }

    // As the conversion judges it: characters that normalization changes on their
    // own (CJK compatibility ideographs, …) are left out, so a name with only those
    // is Invariant.
    let nfc = !NormalizationTarget::NFC.needs_conversion(name);
    let nfd = !NormalizationTarget::NFD.needs_conversion(name);

    match (nfc, nfd) {
        (true, false) => UnicodeForm::NFC,
        (false, true) => UnicodeForm::NFD,
        // The same in both forms (CJK ideographs, emoji, …): nothing to convert.
        (true, true) => UnicodeForm::Invariant,
        (false, false) => UnicodeForm::Mixed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_why_a_folder_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::create_dir(locked.join("inside")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&locked).is_ok();
        let mut browser = DirBrowser::new();
        if !readable {
            // Not as root, who can read it anyway.
            browser.enter_directory(&locked);
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return;
        }
        assert!(browser.read_error.is_some());
        let names: Vec<_> = browser.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, [".."]);
        assert_eq!(browser.current_dir, locked.canonicalize().unwrap());
        // Readable again by a permission change alone: noticed, and no error.
        assert!(browser.needs_refresh());
        browser.refresh_if_changed();
        assert_eq!(browser.read_error, None);
        let names: Vec<_> = browser.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["..", "inside"]);
    }

    #[test]
    fn a_name_that_is_not_utf8_has_nothing_to_convert() {
        use std::os::unix::ffi::OsStringExt;
        // "가" in NFD, then a byte that is not UTF-8.
        let raw = std::ffi::OsString::from_vec(b"\xE1\x84\x80\xE1\x85\xA1\xFF".to_vec());
        assert_eq!(
            listed_name(raw),
            (
                "\u{1100}\u{1161}\u{FFFD}".to_string(),
                UnicodeForm::Invariant
            )
        );
        assert_eq!(listed_name("\u{1100}\u{1161}".into()).1, UnicodeForm::NFD);
    }

    /// Characters that normalization changes on their own (U+FA19, a CJK
    /// compatibility ideograph; U+212B, the Angstrom sign) are left out of the form.
    #[test]
    fn compatibility_ideographs_are_left_out_of_the_form() {
        assert_eq!(
            detect_unicode_form("\u{FA19}\u{793E}"),
            UnicodeForm::Invariant
        );
        assert_eq!(detect_unicode_form("\u{212B}"), UnicodeForm::Invariant);
        // "한": decomposed, composed, and both.
        let (nfd, nfc) = ("\u{1112}\u{1161}\u{11AB}", "\u{D55C}");
        assert_eq!(
            detect_unicode_form(&format!("{nfd}\u{FA19}")),
            UnicodeForm::NFD
        );
        assert_eq!(
            detect_unicode_form(&format!("{nfc}\u{FA19}")),
            UnicodeForm::NFC
        );
        assert_eq!(
            detect_unicode_form(&format!("{nfc}{nfd}\u{FA19}")),
            UnicodeForm::Mixed
        );
    }

    /// A symbol with a decomposition (U+2260, "=" + U+0338 as Finder stores it)
    /// has a form, so the decomposed name shows as one to convert.
    #[test]
    fn decomposable_symbols_have_a_form() {
        assert_eq!(detect_unicode_form("\u{2260}"), UnicodeForm::NFC);
        assert_eq!(detect_unicode_form("=\u{0338}"), UnicodeForm::NFD);
    }

    #[test]
    fn folder_browser_never_selects_a_file() {
        let dir = tempfile::tempdir().unwrap();
        for name in [".git", ".github", "src"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        for name in ["Cargo.toml", "README.md"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let mut browser = DirBrowser::folders();
        browser.enter_directory(dir.path());
        assert!(browser.entries.iter().all(|e| e.is_dir));

        // Select a hidden folder, then hide hidden items: the selection is clamped
        // onto another folder, never onto a file.
        browser.toggle_hidden();
        let hidden = browser.entries.iter().position(|e| e.name == ".github");
        browser.list_state.select(hidden);
        browser.toggle_hidden();
        let names: Vec<_> = browser.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["..", "src"]);
        assert_eq!(
            browser.selected_entry().map(|e| e.name.as_str()),
            Some("src")
        );
        // A visible selection stays when hidden items come and go.
        browser.toggle_hidden();
        browser.toggle_hidden();
        assert_eq!(
            browser.selected_entry().map(|e| e.name.as_str()),
            Some("src")
        );
    }

    #[test]
    fn lists_links_to_folders_as_folders_and_folders_first() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("b")).unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("A.txt"), "").unwrap();
        fs::write(dir.path().join(".hidden"), "").unwrap();
        std::os::unix::fs::symlink(dir.path().join("a"), dir.path().join("link")).unwrap();
        let mut browser = DirBrowser::new();
        browser.enter_directory(dir.path());
        let names: Vec<_> = browser.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["..", "a", "b", "link", "A.txt"]);
        assert!(browser.entries[3].is_dir);
        assert!(!browser.entries[4].is_dir);
    }

    #[test]
    fn open_clicked_follows_the_first_click() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut browser = DirBrowser::new();
        browser.enter_directory(dir.path());
        browser.list_rows = Rect::new(0, 0, 20, 5);
        // Row 0 is "..", row 1 "a".
        browser.click(Position { x: 1, y: 1 });
        // The list moved down a line under the pointer.
        browser.list_rows.y = 1;
        browser.open_clicked();
        assert!(
            browser.current_dir.ends_with("a"),
            "{:?}",
            browser.current_dir
        );
        // Used up: a second one does nothing.
        let here = browser.current_dir.clone();
        browser.open_clicked();
        assert_eq!(browser.current_dir, here);
    }

    #[test]
    fn reads_the_folder_again_only_when_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let mut browser = DirBrowser::new();
        browser.enter_directory(dir.path());
        assert!(!browser.needs_refresh());
        fs::write(dir.path().join("new.txt"), "").unwrap();
        assert!(browser.needs_refresh());
        browser.refresh();
        assert!(!browser.needs_refresh());
        assert!(browser.entries.iter().any(|e| e.name == "new.txt"));
    }

    #[test]
    fn names_sort_as_drawn() {
        let dir = tempfile::tempdir().unwrap();
        // NFC "가", NFD "다", NFC "나".
        for name in ["\u{AC00}", "\u{1103}\u{1161}", "\u{B098}"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut browser = DirBrowser::new();
        browser.enter_directory(dir.path());
        let names: Vec<String> = browser
            .entries
            .iter()
            .filter(|e| !e.is_parent)
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, ["\u{AC00}", "\u{B098}", "\u{1103}\u{1161}"]);
    }
}
