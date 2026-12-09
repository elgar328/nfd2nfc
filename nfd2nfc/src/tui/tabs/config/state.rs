use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::layout::Rect;
use ratatui::widgets::TableState;

use nfd2nfc_core::config::{Config, ConfigError, PathAction, PathEntry, load_config_from};
use nfd2nfc_core::constants::CONFIG_PATH;
use nfd2nfc_core::file_stamp::FileStamp;
use nfd2nfc_core::protect::ProtectPattern;

use crate::tui::component::{SharedState, next_index, prev_index};
use crate::tui::tabs::Tab;
use crate::tui::tabs::config::modal::state::AddModalState;
use crate::tui::tabs::config::pattern_modal::state::PatternModalState;
use crate::tui::tick_timer::TickTimer;

/// Statuses only change when folders appear or vanish (edits refresh them at once).
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const CONFIG_RELOAD_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigView {
    Paths,
    Protect,
}

impl ConfigView {
    pub fn label(self) -> &'static str {
        match self {
            ConfigView::Paths => "Watch paths",
            ConfigView::Protect => "Protect patterns",
        }
    }
}

/// An item remembered by its raw text and which of the items with that text it is
/// (a hand-edited file can hold the same text twice). Both lists are sorted stably
/// by keys made from the text alone, so this finds the same item after re-sorting
/// or a reload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemKey {
    raw: String,
    nth: usize,
}

impl ItemKey {
    /// The key of item `idx` among `raws`.
    fn at<'a>(raws: impl Iterator<Item = &'a str> + Clone, idx: usize) -> Option<Self> {
        let raw = raws.clone().nth(idx)?;
        let nth = raws.take(idx).filter(|r| *r == raw).count();
        Some(Self {
            raw: raw.to_string(),
            nth,
        })
    }

    /// The item's index among `raws`; the last one with the text if there are fewer
    /// now (one was deleted).
    fn find<'a>(&self, raws: impl Iterator<Item = &'a str>) -> Option<usize> {
        let matches: Vec<usize> = raws
            .enumerate()
            .filter(|(_, r)| *r == self.raw)
            .map(|(i, _)| i)
            .collect();
        matches.get(self.nth).or(matches.last()).copied()
    }
}

/// Selected items, so selection survives re-sorting.
struct Selection {
    path: Option<ItemKey>,
    pattern: Option<ItemKey>,
}

#[derive(Debug)]
pub struct ConfigState {
    pub config: Config,
    pub view: ConfigView,
    pub table_state: TableState,
    pub protect_table_state: TableState,
    pub modal: AddModalState,
    pub pattern_modal: PatternModalState,
    pub paths_changed: bool,
    pub protect_changed: bool,
    /// Where the table data rows were drawn in the last render, for mouse hit tests.
    pub table_rows: Rect,
    /// The pattern the last single click selected. A double-click edits this one:
    /// the table may have scrolled under the pointer since (the description box
    /// grows with the selection).
    pub clicked_pattern: Option<ItemKey>,
    /// The file's stamp when the lists were last reloaded from it (`Some(None)`:
    /// there was no file), or `None` when not known (not loaded from the file, or
    /// written or read since by a save or cancel): the next check reloads them.
    reload_stamp: Option<Option<FileStamp>>,
    status_refresh_timer: TickTimer,
    config_reload_timer: TickTimer,
}

impl ConfigState {
    pub fn from_config(config: Config) -> Self {
        let mut state = Self {
            config,
            view: ConfigView::Paths,
            table_state: TableState::default(),
            protect_table_state: TableState::default(),
            modal: AddModalState::new(),
            pattern_modal: PatternModalState::default(),
            paths_changed: false,
            protect_changed: false,
            table_rows: Rect::default(),
            clicked_pattern: None,
            reload_stamp: None,
            status_refresh_timer: TickTimer::new(STATUS_REFRESH_INTERVAL),
            config_reload_timer: TickTimer::new(CONFIG_RELOAD_INTERVAL),
        };
        if !state.config.paths.is_empty() {
            state.table_state.select(Some(0));
        }
        if !state.config.protect.is_empty() {
            state.protect_table_state.select(Some(0));
        }
        state
    }

    /// Load the config file at `path`, with the load error if it cannot be read.
    /// The file's stamp is kept, so that a later change is told from it, a removed
    /// file included (read then as the defaults, as everywhere else).
    pub fn load_from(path: &Path) -> (Self, Option<ConfigError>) {
        // Taken before reading, as in `reload_unchanged_at`.
        let stamp = FileStamp::of(path);
        let (config, err) = load_config_from(path);
        let mut state = Self::from_config(config);
        state.reload_stamp = Some(stamp);
        (state, err)
    }

