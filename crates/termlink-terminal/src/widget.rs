//! Grid rendering and IME integration for a session.
//!
//! Rendering is cell based: background runs, glyphs, cursor block,
//! selection highlight, scrollbar, and the IME preedit overlay at
//! the cursor. M3 adds scrollback display (the view honours the
//! grid display offset) and selection rendering.

use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color, NamedColor};
use eframe::egui;

use alacritty_terminal::term::Term;

use crate::session::Session;
use crate::view::ViewSession;
use crate::TerminalSize;

/// Default font size for terminal cells (M7 settings can change
/// it; the default stays the provisional 14.0).
pub const FONT_SIZE: f32 = 14.0;
/// Cell height in points for [`FONT_SIZE`].
pub const CELL_HEIGHT: f32 = 17.0;

pub fn terminal_font() -> egui::FontId {
    terminal_font_size(FONT_SIZE)
}

pub fn terminal_font_size(font_size: f32) -> egui::FontId {
    egui::FontId::monospace(font_size.clamp(8.0, 32.0))
}

/// Cell height for a font size, keeping the M2 ratio.
pub fn cell_height_for(font_size: f32) -> f32 {
    (font_size.clamp(8.0, 32.0) * CELL_HEIGHT / FONT_SIZE).max(1.0)
}

/// Measure the monospace cell width with the current fonts.
pub fn cell_width(ui: &egui::Ui) -> f32 {
    cell_width_size(ui, FONT_SIZE)
}

pub fn cell_width_size(ui: &egui::Ui, font_size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(
            "M".to_string(),
            terminal_font_size(font_size),
            egui::Color32::WHITE,
        )
        .size()
        .x
        .max(1.0)
}

/// How many whole cells fit in `avail` points.
pub fn cells_for_size(avail: egui::Vec2, cell_w: f32) -> TerminalSize {
    cells_for_size_height(avail, cell_w, CELL_HEIGHT)
}

pub fn cells_for_size_height(avail: egui::Vec2, cell_w: f32, cell_h: f32) -> TerminalSize {
    TerminalSize {
        columns: ((avail.x / cell_w) as usize).clamp(20, 400) as u16,
        rows: ((avail.y / cell_h.max(1.0)) as usize).clamp(5, 200) as u16,
    }
}

/// Map a pointer position inside the terminal rect to a grid
/// point and side, honouring the scrollback display offset.
/// Positions outside the rect clamp to the nearest cell, which is
/// what drag selection wants.
pub fn cell_at(
    pos: egui::Pos2,
    rect: egui::Rect,
    cell_w: f32,
    size: TerminalSize,
    display_offset: usize,
) -> (Point, Side) {
    cell_at_height(pos, rect, cell_w, CELL_HEIGHT, size, display_offset)
}

pub fn cell_at_height(
    pos: egui::Pos2,
    rect: egui::Rect,
    cell_w: f32,
    cell_h: f32,
    size: TerminalSize,
    display_offset: usize,
) -> (Point, Side) {
    let col = ((pos.x - rect.min.x) / cell_w).floor();
    let col = col.clamp(0.0, (size.columns.max(1) - 1) as f32) as usize;
    let frac = ((pos.x - rect.min.x) / cell_w).fract();
    let side = if frac < 0.5 { Side::Left } else { Side::Right };
    let row = ((pos.y - rect.min.y) / cell_h.max(1.0)).floor();
    let row = row.clamp(0.0, (size.rows.max(1) - 1) as f32) as i32;
    let line = Line(row - display_offset as i32);
    (Point::new(line, Column(col)), side)
}

const SELECTION_BG: egui::Color32 = egui::Color32::from_rgb(0x3d, 0x59, 0xa1);
const SELECTION_FG: egui::Color32 = egui::Color32::WHITE;

/// egui's bundled fonts have no Japanese glyphs, so add a system
/// font as fallback (read-only; nothing is installed). Returns the
/// loaded font file name, if any.
pub fn load_japanese_font(ctx: &egui::Context) -> Option<String> {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    for name in ["YuGothM.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"] {
        let path = format!("{windir}\\Fonts\\{name}");
        if let Ok(bytes) = std::fs::read(&path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "jp_system".to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("jp_system".to_owned());
            }
            ctx.set_fonts(fonts);
            return Some(name.to_string());
        }
    }
    None
}

