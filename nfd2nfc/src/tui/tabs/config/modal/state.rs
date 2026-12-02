use crate::tui::dir_browser::DirBrowser;
use nfd2nfc_core::config::PathAction;

#[derive(Debug)]
pub struct AddModalState {
    pub show: bool,
    pub browser: DirBrowser,
    pub action: PathAction,
}

impl AddModalState {
    pub fn new() -> Self {
        Self {
            show: false,
            browser: DirBrowser::folders(),
            action: PathAction::Watch,
        }
    }

    pub fn tick(&mut self) {
        if self.show {
            self.browser.tick(true);
        }
    }
}