    /// Whether the list shown in the current view has unsaved changes.
    pub fn current_changed(&self) -> bool {
        match self.view {
            ConfigView::Paths => self.paths_changed,
            ConfigView::Protect => self.protect_changed,
        }
    }

    /// Mark both lists as unsaved after the config file failed to load.
    pub fn mark_load_error(&mut self) {
        self.paths_changed = true;
        self.protect_changed = true;
    }

    /// Whether a text field currently has keyboard focus.
    pub fn text_input_active(&self) -> bool {
        self.pattern_modal.show
    }

    pub fn any_modal_open(&self) -> bool {
        self.modal.show || self.pattern_modal.show
    }

    pub fn switch_view(&mut self, view: ConfigView) {
        self.view = view;
    }

    /// Number of rows in the current view.
    pub fn current_len(&self) -> usize {
        match self.view {
            ConfigView::Paths => self.config.paths.len(),
            ConfigView::Protect => self.config.protect.len(),
        }
    }

    pub fn current_table_state(&mut self) -> &mut TableState {
        match self.view {
            ConfigView::Paths => &mut self.table_state,
            ConfigView::Protect => &mut self.protect_table_state,
        }
    }

    pub fn select_next(&mut self) {
        let len = self.current_len();
        let ts = self.current_table_state();
        if let Some(i) = next_index(ts.selected(), len) {
            ts.select(Some(i));
        }
    }

    pub fn select_previous(&mut self) {
        let len = self.current_len();
        let ts = self.current_table_state();
        if let Some(i) = prev_index(ts.selected(), len) {
            ts.select(Some(i));
        }
    }

    // --- selection preservation ---

    fn path_raws(&self) -> impl Iterator<Item = &str> + Clone {
        self.config.paths.iter().map(|e| e.raw.as_str())
    }

    fn pattern_raws(&self) -> impl Iterator<Item = &str> + Clone {
        self.config.protect.iter().map(|p| p.raw.as_str())
    }

    /// The key of pattern `idx`.
    pub fn pattern_key(&self, idx: usize) -> Option<ItemKey> {
        ItemKey::at(self.pattern_raws(), idx)
    }

    /// The index of the pattern with this key.
    pub fn pattern_index(&self, key: &ItemKey) -> Option<usize> {
        key.find(self.pattern_raws())
    }

    fn selection(&self) -> Selection {
        Selection {
            path: self
                .table_state
                .selected()
                .and_then(|i| ItemKey::at(self.path_raws(), i)),
            pattern: self
                .protect_table_state
                .selected()
                .and_then(|i| self.pattern_key(i)),
        }
    }

    fn restore_selection(&mut self, sel: Selection) {
        let path_idx = sel.path.and_then(|k| k.find(self.path_raws()));
        Self::reselect(&mut self.table_state, path_idx, self.config.paths.len());
        let pattern_idx = sel.pattern.and_then(|k| self.pattern_index(&k));
        Self::reselect(
            &mut self.protect_table_state,
            pattern_idx,
            self.config.protect.len(),
        );
    }

    /// Select `found`, or clamp the previous selection into range.
    fn reselect(ts: &mut TableState, found: Option<usize>, len: usize) {
        if len == 0 {
            ts.select(None);
        } else if let Some(i) = found {
            ts.select(Some(i));
        } else {
            let i = ts.selected().unwrap_or(0).min(len - 1);
            ts.select(Some(i));
        }
    }

    /// Re-sort and recompute statuses, keeping the selection on the same items.
    fn refresh_keep_selection(&mut self, sel: Selection) {
        self.config.refresh_statuses();
        self.restore_selection(sel);
    }

    fn mark_paths_changed(&mut self, sel: Selection) {
        self.paths_changed = true;
        self.refresh_keep_selection(sel);
    }

    fn mark_protect_changed(&mut self, sel: Selection) {
        self.protect_changed = true;
        self.refresh_keep_selection(sel);
    }

    // --- watch paths ---

    pub fn cycle_action(&mut self) {
        if let Some(i) = self.table_state.selected()
            && i < self.config.paths.len()
        {
            self.config.paths[i].action = self.config.paths[i].action.cycle();
            let sel = self.selection();
            self.mark_paths_changed(sel);
        }
    }

    pub fn add_path(&mut self, path: PathBuf, action: PathAction) -> Result<(), String> {
        let raw = path.to_string_lossy().to_string();
        if let Some(i) = self.config.find_path(&raw) {
            return Err(format!("Path already in the list (#{})", i + 1));
        }
        self.config.paths.push(PathEntry::new(path, action));
        let mut sel = self.selection();
        sel.path = ItemKey::at(self.path_raws(), self.config.paths.len() - 1);
        self.mark_paths_changed(sel);
        Ok(())
    }

