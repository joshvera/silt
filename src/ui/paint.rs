//! Drawing helpers over ratatui's buffer that clip instead of panicking.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

/// Writes text, cut off at the area's right edge. Returns the column after it.
pub fn text(buffer: &mut Buffer, area: Rect, x: u16, y: u16, text: &str, style: impl Into<Style>) -> u16 {
    let area = area.intersection(buffer.area);
    if y < area.top() || y >= area.bottom() || x < area.left() || x >= area.right() {
        return x;
    }
    buffer.set_stringn(x, y, text, usize::from(area.right() - x), style).0
}

/// Writes text so that it ends at the area's right edge.
pub fn right(buffer: &mut Buffer, area: Rect, y: u16, value: &str, style: impl Into<Style>) {
    let width = value.chars().count() as u16;
    text(buffer, area, area.right().saturating_sub(width).max(area.x), y, value, style);
}

/// A title on the left and a quieter note on the right, if both fit.
pub fn heading(buffer: &mut Buffer, area: Rect, y: u16, title: &str, note: &str, title_style: Style, note_color: Color) {
    let end = text(buffer, area, area.x, y, title, title_style);
    if end + 2 + note.chars().count() as u16 <= area.right() {
        right(buffer, area, y, note, note_color);
    }
}

/// Square pixels, two to a character cell.
pub struct Pixels {
    width: usize,
    cells: Vec<Option<Color>>,
}

impl Pixels {
    pub fn new(width: u16, rows: u16) -> Self {
        let width = usize::from(width);
        Self { width, cells: vec![None; width * usize::from(rows) * 2] }
    }

    pub fn get(&self, x: usize, y: usize) -> Option<Color> {
        if x < self.width { self.cells.get(y * self.width + x).copied().flatten() } else { None }
    }

    pub fn set(&mut self, x: usize, y: usize, color: Color) {
        if x < self.width
            && let Some(cell) = self.cells.get_mut(y * self.width + x)
        {
            *cell = Some(color);
        }
    }

    pub fn draw(&self, buffer: &mut Buffer, area: Rect) {
        for (row, y) in area.rows().enumerate() {
            for (column, place) in y.columns().enumerate() {
                let (upper, lower) = (self.get(column, row * 2), self.get(column, row * 2 + 1));
                let Some(cell) = buffer.cell_mut((place.x, place.y)) else { continue };
                match (upper, lower) {
                    (None, None) => {}
                    (Some(a), Some(b)) if a == b => {
                        cell.set_char(' ').set_bg(a);
                    }
                    (Some(a), Some(b)) => {
                        cell.set_char('▀').set_fg(a).set_bg(b);
                    }
                    (Some(a), None) => {
                        cell.set_char('▀').set_fg(a);
                    }
                    (None, Some(b)) => {
                        cell.set_char('▄').set_fg(b);
                    }
                }
            }
        }
    }
}
