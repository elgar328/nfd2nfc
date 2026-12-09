use crossterm::event::KeyCode;
use ratatui::layout::Position;

use crate::tui::component::{Action, ScrollDirection, SharedState};
use crate::tui::dir_browser::SelectionKind;
use crate::tui::tabs::browser::state::BrowserState;

pub fn handle_key(state: &mut BrowserState, key: KeyCode, _shared: &SharedState) -> Option<Action> {
    // While a conversion runs, no second one starts and the settings are not
    // changed by hand (the running one uses what was set when it started).
    if state.converting.is_some() {
        match key {
            KeyCode::Enter => {
                return Some(Action::ShowToast {
                    message: "A conversion is still running".to_string(),
                    is_error: true,
                });
            }
            KeyCode::Char('t' | 'm' | 'p') => return Some(Action::Consumed),
            _ => {}
        }
    }
    match key {
        KeyCode::Up | KeyCode::Char('k') => {
            state.dir_browser.select_previous();
            None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.dir_browser.select_next();
            None
        }
        KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
            state.dir_browser.go_parent();
            None
        }
        KeyCode::Right | KeyCode::Char('l') => {
            state.dir_browser.try_enter_selected();
            None
        }
        KeyCode::Enter => {
            // Files, and folders in Name only mode, take the action from their name's
            // form (as shown); the folder action setting is left as it is.
            let (action, _) = state.current_action()?;
            match state.start_conversion(action) {
                Ok(()) => None,
                Err(message) => Some(Action::ShowToast {
                    message,
                    is_error: true,
                }),
            }
        }
        KeyCode::Char('t') => {
            if let Some((_, true)) = state.current_action() {
                state.toggle_action();
            }
            None
        }
        KeyCode::Char('m') => {
            let kind = state.dir_browser.selection_kind();
            if kind.is_dir() {
                if kind == SelectionKind::DirInvariant {
                    state.mode = state.mode.cycle_skip_name_only();
                } else {
                    state.cycle_mode();
                }
            }
            None
        }
        KeyCode::Char('p') => {
            state.toggle_protect();
            None
        }
        KeyCode::Char('.') => {
            state.dir_browser.toggle_hidden();
            None
        }
        _ => None,
    }
}

pub fn handle_scroll(state: &mut BrowserState, direction: ScrollDirection) -> Option<Action> {
    match direction {
        ScrollDirection::Up => state.dir_browser.select_previous(),
        ScrollDirection::Down => state.dir_browser.select_next(),
    }
    None
}

pub fn handle_mouse_click(state: &mut BrowserState, x: u16, y: u16) -> Option<Action> {
    state.dir_browser.click(Position { x, y });
    None
}