    // --- protect patterns ---

    pub fn add_pattern(&mut self, raw: &str) {
        self.config.protect.push(ProtectPattern::new(raw));
        let mut sel = self.selection();
        sel.pattern = self.pattern_key(self.config.protect.len() - 1);
        self.mark_protect_changed(sel);
    }

    pub fn edit_pattern(&mut self, idx: usize, raw: &str) {
        if idx < self.config.protect.len() {
            self.config.protect[idx] = ProtectPattern::new(raw);
            let mut sel = self.selection();
            sel.pattern = self.pattern_key(idx);
            self.mark_protect_changed(sel);
        }
    }

    pub fn restore_default_patterns(&mut self) {
        self.config.reset_protect_patterns();
        self.protect_table_state.select(None);
        let sel = self.selection();
        self.mark_protect_changed(sel);
    }

    /// Open the pattern editor for the selected pattern.
    pub fn edit_selected_pattern(&mut self) {
        if let Some(i) = self.protect_table_state.selected()
            && let Some(p) = self.config.protect.get(i)
        {
            self.pattern_modal.open_edit(i, &p.raw);
        }
    }

    // --- shared ---

    pub fn delete_selected(&mut self) {
        let sel = self.selection();
        match self.view {
            ConfigView::Paths => {
                if let Some(i) = self.table_state.selected()
                    && i < self.config.paths.len()
                {
                    self.config.paths.remove(i);
                    self.mark_paths_changed(sel);
                }
            }
            ConfigView::Protect => {
                if let Some(i) = self.protect_table_state.selected()
                    && i < self.config.protect.len()
                {
                    self.config.protect.remove(i);
                    self.mark_protect_changed(sel);
                }
            }
        }
    }

    /// Replace the selected lists with those from `file`, keeping the view, selection and modals.
    fn replace_lists(&mut self, file: Config, paths: bool, protect: bool) {
        let sel = self.selection();
        if paths {
            self.config.paths = file.paths;
            self.paths_changed = false;
        }
        if protect {
            self.config.protect = file.protect;
            self.protect_changed = false;
        }
        self.refresh_keep_selection(sel);
    }

    /// Discard unsaved changes in the current view only.
    pub fn cancel_current_view(&mut self) -> Result<(), String> {
        self.cancel_current_view_at(&CONFIG_PATH)
    }

    /// Nothing changes if the file cannot be read: what it holds is unknown, so the
    /// list stays unsaved.
    fn cancel_current_view_at(&mut self, path: &Path) -> Result<(), String> {
        let (file, err) = load_config_from(path);
        if let Some(e) = err {
            return Err(e.user_message().to_string());
        }
        let view = self.view;
        self.replace_lists(file, view == ConfigView::Paths, view == ConfigView::Protect);
        // The file was read without its stamp: check it again next time.
        self.reload_stamp = None;
        Ok(())
    }

    /// Pick up external edits to the file for lists without unsaved changes, if the
    /// file changed since the last time. Returns whether the lists were reloaded.
    fn reload_unchanged_at(&mut self, path: &Path) -> bool {
        if self.paths_changed && self.protect_changed {
            return false;
        }
        // Taken before reading, so that a change during the read is seen next time.
        // A file that cannot be read is tried again only once it changes.
        let stamp = FileStamp::of(path);
        if self.reload_stamp == Some(stamp) {
            return false;
        }
        self.reload_stamp = Some(stamp);
        let (file, err) = load_config_from(path);
        if err.is_some() {
            return false;
        }
        self.replace_lists(file, !self.paths_changed, !self.protect_changed);
        true
    }

    /// The tab is shown (called on the switch, not a tick): catch up with the file
    /// before any key on the tab is handled, so that an edit there does not start from
    /// a list the file no longer holds.
    pub fn shown(&mut self) {
        self.shown_at(&CONFIG_PATH);
    }

    /// As `poll` does when its timers are due. A modal cannot be open here (it takes
    /// every key and click), but its list would not be replaced under it either.
    fn shown_at(&mut self, path: &Path) {
        if !self.any_modal_open() && !self.reload_unchanged_at(path) {
            let sel = self.selection();
            self.refresh_keep_selection(sel);
        }
    }

    pub fn poll(&mut self, shared: &SharedState) {
        if shared.current_tab == Tab::Config {
            self.modal.tick();
            if !self.any_modal_open() {
                // A reload refreshes the statuses too.
                let reloaded =
                    self.config_reload_timer.ready() && self.reload_unchanged_at(&CONFIG_PATH);
                if self.status_refresh_timer.ready() && !reloaded {
                    let sel = self.selection();
                    self.refresh_keep_selection(sel);
                }
            }
        }
    }

