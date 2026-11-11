use std::path::PathBuf;
use std::time::Duration;

use ratatui::widgets::TableState;

use nfd2nfc_core::config::{Config, PathAction, PathEntry, load_config};
use nfd2nfc_core::constants::CONFIG_PATH;
use nfd2nfc_core::protect::ProtectPattern;

use crate::tui::component::{SharedState, next_index, prev_index};
use crate::tui::tabs::Tab;
use crate::tui::tabs::config::modal::state::AddModalState;
use crate::tui::tabs::config::pattern_modal::state::PatternModalState;
use crate::tui::tick_timer::TickTimer;

const STATUS_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const CONFIG_RELOAD_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigView {
    Paths,
    Protect,
}

/// Selected items remembered by their raw text, so selection survives re-sorting.
struct Selection {
    path: Option<String>,
    pattern: Option<String>,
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
    /// Y range (start, end) of the table data rows from the last render, for mouse hit tests.
    pub table_rows_y: (u16, u16),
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
            table_rows_y: (0, 0),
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

    pub fn has_changes(&self) -> bool {
        self.paths_changed || self.protect_changed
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

    fn selection(&self) -> Selection {
        Selection {
            path: self
                .table_state
                .selected()
                .and_then(|i| self.config.paths.get(i))
                .map(|e| e.raw.clone()),
            pattern: self
                .protect_table_state
                .selected()
                .and_then(|i| self.config.protect.get(i))
                .map(|p| p.raw.clone()),
        }
    }

    fn restore_selection(&mut self, sel: Selection) {
        let path_idx = sel
            .path
            .and_then(|raw| self.config.paths.iter().position(|e| e.raw == raw));
        Self::reselect(&mut self.table_state, path_idx, self.config.paths.len());
        let pattern_idx = sel
            .pattern
            .and_then(|raw| self.config.protect.iter().position(|p| p.raw == raw));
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
        sel.path = Some(raw);
        self.mark_paths_changed(sel);
        Ok(())
    }

    // --- protect patterns ---

    pub fn add_pattern(&mut self, raw: &str) {
        self.config.protect.push(ProtectPattern::new(raw));
        let mut sel = self.selection();
        sel.pattern = Some(raw.trim().to_string());
        self.mark_protect_changed(sel);
    }

    pub fn edit_pattern(&mut self, idx: usize, raw: &str) {
        if idx < self.config.protect.len() {
            self.config.protect[idx] = ProtectPattern::new(raw);
            let mut sel = self.selection();
            sel.pattern = Some(raw.trim().to_string());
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

    /// Replace the config with the file contents, keeping the view, selection and modals.
    pub fn reload(&mut self) {
        let sel = self.selection();
        let (config, _) = load_config();
        self.config = config;
        self.paths_changed = false;
        self.protect_changed = false;
        self.restore_selection(sel);
    }

    pub fn poll(&mut self, shared: &SharedState) {
        if shared.current_tab == Tab::Config {
            self.modal.tick();
            if !self.any_modal_open() {
                if self.status_refresh_timer.ready() {
                    let sel = self.selection();
                    self.refresh_keep_selection(sel);
                }
                if !self.has_changes() && self.config_reload_timer.ready() {
                    self.reload();
                }
            }
        }
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.config
            .save_to_file(&CONFIG_PATH)
            .map_err(|e| format!("Failed to save config: {}", e))?;
        self.paths_changed = false;
        self.protect_changed = false;
        Ok(())
    }
}