/// Open the entry the first click selected (a double-click is two clicks at the
/// same place, so the first one was a single click).
pub fn handle_double_click(state: &mut BrowserState, _x: u16, _y: u16) -> Option<Action> {
    state.dir_browser.open_clicked();
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::events::MouseState;
    use crate::tui::component::TabComponent;
    use crate::tui::tabs::Tab;
    use crate::tui::tabs::browser::state::{BrowserAction, BrowserMode};
    use ratatui::{Terminal, backend::TestBackend};

    pub(crate) fn shared() -> SharedState {
        SharedState {
            watcher_running: false,
            watcher_waiting: false,
            watcher_stream_down: false,
            watcher_not_responding: false,
            pending_operation: None,
            current_tab: Tab::Browser,
        }
    }

    pub(crate) fn draw(state: &mut BrowserState, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| state.render(f, f.area(), &shared(), &mut mouse))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// A halfwidth sound mark keeps its column: "ﾃﾞｽﾄ" is laid out as four
    /// columns, like "abcd", and the mark is joined to its letter's cell.
    #[test]
    fn a_halfwidth_sound_mark_keeps_its_column() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["abcd", "\u{FF83}\u{FF9E}\u{FF7D}\u{FF84}"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        let mut mouse = MouseState::default();
        // The frame as drawn (the backend never gets the skipped cells).
        let frame = terminal
            .draw(|f| {
                state.render(f, f.area(), &shared(), &mut mouse);
                crate::tui::text_util::compose_cells(f.buffer_mut());
            })
            .unwrap();
        let buffer = frame.buffer;
        let find = |symbol: &str| {
            (0..buffer.area.height)
                .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
                .find(|&(x, y)| buffer[(x, y)].symbol() == symbol)
                .unwrap_or_else(|| panic!("{symbol:?} not drawn"))
        };
        let (x, y) = find("\u{FF83}\u{FF9E}");
        assert!(buffer[(x + 1, y)].skip);
        assert_eq!(buffer[(x + 2, y)].symbol(), "\u{FF7D}");
        assert_eq!(buffer[(x + 3, y)].symbol(), "\u{FF84}");
        // "abcd" in the same columns, in another row.
        let at =
            |x: u16, y: u16| -> String { (x..x + 4).map(|x| buffer[(x, y)].symbol()).collect() };
        assert!(
            (0..buffer.area.height).any(|y| at(x, y) == "abcd"),
            "\"abcd\" not drawn at column {x}"
        );
    }

    #[test]
    fn clicks_hit_the_drawn_rows() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["alpha", "beta"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(dir.path());
        draw(&mut state, 80, 24);
        let rows = state.dir_browser.list_rows;

        // The box border is not a row.
        handle_mouse_click(&mut state, rows.x - 1, rows.y + 1);
        assert_eq!(state.dir_browser.list_state.selected(), Some(0));
        // Row 0 is "..", row 1 the first folder.
        handle_mouse_click(&mut state, rows.x + 2, rows.y + 1);
        let name = state.dir_browser.selected_entry().map(|e| e.name.clone());
        assert_eq!(name.as_deref(), Some("alpha"));
    }

    #[test]
    fn convert_is_shown_only_where_enter_converts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("plain")).unwrap();
        std::fs::write(dir.path().join("\u{1100}\u{1161}.txt"), "").unwrap();
        let mut state = BrowserState::new();
        state.config_path = no_patterns_config(dir.path());
        state.reload_rules();
        state.dir_browser.enter_directory(dir.path());
        let convert = |state: &mut BrowserState| draw(state, 80, 24).contains("[↵]Convert");

        // "..", no selection, and a folder whose name has nothing to convert in Name
        // only mode: Enter does nothing.
        assert!(!convert(&mut state));
        state.dir_browser.list_state.select(None);
        assert!(!convert(&mut state));
        let plain = state
            .dir_browser
            .entries
            .iter()
            .position(|e| e.name == "plain");
        state.dir_browser.list_state.select(plain);
        state.mode = BrowserMode::NameOnly;
        assert!(!convert(&mut state));
        state.mode = BrowserMode::TopLevel;
        assert!(convert(&mut state));
        select(&mut state, "\u{1100}\u{1161}.txt");
        assert!(convert(&mut state));
    }

    #[test]
    fn says_why_a_folder_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&locked).is_ok();
        let mut state = BrowserState::new();
        state.config_path = no_patterns_config(dir.path());
        state.reload_rules();
        state.dir_browser.enter_directory(&locked);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            // As root, who can read it anyway.
            return;
        }
        let out = draw(&mut state, 80, 24);
        // ".." on the first row, the reason on the next.
        let rows = state.dir_browser.list_rows;
        let line = |y: u16| out.lines().nth(usize::from(y)).unwrap();
        assert!(line(rows.y).contains(".."), "{out}");
        assert!(!line(rows.y).contains("Cannot read"), "{out}");
        assert!(
            line(rows.y + 1).contains("Cannot read this folder"),
            "{out}"
        );
    }

    #[test]
    fn double_click_opens_the_entry_the_first_click_selected() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("p");
        let child = parent.join("x".repeat(20));
        std::fs::create_dir_all(&child).unwrap();
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(&parent);
        // Just wide enough for the folder's path on one line (box borders and the
        // tab's border take 4 columns); the child's path then needs two.
        let len = state.dir_browser.current_dir.display().to_string().len() as u16;
        let width = len + 6;
        draw(&mut state, width, 24);
        let rows = state.dir_browser.list_rows;
        let (x, y) = (rows.x + 2, rows.y + 1);

        handle_mouse_click(&mut state, x, y);
        draw(&mut state, width, 24);
        assert!(
            state.dir_browser.list_rows.y > rows.y,
            "the list moved down"
        );
        handle_double_click(&mut state, x, y);
        assert_eq!(state.dir_browser.current_dir, child.canonicalize().unwrap());
    }

    /// Wait for the running conversion's result.
    fn finish(state: &mut BrowserState) -> (String, bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(Action::ConversionFinished { message, is_error }) = state.tick(&shared()) {
                return (message, is_error);
            }
            assert!(std::time::Instant::now() < deadline, "no result");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn select(state: &mut BrowserState, name: &str) {
        let idx = state
            .dir_browser
            .entries
            .iter()
            .position(|e| e.name == name);
        assert!(idx.is_some(), "{name} not listed");
        state.dir_browser.list_state.select(idx);
        state.auto_adjust_mode();
    }

    /// A config file without protect patterns (not the patterns of whoever runs the
    /// test), in `dir`.
    fn no_patterns_config(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("config.toml");
        std::fs::write(&path, "protect_patterns = []\n").unwrap();
        path
    }

    #[test]
    fn a_folder_conversion_with_protect_needs_a_readable_config() {
        let _lock = crate::tui::terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("d");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("\u{1100}\u{1161}.txt"), "").unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "not valid toml [").unwrap();
        let mut state = BrowserState::new();
        state.config_path = config.clone();
        state.dir_browser.enter_directory(dir.path());
        select(&mut state, "d");
        state.mode = BrowserMode::TopLevel;
        state.reload_rules();

        let out = draw(&mut state, 80, 24);
        assert!(out.contains("Protect patterns unavailable"), "{out}");
        let refused = |state: &mut BrowserState| match state.handle_key(KeyCode::Enter, &shared()) {
            Some(Action::ShowToast {
                message,
                is_error: true,
            }) => message,
            _ => panic!("not refused"),
        };
        let message = refused(&mut state);
        assert!(
            message.starts_with("Config file format is invalid (")
                && message.ends_with("Fix the config file, or press p to turn Protect off."),
            "{message}"
        );
        assert!(state.converting.is_none());
        // Shown whole in a toast at 80x24, even for a long broken line.
        std::fs::write(&config, format!("{} = [", "x".repeat(300))).unwrap();
        let message = refused(&mut state);
        assert!(!message.contains('\n'), "{message}");
        let mut toast = crate::tui::toast::ToastState::new();
        toast.push(message, crate::tui::toast::ToastLevel::Error);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| toast.render(f, crate::tui::app::render::layout(f.area()).content))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let out: String = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].symbol().to_string())
            .collect();
        assert!(out.contains("Protect off."), "{out}");

        std::fs::write(&config, "config_version = 99\n").unwrap();
        let message = refused(&mut state);
        assert!(message.contains("Upgrade nfd2nfc"), "{message}");

        // Fixed while the tab is open: read again at Enter.
        std::fs::write(&config, "protect_patterns = []\n").unwrap();
        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert_eq!(finish(&mut state), ("Converted 1".to_string(), false));

        // With Protect off the config is not needed.
        std::fs::write(&config, "not valid toml [").unwrap();
        std::fs::write(folder.join("\u{1102}\u{1161}.txt"), "").unwrap();
        state.handle_key(KeyCode::Char('p'), &shared());
        assert!(!state.protect);
        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert_eq!(finish(&mut state), ("Converted 1".to_string(), false));
    }

    #[test]
    fn a_file_conversion_follows_protect() {
        let _lock = crate::tui::terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("\u{1100}\u{1161}.txt"), "").unwrap();
        let mut state = BrowserState::new();
        // Unreadable: a file conversion with Protect on is refused, as a folder's is.
        state.config_path = dir.path().join("config.toml");
        std::fs::write(&state.config_path, "not valid toml [").unwrap();
        state.dir_browser.enter_directory(dir.path());
        select(&mut state, "\u{1100}\u{1161}.txt");
        state.mode = BrowserMode::TopLevel;
        assert!(state.protect_applicable());
        match state.handle_key(KeyCode::Enter, &shared()) {
            Some(Action::ShowToast { message, is_error }) => {
                assert!(is_error);
                assert!(
                    message.ends_with("press p to turn Protect off."),
                    "{message}"
                );
            }
            _ => panic!("not refused"),
        }
        assert!(state.converting.is_none());
        // Converted by its name whatever the mode, once Protect is off.
        state.handle_key(KeyCode::Char('p'), &shared());
        assert!(!state.protect);
        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert_eq!(finish(&mut state), ("Converted 1".to_string(), false));
        assert!(dir.path().join("\u{AC00}.txt").exists());
    }

    /// With Protect on, a selection that is protected, or lies inside a protected
    /// folder, is refused at once (unless a watch folder contains it); with Protect
    /// off it converts.
    #[test]
    fn a_protected_selection_is_refused_until_protect_is_off() {
        let _lock = crate::tui::terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let app = std::fs::canonicalize(dir.path()).unwrap().join("Foo.app");
        std::fs::create_dir(&app).unwrap();
        let nfd_file = "\u{1100}\u{1161}.txt";
        std::fs::write(app.join(nfd_file), "").unwrap();
        let mut state = BrowserState::new();
        state.config_path = dir.path().join("config.toml");
        std::fs::write(&state.config_path, "protect_patterns = [\"*.app\"]\n").unwrap();
        state.reload_rules();
        let refused = |state: &mut BrowserState| match state.handle_key(KeyCode::Enter, &shared()) {
            Some(Action::ShowToast { message, is_error }) => {
                assert!(is_error);
                assert!(state.converting.is_none());
                message
            }
            _ => panic!("not refused"),
        };

        // The folder itself, in a folder mode.
        state.dir_browser.enter_directory(dir.path());
        select(&mut state, "Foo.app");
        assert_eq!(state.mode, BrowserMode::TopLevel);
        let (notice, _) = state.protect_notice(80).unwrap();
        assert_eq!(
            notice,
            "⚠ Protected by \"*.app\": not converted while Protect is on"
        );
        assert_eq!(
            refused(&mut state),
            "Foo.app is protected by \"*.app\". Press p to turn Protect off to convert it."
        );

        // A name inside it.
        state.dir_browser.enter_directory(&app);
        select(&mut state, nfd_file);
        let (notice, _) = state.protect_notice(80).unwrap();
        assert!(
            notice.starts_with("⚠ Inside protected \"*.app\""),
            "{notice}"
        );
        assert_eq!(
            refused(&mut state),
            "\u{AC00}.txt is inside a location protected by \"*.app\". \
             Press p to turn Protect off to convert it."
        );
        assert!(app.join(nfd_file).exists());

        // Inside a watch folder, judged from that folder, as the watcher judges it.
        std::fs::write(
            &state.config_path,
            format!(
                "protect_patterns = [\"*.app\"]\n[[paths]]\npath = \"{}\"\naction = \"watch\"\n",
                app.display()
            ),
        )
        .unwrap();
        state.reload_rules();
        assert_eq!(state.protect_notice(80), None);
        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert_eq!(finish(&mut state), ("Converted 1".to_string(), false));

        // Protect off.
        std::fs::write(&state.config_path, "protect_patterns = [\"*.app\"]\n").unwrap();
        std::fs::write(app.join("\u{1102}\u{1161}.txt"), "").unwrap();
        state.dir_browser.refresh();
        select(&mut state, "\u{1102}\u{1161}.txt");
        state.handle_key(KeyCode::Char('p'), &shared());
        assert!(!state.protect);
        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert_eq!(finish(&mut state), ("Converted 1".to_string(), false));
        assert!(app.join("\u{B098}.txt").exists());
    }

    #[test]
    fn mixed_names_convert_to_nfc() {
        let _lock = crate::tui::terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // "가" composed, then "가" decomposed: neither NFC nor NFD.
        let mixed = "\u{AC00}\u{1100}\u{1161}";
        std::fs::create_dir(dir.path().join(mixed)).unwrap();
        std::fs::write(dir.path().join(format!("{mixed}.txt")), "").unwrap();
        let mut state = BrowserState::new();
        state.config_path = no_patterns_config(dir.path());
        state.dir_browser.enter_directory(dir.path());

        // A folder: its own name can be converted, so Name only stays.
        select(&mut state, mixed);
        assert_eq!(
            state.dir_browser.selection_kind(),
            SelectionKind::DirUnicode
        );
        assert_eq!(state.mode, BrowserMode::NameOnly);
        assert_eq!(
            state.current_action(),
            Some((BrowserAction::Convert, false))
        );
        let out = draw(&mut state, 80, 24);
        assert!(out.contains("Convert (Mixed→NFC)"), "{out}");

        // A file: converted to NFC.
        select(&mut state, &format!("{mixed}.txt"));
        assert_eq!(
            state.dir_browser.selection_kind(),
            SelectionKind::FileUnicode
        );
        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert_eq!(finish(&mut state), ("Converted 1".to_string(), false));
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.contains(&"\u{AC00}\u{AC00}.txt".to_string()),
            "{names:?}"
        );
    }

    /// The cells of row `y` with the text `needle`, if found.
    fn find_in_row(buffer: &ratatui::buffer::Buffer, y: u16, needle: &str) -> Option<u16> {
        let row: Vec<&str> = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        let chars: Vec<char> = needle.chars().collect();
        (0..row.len())
            .find(|&x| {
                chars
                    .iter()
                    .enumerate()
                    .all(|(i, c)| row.get(x + i).is_some_and(|s| *s == c.to_string()))
            })
            .map(|x| x as u16)
    }

    #[test]
    fn a_running_conversion_grays_the_options_and_shows_the_seconds() {
        let _lock = crate::tui::terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let long = "n".repeat(100);
        std::fs::create_dir(dir.path().join(&long)).unwrap();
        let mut state = BrowserState::new();
        state.config_path = no_patterns_config(dir.path());
        state.dir_browser.enter_directory(dir.path());
        select(&mut state, &long);
        state.mode = BrowserMode::TopLevel;
        state.start_conversion(BrowserAction::Convert).unwrap();

        let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
        let mut mouse = MouseState::default();
        terminal
            .draw(|f| state.render(f, f.area(), &shared(), &mut mouse))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        // The options are on the row above the bottom border, the notice above it.
        let options_y = buffer.area.height - 2;
        let x = find_in_row(&buffer, options_y, "ode: ").expect("no Mode option");
        assert_eq!(buffer[(x, options_y)].fg, ratatui::style::Color::DarkGray);
        let notice: String = (0..buffer.area.width)
            .map(|x| buffer[(x, options_y - 1)].symbol())
            .collect();
        assert!(notice.contains("Converting nnn"), "{notice}");
        assert!(notice.contains("… 0s"), "{notice}");
        finish(&mut state);
    }

    #[test]
    fn converts_in_the_background() {
        let _lock = crate::tui::terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("d");
        std::fs::create_dir(&folder).unwrap();
        // "가" decomposed (NFD).
        std::fs::write(folder.join("\u{1100}\u{1161}.txt"), "").unwrap();
        let mut state = BrowserState::new();
        state.dir_browser.enter_directory(dir.path());
        let idx = state.dir_browser.entries.iter().position(|e| e.name == "d");
        state.dir_browser.list_state.select(idx);
        state.mode = BrowserMode::TopLevel;
        state.action = BrowserAction::Convert;
        // Not the protect patterns of whoever runs the test.
        state.config_path = no_patterns_config(dir.path());

        assert!(state.handle_key(KeyCode::Enter, &shared()).is_none());
        assert!(state.converting.is_some());
        // The settings stay while it runs; a second conversion is refused.
        state.handle_key(KeyCode::Char('m'), &shared());
        assert_eq!(state.mode, BrowserMode::TopLevel);
        assert!(matches!(
            state.handle_key(KeyCode::Enter, &shared()),
            Some(Action::ShowToast { is_error: true, .. })
        ));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let message = loop {
            if state.converting.is_some() {
                let out = draw(&mut state, 80, 24);
                assert!(out.contains("Converting d"), "{out}");
            }
            if let Some(Action::ConversionFinished { message, is_error }) = state.tick(&shared()) {
                assert!(!is_error, "{message}");
                break message;
            }
            assert!(std::time::Instant::now() < deadline, "no result");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(message, "Converted 1");
        assert!(state.converting.is_none());
        let names: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["\u{AC00}.txt"]);
    }
}