    /// Save the list shown in the current view. The other list keeps its saved
    /// contents in the file and its unsaved edits on screen. If the file cannot
    /// be read, both lists are written. Returns a label for what was saved.
    pub fn save_current_view(&mut self) -> Result<&'static str, String> {
        self.save_current_view_at(&CONFIG_PATH)
    }

    fn save_current_view_at(&mut self, path: &Path) -> Result<&'static str, String> {
        let (mut file, load_err) = load_config_from(path);
        let save_all = load_err.is_some();
        if save_all {
            file = self.config.clone();
        } else {
            match self.view {
                ConfigView::Paths => file.paths = self.config.paths.clone(),
                ConfigView::Protect => file.protect = self.config.protect.clone(),
            }
        }
        file.save_to_file(path)
            .map_err(|e| format!("Failed to save config: {}", e))?;
        if save_all || self.view == ConfigView::Paths {
            self.paths_changed = false;
        }
        if save_all || self.view == ConfigView::Protect {
            self.protect_changed = false;
        }
        // The file is new: check it again next time, even if there was none before
        // and it is removed again by then.
        self.reload_stamp = None;
        Ok(if save_all {
            "Config"
        } else {
            self.view.label()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a config with one watch path and one protect pattern, then load it.
    fn setup() -> (tempfile::TempDir, PathBuf, ConfigState) {
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("watched");
        std::fs::create_dir(&watched).unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "protect_patterns = [\n    \"*.app\",\n]\n\n[[paths]]\npath = \"{}\"\naction = \"watch\"\n",
                watched.display()
            ),
        )
        .unwrap();
        let (state, err) = ConfigState::load_from(&path);
        assert!(err.is_none());
        (dir, path, state)
    }

    fn edit_both(state: &mut ConfigState) {
        state.cycle_action();
        state.add_pattern("*.bundle");
        assert!(state.paths_changed && state.protect_changed);
    }

    /// Showing the tab picks up an entry added to the file elsewhere, before any key
    /// on the tab could edit (and then save) the list without it.
    #[test]
    fn showing_the_tab_reads_the_file() {
        let (_dir, path, _) = setup();
        let mut state = ConfigState::from_config(Config::default());
        assert!(state.config.paths.is_empty());
        state.shown_at(&path);
        assert_eq!(state.config.paths.len(), 1);
        assert!(!state.paths_changed);
    }

    #[test]
    fn save_writes_only_current_view() {
        let (_dir, path, mut state) = setup();
        edit_both(&mut state);

        state.switch_view(ConfigView::Paths);
        assert_eq!(state.save_current_view_at(&path).unwrap(), "Watch paths");

        let (file, _) = load_config_from(&path);
        assert_eq!(file.paths[0].action, PathAction::WatchTopLevel);
        assert_eq!(file.protect.len(), 1, "protect edits must not be saved");
        assert!(!state.paths_changed);
        assert!(state.protect_changed);
        assert!(state.config.protect.iter().any(|p| p.raw == "*.bundle"));
    }

    #[test]
    fn save_writes_both_lists_when_file_is_invalid() {
        let (_dir, path, mut state) = setup();
        edit_both(&mut state);
        std::fs::write(&path, "not valid toml [").unwrap();

        state.switch_view(ConfigView::Paths);
        assert_eq!(state.save_current_view_at(&path).unwrap(), "Config");

        let (file, err) = load_config_from(&path);
        assert!(err.is_none());
        assert_eq!(file.paths[0].action, PathAction::WatchTopLevel);
        assert!(file.protect.iter().any(|p| p.raw == "*.bundle"));
        assert!(!state.paths_changed && !state.protect_changed);
    }

    #[test]
    fn cancel_reverts_only_current_view() {
        let (_dir, path, mut state) = setup();
        edit_both(&mut state);

        state.switch_view(ConfigView::Protect);
        state.cancel_current_view_at(&path).unwrap();

        assert!(!state.protect_changed);
        assert_eq!(state.config.protect.len(), 1);
        assert!(state.paths_changed);
        assert_eq!(state.config.paths[0].action, PathAction::WatchTopLevel);
    }

    #[test]
    fn cancel_keeps_unsaved_lists_when_the_file_cannot_be_read() {
        let (_dir, path, mut state) = setup();
        state.add_pattern("*.bundle");
        std::fs::write(&path, "not valid toml [").unwrap();
        state.mark_load_error();

        state.switch_view(ConfigView::Protect);
        assert!(state.cancel_current_view_at(&path).is_err());
        assert!(state.paths_changed && state.protect_changed);
        assert!(state.config.protect.iter().any(|p| p.raw == "*.bundle"));
        assert_eq!(state.config.paths.len(), 1);
    }

    #[test]
    fn selection_stays_on_a_duplicate_entry() {
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("watched");
        std::fs::create_dir(&watched).unwrap();
        let path = dir.path().join("config.toml");
        let entry = format!(
            "[[paths]]\npath = \"{}\"\naction = \"watch\"\n",
            watched.display()
        );
        std::fs::write(
            &path,
            format!("protect_patterns = [\"*.app\", \"*.app\"]\n\n{entry}\n{entry}"),
        )
        .unwrap();
        let (config, err) = load_config_from(&path);
        assert!(err.is_none());
        let mut state = ConfigState::from_config(config);
        state.table_state.select(Some(1));
        state.protect_table_state.select(Some(1));
        assert!(matches!(
            state.config.paths[1].status,
            nfd2nfc_core::config::PathStatus::Duplicate(0)
        ));

        // The periodic refresh and a reload keep the second ones selected.
        let sel = state.selection();
        state.refresh_keep_selection(sel);
        assert!(state.reload_unchanged_at(&path));
        assert_eq!(state.table_state.selected(), Some(1));
        assert_eq!(state.protect_table_state.selected(), Some(1));

        // Deleting it leaves the first one selected.
        state.delete_selected();
        assert_eq!(state.config.paths.len(), 1);
        assert_eq!(state.table_state.selected(), Some(0));
    }

    #[test]
    fn reloads_only_a_changed_file() {
        let (_dir, path, mut state) = setup();
        assert!(!state.reload_unchanged_at(&path), "unchanged file");
        let (mut file, _) = load_config_from(&path);
        file.paths.clear();
        file.save_to_file(&path).unwrap();
        assert!(state.reload_unchanged_at(&path));
        assert!(state.config.paths.is_empty());
    }

    #[test]
    fn reloads_a_file_made_readable_again() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path, mut state) = setup();
        assert!(!state.reload_unchanged_at(&path), "unchanged file");
        // Unreadable, then readable again by a permission change only.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        state.reload_unchanged_at(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(state.reload_unchanged_at(&path));
    }

    /// A file removed after the start is read as the defaults (as the watcher reads
    /// it), so saving does not bring back what it held; a list being edited stays.
    #[test]
    fn a_removed_file_is_read_as_the_defaults() {
        let (_dir, path, mut state) = setup();
        let mut editing = ConfigState::load_from(&path).0;
        editing.add_pattern("*.bundle");
        std::fs::remove_file(&path).unwrap();

        assert!(state.reload_unchanged_at(&path));
        assert!(state.config.paths.is_empty());
        let defaults: Vec<String> = Config::default()
            .protect
            .iter()
            .map(|p| p.raw.clone())
            .collect();
        let shown: Vec<String> = state.config.protect.iter().map(|p| p.raw.clone()).collect();
        assert_eq!(shown, defaults);
        assert!(!state.paths_changed && !state.protect_changed);

        assert!(editing.reload_unchanged_at(&path));
        assert!(editing.config.paths.is_empty());
        assert!(editing.config.protect.iter().any(|p| p.raw == "*.bundle"));
        assert!(editing.protect_changed);
    }

    /// Started without a file, then saved: removing the file before any check is
    /// still noticed.
    #[test]
    fn a_file_removed_right_after_the_first_save_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let watched = dir.path().join("watched");
        std::fs::create_dir(&watched).unwrap();
        let path = dir.path().join("config.toml");
        let (mut state, err) = ConfigState::load_from(&path);
        assert!(err.is_none());
        state
            .config
            .paths
            .push(PathEntry::new(watched, PathAction::Watch));
        state.paths_changed = true;
        state.save_current_view_at(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        state.shown_at(&path);
        assert!(state.config.paths.is_empty());
        assert!(!state.reload_unchanged_at(&path), "checked once");
    }

    #[test]
    fn reload_keeps_unsaved_list() {
        let (_dir, path, mut state) = setup();
        state.add_pattern("*.bundle");

        // External edit to the file: drop the watch path.
        let (mut file, _) = load_config_from(&path);
        file.paths.clear();
        file.save_to_file(&path).unwrap();

        state.reload_unchanged_at(&path);
        assert!(state.config.paths.is_empty(), "unchanged list is reloaded");
        assert!(state.config.protect.iter().any(|p| p.raw == "*.bundle"));
        assert!(state.protect_changed);
    }
}
