//! Stacked bars at an eighth of a cell: each column a stack of coloured
//! segments, bottom up. Where one segment ends inside a cell, the cell is a
//! lower eighth block in that segment's colour on the next one's colour, so
//! the boundary is as sharp as the bars' tops.

use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};

/// Lower blocks by height in eighths, 1 to 7 (8 is `█`).
const LOWER: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

pub struct StackedBars<'a> {
    /// One stack a column, left to right: (value, colour) bottom up.
    pub columns: &'a [Vec<(f64, Color)>],
    /// The value at the top of the area.
    pub max: f64,
}

/// The colour at each eighth of a column, bottom up.
fn eighths(stack: &[(f64, Color)], max: f64, height: u16) -> Vec<Option<Color>> {
    let total = usize::from(height) * 8;
    let mut out = vec![None; total];
    if max <= 0.0 {
        return out;
    }
    let mut sum = 0.0;
    let mut from = 0;
    for &(value, colour) in stack {
        if value.is_nan() || value <= 0.0 {
            continue;
        }
        sum += value;
        let mut top = ((sum / max) * total as f64)
            .round()
            .clamp(0.0, total as f64) as usize;
        // Something is never nothing: the first eighth shows it.
        if top == 0 {
            top = 1;
        }
        for slot in out.iter_mut().take(top).skip(from) {
            *slot = Some(colour);
        }
        from = from.max(top);
    }
    out
}

impl Widget for StackedBars<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        for (x, stack) in self
            .columns
            .iter()
            .enumerate()
            .take(usize::from(area.width))
        {
            let column = eighths(stack, self.max, area.height);
            for (row, cell) in column.chunks(8).enumerate() {
                let Some(lower) = cell[0] else { break };
                let filled = cell.iter().take_while(|c| **c == Some(lower)).count();
                let y = area.bottom() - 1 - row as u16;
                let target = &mut buf[(area.x + x as u16, y)];
                target.set_symbol(LOWER[filled]).set_fg(lower);
                if filled < 8 {
                    if let Some(upper) = cell[7] {
                        target.set_bg(upper);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(columns: &[Vec<(f64, Color)>], max: f64, height: u16) -> Buffer {
        let area = Rect::new(0, 0, columns.len() as u16, height);
        let mut buf = Buffer::empty(area);
        StackedBars { columns, max }.render(area, &mut buf);
        buf
    }

    fn symbols(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn bars_rise_by_eighths() {
        let red = Color::Red;
        let buf = draw(
            &[
                vec![(1.0, red)],
                vec![(3.0, red)],
                vec![(8.0, red)],
                vec![(16.0, red)],
                vec![],
                vec![(0.01, red)],
            ],
            16.0,
            2,
        );
        assert_eq!(symbols(&buf), vec!["   █  ", "▁▃██ ▁"]);
    }

    #[test]
    fn a_boundary_inside_a_cell_takes_both_colours() {
        let (red, blue) = (Color::Red, Color::Blue);
        // Red up to 3/8 of the cell, blue to the top of it.
        let buf = draw(&[vec![(3.0, red), (5.0, blue)]], 8.0, 1);
        let cell = &buf[(0, 0)];
        assert_eq!(cell.symbol(), "▃");
        assert_eq!(cell.fg, red);
        assert_eq!(cell.bg, blue);

        // Two cells: red fills the first, blue starts the second.
        let buf = draw(&[vec![(8.0, red), (4.0, blue)]], 16.0, 2);
        assert_eq!(buf[(0, 1)].symbol(), "█");
        assert_eq!(buf[(0, 1)].fg, red);
        assert_eq!(buf[(0, 0)].symbol(), "▄");
        assert_eq!(buf[(0, 0)].fg, blue);
        assert_eq!(buf[(0, 0)].bg, Color::Reset);
    }
}
