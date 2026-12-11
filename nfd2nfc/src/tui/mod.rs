pub mod app;
pub mod component;
pub mod dir_browser;
pub mod shortcuts;
pub mod styles;
pub mod tabs;
pub mod terminal;
pub mod text_input;
pub mod text_util;
pub mod tick_timer;
pub mod toast;

use std::time::Duration;

use crossterm::event::EventStream;
use futures::StreamExt;
use tokio::time::Instant;

use crate::daemon_controller;
use app::App;
use terminal::Tui;
use toast::ToastState;

/// Run the TUI. `startup_note` is shown as a toast: (message, is_error).
pub fn run(startup_note: Option<(String, bool)>) -> Result<(), Box<dyn std::error::Error>> {
    // Ensure launchd plist is installed and up to date before starting TUI (the TUI
    // shows the watcher status itself, so whether this loaded the service is not used)
    let update = daemon_controller::ensure_plist_up_to_date()
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    // The guard restores the terminal when this returns, also on an error.
    let (mut terminal, _guard) = terminal::setup()?;

    // Create app state; a warning from preparing the plist is shown as an error toast
    // (text printed before the alternate screen would not be seen).
    let notes = startup_note
        .into_iter()
        .chain(update.warning.map(|warning| (warning, true)))
        .collect();
    let mut app = App::new(notes);

    // Run the main loop
    ui_runtime()?.block_on(run_app(&mut terminal, &mut app))
}

/// One thread: the loop only waits on input and a timer (workers are std threads).
fn ui_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
}

/// Tick interval while a toast shows: its slide-out moves on every tick.
const TOAST_TICK: Duration = Duration::from_millis(33);
/// Tick interval otherwise. What changes by itself (the watcher state, logs, results
/// of work, checks every 500 ms or more) shows within this.
const IDLE_TICK: Duration = Duration::from_millis(250);

/// How long after a tick the next one comes.
fn tick_period(toasts: &ToastState) -> Duration {
    if toasts.is_empty() {
        IDLE_TICK
    } else {
        TOAST_TICK
    }
}