/// Draw `session` into `rect`. `ime_preedit` is the in-progress IME
/// composition text, overlaid at the cursor and not yet sent to the
/// shell. Also publishes the IME output (candidate window position)
/// for this frame: egui-winit only enables IME when a widget sets
/// it, and only TextEdit does so by itself.
pub fn draw_session(
    ui: &egui::Ui,
    rect: egui::Rect,
    session: &Session,
    ime_preedit: &str,
    cell_w: f32,
) {
    draw_session_sized(ui, rect, session, ime_preedit, cell_w, FONT_SIZE);
}

pub fn draw_session_sized(
    ui: &egui::Ui,
    rect: egui::Rect,
    session: &Session,
    ime_preedit: &str,
    cell_w: f32,
    font_size: f32,
) {
    draw_term(
        ui,
        rect,
        session.term(),
        session.size(),
        session.history_size(),
        ime_preedit,
        cell_w,
        font_size,
    );
}

/// Draw a Core-owned session mirror (N3) the same way.
pub fn draw_view(
    ui: &egui::Ui,
    rect: egui::Rect,
    view: &ViewSession,
    ime_preedit: &str,
    cell_w: f32,
) {
    draw_view_sized(ui, rect, view, ime_preedit, cell_w, FONT_SIZE);
}

pub fn draw_view_sized(
    ui: &egui::Ui,
    rect: egui::Rect,
    view: &ViewSession,
    ime_preedit: &str,
    cell_w: f32,
    font_size: f32,
) {
    draw_term(
        ui,
        rect,
        view.term(),
        view.size(),
        view.history_size(),
        ime_preedit,
        cell_w,
        font_size,
    );
}

fn draw_term<T>(
    ui: &egui::Ui,
    rect: egui::Rect,
    term: &Term<T>,
    size: TerminalSize,
    history_size: usize,
    ime_preedit: &str,
    cell_w: f32,
    font_size: f32,
) {
    let cell_h = cell_height_for(font_size);
    let painter = ui.painter_at(rect);
    let background = named_color(NamedColor::Background);
    painter.rect_filled(rect, 0.0, background);

    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    let selection = term
        .selection
        .as_ref()
        .and_then(|selection| selection.to_range(term));
    let font = terminal_font_size(font_size);
    for row in 0..size.rows as usize {
        for col in 0..size.columns as usize {
            let line = Line(row as i32 - offset);
            let cell = &grid[line][Column(col)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let pos = egui::pos2(
                rect.min.x + col as f32 * cell_w,
                rect.min.y + row as f32 * cell_h,
            );
            let mut fg = color32(cell.fg);
            let mut bg = color32(cell.bg);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = fg.gamma_multiply(0.6);
            }
            let selected = selection
                .map(|range| range.contains(Point::new(line, Column(col))))
                .unwrap_or(false);
            if selected {
                bg = SELECTION_BG;
                fg = SELECTION_FG;
            }
            if bg != background {
                let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                    cell_w * 2.0
                } else {
                    cell_w
                };
                painter.rect_filled(
                    egui::Rect::from_min_size(pos, egui::vec2(width, cell_h)),
                    0.0,
                    bg,
                );
            }
            if cell.c != ' ' && !cell.flags.contains(Flags::HIDDEN) {
                painter.text(
                    pos,
                    egui::Align2::LEFT_TOP,
                    cell.c.to_string(),
                    font.clone(),
                    fg,
                );
            }
        }
    }

    let cursor = grid.cursor.point;
    // The cursor sits on the live screen; when scrolled up it is
    // below the view and is not drawn.
    let cursor_visible = offset == 0;
    let cursor_pos = egui::pos2(
        rect.min.x + cursor.column.0 as f32 * cell_w,
        rect.min.y + (cursor.line.0 + offset) as f32 * cell_h,
    );
    let cursor_rect = egui::Rect::from_min_size(cursor_pos, egui::vec2(cell_w, cell_h));
    if cursor_visible {
        painter.rect_stroke(
            cursor_rect,
            0.0,
            egui::Stroke::new(1.0, named_color(NamedColor::Cursor)),
            egui::StrokeKind::Inside,
        );
    }
    draw_scrollbar(&painter, rect, size, history_size, offset as usize);

    ui.ctx().output_mut(|output| {
        output.ime = Some(egui::output::IMEOutput {
            purpose: egui::IMEPurpose::Terminal,
            rect,
            cursor_rect,
            should_interrupt_composition: false,
        });
    });

    if !ime_preedit.is_empty() && cursor_visible {
        let galley =
            painter.layout_no_wrap(ime_preedit.to_string(), font.clone(), egui::Color32::WHITE);
        let bg_rect =
            egui::Rect::from_min_size(cursor_pos, egui::vec2(galley.size().x.max(cell_w), cell_h));
        painter.rect_filled(bg_rect, 0.0, egui::Color32::from_rgb(0x33, 0x3a, 0x5e));
        painter.text(
            cursor_pos,
            egui::Align2::LEFT_TOP,
            ime_preedit.to_string(),
            font,
            egui::Color32::WHITE,
        );
        painter.line_segment(
            [
                egui::pos2(bg_rect.min.x, bg_rect.max.y - 1.0),
                egui::pos2(bg_rect.max.x, bg_rect.max.y - 1.0),
            ],
            egui::Stroke::new(1.0, egui::Color32::WHITE),
        );
    }
}

