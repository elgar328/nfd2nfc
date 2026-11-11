use ratatui::layout::Rect;

pub mod events;
pub mod render;
pub mod state;

const MODAL_MAX_WIDTH: u16 = 72;
const MODAL_HEIGHT: u16 = 11;

/// Calculate the pattern modal area centered within `full_area`.
pub fn modal_area(full_area: Rect) -> Rect {
    let width = full_area.width.saturating_sub(4).min(MODAL_MAX_WIDTH);
    let height = MODAL_HEIGHT.min(full_area.height);
    Rect::new(
        full_area.x + (full_area.width - width) / 2,
        full_area.y + (full_area.height - height) / 2,
        width,
        height,
    )
}