async fn run_app(terminal: &mut Tui, app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let mut event_stream = EventStream::new();
    // A deadline kept across events, so that input never puts a tick off. The first
    // tick comes at once, right after the first draw (Logs start reading on it).
    let mut next_tick = Instant::now();
    // Drawn after a tick and after input that can change the screen only.
    let mut draw = true;

    loop {
        // Force full redraw when tab switched (clears rendering artifacts)
        if app.force_redraw {
            terminal.clear()?;
            app.force_redraw = false;
            draw = true;
        }

        if draw {
            terminal.draw(|f| {
                app::render::draw(f, app);
            })?;
            draw = false;
        }

        tokio::select! {
            // Handle keyboard/mouse events (an input stream that ended draws nothing)
            maybe_event = event_stream.next() => {
                draw |= matches!(&maybe_event, Some(Ok(event)) if app::events::redraws(event));
                app::events::handle_event(app, maybe_event)?;
            }
            // Periodic tick for updates
            _ = tokio::time::sleep_until(next_tick) => {
                app.tick();
                draw = true;
                // Counted from now: after a slow tick or draw, ticks do not come in a
                // burst.
                next_tick = Instant::now() + tick_period(&app.toast);
            }
        }

        // Drain any queued events immediately to prevent scroll lag in Terminal.app.
        // Not after a quit: queued keys must not start work that would be cut off.
        while app.running && crossterm::event::poll(Duration::ZERO)? {
            let event = crossterm::event::read()?;
            draw |= app::events::redraws(&event);
            app::events::handle_event(app, Some(Ok(event)))?;
        }

        // Input may have brought a toast: tick at its rate from now on.
        next_tick = next_tick.min(Instant::now() + tick_period(&app.toast));

        if !app.running {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_service::LogEntry;
    use crate::tui::app::events::MouseState;
    use crate::tui::component::{SharedState, TabComponent};
    use crate::tui::dir_browser::DirBrowser;
    use crate::tui::tabs::browser::state::{BrowserAction, BrowserMode};
    use crate::tui::tabs::config::state::ConfigView;
    use crate::tui::tabs::{BrowserState, ConfigState, HomeState, LogsState, Tab};
    use crate::tui::toast::{ToastLevel, ToastState};
    use nfd2nfc_core::config::{Config, PathAction, PathEntry};
    use ratatui::{Terminal, backend::TestBackend};

    fn shared(tab: Tab) -> SharedState {
        SharedState {
            watcher_running: true,
            watcher_waiting: false,
            watcher_stream_down: false,
            watcher_not_responding: false,
            pending_operation: None,
            current_tab: tab,
        }
    }

    /// At every size, what can be clicked is what is drawn there: no two click areas
    /// overlap, and each shows its own text (header, Browser with its options and a
    /// protect notice, both Config views and the Add Path modal, which hides the
    /// header, and Logs while loading).
    #[test]
    fn click_areas_match_what_is_drawn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("\u{1100}\u{1161}.txt"), "").unwrap();
        let mut browser = BrowserState::new();
        browser.config_path = dir.path().join("config.toml");
        std::fs::write(&browser.config_path, "protect_patterns = [\"a\"]\n").unwrap();
        browser.reload_rules();
        browser.dir_browser.enter_directory(dir.path());
        browser.dir_browser.list_state.select(Some(1));
        browser.mode = BrowserMode::TopLevel;
        let mut config = Config::default();
        config
            .paths
            .push(PathEntry::new(dir.path().to_path_buf(), PathAction::Watch));
        let mut config = ConfigState::from_config(config);
        config.modal.browser.enter_directory(dir.path());
        config.modal.browser.list_state.select(Some(1));
        let mut logs = LogsState::new();

        for width in (20..=120).step_by(5) {
            for height in 1..=40 {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                for step in 0..5 {
                    config.view = if step == 1 {
                        ConfigView::Protect
                    } else {
                        ConfigView::Paths
                    };
                    config.modal.show = step == 2;
                    let mut mouse = MouseState::default();
                    terminal
                        .draw(|f| {
                            let layout = app::render::layout(f.area());
                            let tab = match step {
                                3 => Tab::Browser,
                                4 => Tab::Logs,
                                _ => Tab::Config,
                            };
                            let shared = shared(tab);
                            // Not under the modal, which covers the header too (its
                            // keys go to the modal then).
                            if step != 2 {
                                app::render::render_header(f, layout.header, &shared, &mut mouse);
                            }
                            if step == 3 {
                                browser.render(f, layout.content, &shared, &mut mouse);
                            } else if step == 4 {
                                logs.render(f, layout.content, &shared, &mut mouse);
                            } else {
                                config.render(f, layout.content, &shared, &mut mouse);
                            }
                        })
                        .unwrap();
                    mouse.assert_areas_match(terminal.backend().buffer());
                }
            }
        }
    }

    /// The runtime has the timer the UI tick needs.
    #[test]
    fn ui_runtime_ticks() {
        ui_runtime().unwrap().block_on(async {
            for _ in 0..2 {
                tokio::time::sleep_until(Instant::now() + Duration::from_millis(1)).await;
            }
        });
    }

    /// Ticks come often only while a toast shows (its slide-out moves).
    #[test]
    fn tick_period_follows_toasts() {
        let mut toasts = ToastState::new();
        assert_eq!(tick_period(&toasts), IDLE_TICK);
        toasts.push("saved".to_string(), ToastLevel::Success);
        assert_eq!(tick_period(&toasts), TOAST_TICK);
    }

    /// The header, every tab (the Config modals, a Browser converting, showing the
    /// protect notice or a folder it cannot read, Logs with entries and still
    /// loading) and a toast draw at any size, down to an empty
    /// terminal, without panicking (overflow checks are on in tests).
    #[test]
    fn draws_at_tiny_sizes() {
        let _lock = terminal::WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        // A protected folder (after ".." and "a"), for the protect notice.
        std::fs::create_dir(dir.path().join("가나다라마바사")).unwrap();
        let mut config = Config::default();
        config
            .paths
            .push(PathEntry::new(dir.path().to_path_buf(), PathAction::Watch));
        let mut config = ConfigState::from_config(config);
        let mut home = HomeState::offline();
        // The update line too.
        home.update = Some(crate::version::Update::ComingToHomebrew("9.0.0".into()));
        let mut browser = BrowserState::new();
        browser.dir_browser.enter_directory(dir.path());
        // The protect notice, with a pattern cut to the width.
        let mut noticed = BrowserState::new();
        noticed.config_path = dir.path().join("notice.toml");
        std::fs::write(
            &noticed.config_path,
            "protect_patterns = [\"가나다라마바사\"]\n",
        )
        .unwrap();
        noticed.reload_rules();
        noticed.dir_browser.enter_directory(dir.path());
        noticed.dir_browser.list_state.select(Some(2));
        noticed.mode = BrowserMode::TopLevel;
        assert!(noticed.protect_notice(80).is_some());
        // A folder that cannot be read: only ".." is listed, and the reason under it
        // (also with nothing listed, as for "/"). Set after reading the folder,
        // which clears the error.
        let read_error = || Some("Permission denied (os error 13)".to_string());
        let mut unreadable = BrowserState::new();
        unreadable.config_path = dir.path().join("config.toml");
        std::fs::write(&unreadable.config_path, "protect_patterns = []\n").unwrap();
        unreadable.reload_rules();
        unreadable.dir_browser.enter_directory(dir.path());
        unreadable.dir_browser.entries.truncate(1);
        unreadable.dir_browser.read_error = read_error();
        let mut unreadable_root = BrowserState::new();
        unreadable_root.config_path = unreadable.config_path.clone();
        unreadable_root.reload_rules();
        unreadable_root.dir_browser.enter_directory(dir.path());
        unreadable_root.dir_browser.entries.clear();
        unreadable_root.dir_browser.list_state.select(None);
        unreadable_root.dir_browser.read_error = read_error();
        config.modal.browser.enter_directory(dir.path());
        config.modal.browser.entries.truncate(1);
        config.modal.browser.read_error = read_error();
        // Whether the reason was drawn at some size: (Browser, Add Path).
        let mut error_drawn = (false, false);
        let mut converting = BrowserState::new();
        converting.dir_browser.enter_directory(dir.path());
        converting.dir_browser.select_next();
        converting.mode = BrowserMode::TopLevel;
        converting.config_path = dir.path().join("config.toml");
        std::fs::write(&converting.config_path, "protect_patterns = []\n").unwrap();
        // Not polled here, so it stays "running" while drawn.
        converting.start_conversion(BrowserAction::Convert).unwrap();
        let entry = |message: &str| LogEntry {
            display_time: "12-02 10:00:00".to_string(),
            full_timestamp: "2026-12-02 10:00:00.000000+0900".to_string(),
            message: message.to_string(),
            level: "Default".to_string(),
        };
        let mut logs = LogsState::with_history(vec![
            entry("Watcher started"),
            entry("A message long enough to wrap on a narrow terminal"),
        ]);
        // Not started yet (before the first tick).
        let mut not_started_logs = LogsState::new();
        let mut toast = ToastState::new();
        toast.push(
            "A message long enough to wrap".to_string(),
            ToastLevel::Error,
        );

        for width in 0..40 {
            for height in 0..14 {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let mut mouse = MouseState::default();
                for step in 0..4 {
                    config.view = if step % 2 == 0 {
                        ConfigView::Paths
                    } else {
                        ConfigView::Protect
                    };
                    config.modal.show = step == 2;
                    if step == 3 {
                        config.pattern_modal.open_add();
                    } else {
                        config.pattern_modal.close();
                    }
                    terminal
                        .draw(|f| {
                            let area = app::render::layout(f.area()).content;
                            config.render(f, area, &shared(Tab::Config), &mut mouse);
                        })
                        .unwrap();
                    if step == 2 {
                        let buffer = terminal.backend().buffer();
                        error_drawn.1 |= read_error_shown(buffer, &config.modal.browser);
                    }
                }
                for state in [&mut unreadable, &mut unreadable_root] {
                    terminal
                        .draw(|f| {
                            let area = app::render::layout(f.area()).content;
                            state.render(f, area, &shared(Tab::Browser), &mut mouse);
                        })
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    error_drawn.0 |= read_error_shown(buffer, &state.dir_browser);
                }
                terminal
                    .draw(|f| {
                        let layout = app::render::layout(f.area());
                        let area = layout.content;
                        let shared = shared(Tab::Home);
                        app::render::render_header(f, layout.header, &shared, &mut mouse);
                        home.render(f, area, &shared, &mut mouse);
                        browser.render(f, area, &shared, &mut mouse);
                        noticed.render(f, area, &shared, &mut mouse);
                        converting.render(f, area, &shared, &mut mouse);
                        logs.render(f, area, &shared, &mut mouse);
                        not_started_logs.render(f, area, &shared, &mut mouse);
                        toast.render(f, area);
                    })
                    .unwrap();
            }
        }
        assert_eq!(error_drawn, (true, true));
    }

    /// Whether `browser`'s read error is drawn in `buffer`: on the row under the
    /// listed ".." (or on the first row when nothing is listed), if there is room.
    fn read_error_shown(buffer: &ratatui::buffer::Buffer, browser: &DirBrowser) -> bool {
        let rows = browser.list_rows;
        let row = |y: u16| -> String {
            (rows.left()..rows.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        let listed = u16::try_from(browser.entries.len()).unwrap();
        if rows.is_empty() || rows.height <= listed {
            return false;
        }
        // Wide enough for the icon and "..".
        if listed == 1 && rows.width >= 5 {
            assert!(row(rows.y).contains(".."), "{:?}", row(rows.y));
        }
        let first = row(rows.y + listed);
        let first = first.trim_end();
        let message = "Cannot read this folder";
        assert!(
            message.starts_with(first) || first.starts_with(message),
            "{first:?}"
        );
        !first.is_empty()
    }
}