/// Thin scrollbar on the right edge, shown only when scrollback
/// exists. Display only in M3; scrolling is wheel / keys / menu.
fn draw_scrollbar(
    painter: &egui::Painter,
    rect: egui::Rect,
    size: TerminalSize,
    history: usize,
    display_offset: usize,
) {
    if history == 0 {
        return;
    }
    let rows = size.rows as f32;
    let total = history as f32 + rows;
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.max.x - 6.0, rect.min.y),
        egui::pos2(rect.max.x - 2.0, rect.max.y),
    );
    painter.rect_filled(track, 2.0, egui::Color32::from_rgb(0x2a, 0x2d, 0x3f));
    let thumb_h = (rect.height() * rows / total).max(16.0);
    let offset = display_offset as f32;
    let travel = (rect.height() - thumb_h).max(0.0);
    let thumb_y = rect.min.y + travel * (1.0 - offset / history as f32);
    let thumb = egui::Rect::from_min_size(
        egui::pos2(track.min.x, thumb_y),
        egui::vec2(track.width(), thumb_h),
    );
    painter.rect_filled(thumb, 2.0, egui::Color32::from_rgb(0x56, 0x5f, 0x89));
}

fn color32(color: Color) -> egui::Color32 {
    match color {
        Color::Spec(rgb) => egui::Color32::from_rgb(rgb.r, rgb.g, rgb.b),
        Color::Indexed(index) => indexed_color(index),
        Color::Named(named) => named_color(named),
    }
}

fn named_color(named: NamedColor) -> egui::Color32 {
    use egui::Color32;
    match named {
        NamedColor::Black => Color32::from_rgb(0x1a, 0x1b, 0x26),
        NamedColor::Red => Color32::from_rgb(0xf7, 0x76, 0x8e),
        NamedColor::Green => Color32::from_rgb(0x9e, 0xce, 0x6a),
        NamedColor::Yellow => Color32::from_rgb(0xe0, 0xaf, 0x68),
        NamedColor::Blue => Color32::from_rgb(0x7a, 0xa2, 0xf7),
        NamedColor::Magenta => Color32::from_rgb(0xbb, 0x9a, 0xf7),
        NamedColor::Cyan => Color32::from_rgb(0x7d, 0xcf, 0xff),
        NamedColor::White => Color32::from_rgb(0xa9, 0xb1, 0xd6),
        NamedColor::BrightBlack => Color32::from_rgb(0x41, 0x48, 0x68),
        NamedColor::BrightRed => Color32::from_rgb(0xff, 0x7a, 0x93),
        NamedColor::BrightGreen => Color32::from_rgb(0xb9, 0xf2, 0x7c),
        NamedColor::BrightYellow => Color32::from_rgb(0xff, 0x9e, 0x64),
        NamedColor::BrightBlue => Color32::from_rgb(0x7d, 0xa6, 0xff),
        NamedColor::BrightMagenta => Color32::from_rgb(0xbb, 0x9a, 0xf7),
        NamedColor::BrightCyan => Color32::from_rgb(0x0d, 0xb9, 0xd7),
        NamedColor::BrightWhite => Color32::from_rgb(0xc0, 0xca, 0xf5),
        NamedColor::Foreground => Color32::from_rgb(0xc0, 0xca, 0xf5),
        NamedColor::Background => Color32::from_rgb(0x1a, 0x1b, 0x26),
        NamedColor::Cursor => Color32::from_rgb(0xc0, 0xca, 0xf5),
        _ => Color32::from_rgb(0xc0, 0xca, 0xf5),
    }
}

fn indexed_color(index: u8) -> egui::Color32 {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 0, 0),
        (0, 205, 0),
        (205, 205, 0),
        (0, 0, 238),
        (205, 0, 205),
        (0, 205, 205),
        (229, 229, 229),
        (127, 127, 127),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (92, 92, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    if (index as usize) < 16 {
        let (r, g, b) = BASE[index as usize];
        return egui::Color32::from_rgb(r, g, b);
    }
    if index >= 232 {
        let value = 8 + (index - 232) * 10;
        return egui::Color32::from_rgb(value, value, value);
    }
    let index = index - 16;
    let conv = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
    egui::Color32::from_rgb(conv(index / 36), conv((index / 6) % 6), conv(index % 6))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_at_maps_position_and_offset() {
        let rect = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 400.0));
        let size = TerminalSize {
            columns: 80,
            rows: 24,
        };
        let (point, side) = cell_at(egui::pos2(100.0, 50.0), rect, 10.0, size, 0);
        assert_eq!(point, Point::new(Line(0), Column(0)));
        assert_eq!(side, Side::Left);
        // Scrolled up 10 lines: the top visible row is history.
        let (point, _) = cell_at(egui::pos2(135.0, 50.0 + CELL_HEIGHT), rect, 10.0, size, 10);
        assert_eq!(point, Point::new(Line(-9), Column(3)));
        // Outside positions clamp to the nearest cell.
        let (point, _) = cell_at(egui::pos2(-50.0, 9999.0), rect, 10.0, size, 0);
        assert_eq!(point, Point::new(Line(23), Column(0)));
    }

    #[test]
    fn cells_fill_the_available_height() {
        // Regression (2026-12-22): the visible row count must
        // use the whole terminal area height, so output that
        // fits the window needs no scrolling. A default
        // 960x600 window leaves roughly 520pt of terminal
        // height; at the default cell height that is 30 rows,
        // not the 24-row creation default.
        let size = cells_for_size_height(egui::vec2(960.0, 520.0), 8.4, CELL_HEIGHT);
        assert_eq!(size.rows, 30);
        assert!(size.columns >= 100);
        // Exactly one cell of slack must not lose a row, and
        // tiny/huge areas stay inside the clamps.
        assert_eq!(
            cells_for_size_height(egui::vec2(800.0, CELL_HEIGHT * 24.0), 8.4, CELL_HEIGHT).rows,
            24
        );
        assert_eq!(
            cells_for_size_height(egui::vec2(100.0, 10.0), 8.4, CELL_HEIGHT).rows,
            5
        );
        assert_eq!(
            cells_for_size_height(egui::vec2(8000.0, 8000.0), 8.4, CELL_HEIGHT).rows,
            200
        );
    }

    #[test]
    fn cell_at_boundaries_and_scaled_cells() {
        // Mouse-to-cell mapping must agree with drawing: the
        // same rect origin and cell size, including when a
        // larger authoritative grid is scaled down to fit a
        // smaller window (2026-12-22 cursor-offset feedback).
        let rect = egui::Rect::from_min_size(egui::pos2(8.0, 88.0), egui::vec2(480.0, 260.0));
        let size = TerminalSize {
            columns: 114,
            rows: 30,
        };
        // Scaled-down cells: half the default metrics.
        let (cell_w, cell_h) = (4.2, 8.5);
        // Top-left corner is cell (0, 0), left side.
        let (point, side) = cell_at_height(rect.min, rect, cell_w, cell_h, size, 0);
        assert_eq!(point, Point::new(Line(0), Column(0)));
        assert_eq!(side, Side::Left);
        // Just inside the right half of column 10 selects its
        // right side; the boundary itself belongs to the next
        // column's left half.
        let pos = egui::pos2(
            8.0 + 10.0 * cell_w + cell_w * 0.75,
            88.0 + 3.0 * cell_h + 1.0,
        );
        let (point, side) = cell_at_height(pos, rect, cell_w, cell_h, size, 0);
        assert_eq!(point, Point::new(Line(3), Column(10)));
        assert_eq!(side, Side::Right);
        let pos = egui::pos2(8.0 + 11.0 * cell_w, 88.0 + 3.0 * cell_h);
        let (point, side) = cell_at_height(pos, rect, cell_w, cell_h, size, 0);
        assert_eq!(point, Point::new(Line(3), Column(11)));
        assert_eq!(side, Side::Left);
        // Bottom-right beyond the grid clamps to the last cell.
        let (point, _) = cell_at_height(egui::pos2(9999.0, 9999.0), rect, cell_w, cell_h, size, 0);
        assert_eq!(point, Point::new(Line(29), Column(113)));
    }
}
