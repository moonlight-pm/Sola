//! A pane's scrollback, from tmux.
//!
//! Our grid's scrollback is only what tmux forwards: a line scrolled off
//! the top of the outer screen. tmux does not forward every line. When a
//! program writes more than a screen at once (Antigravity reprinting its
//! transcript, a long tool output expanding), tmux scrolls the outer screen
//! once and repaints it, and the lines in between never reach us. tmux's
//! own history has them all. So when the wheel leaves the bottom, the pane
//! asks tmux for its history ([`crate::tmux::capture_history`]), parses it
//! off the UI thread ([`History::parse`]) and puts it above the screen
//! ([`History::replace`]).

use std::sync::Arc;

use alacritty_terminal::event::{EventListener, VoidListener};
use alacritty_terminal::grid::{Dimensions, Row, Scroll};
use alacritty_terminal::index::Line;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

/// What tmux keeps above a pane's screen, as grid rows `cols` wide.
pub struct History {
    cols: usize,
    rows: Vec<Row<Cell>>,
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "History({} rows of {})", self.rows.len(), self.cols)
    }
}

/// A grid size, for a scratch grid.
struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// [`History::parse`] of what `capture` brings (tmux's history, here or on
/// a host), `cols` wide, off the UI thread.
pub async fn fetch(
    cols: usize,
    capture: impl FnOnce() -> Result<String, String> + Send + 'static,
) -> Result<Arc<History>, String> {
    tokio::task::spawn_blocking(move || capture().map(|text| Arc::new(History::parse(&text, cols))))
        .await
        .map_err(|e| format!("history capture: {e}"))?
}

impl History {
    /// `capture-pane -e` lines (colors and all) as rows `cols` wide. A line
    /// wider than that wraps, as it would on the screen.
    pub fn parse(text: &str, cols: usize) -> Self {
        let cols = cols.max(1);
        // One row of screen: each line rolls into the scratch grid's history.
        let mut term = Term::new(Config::default(), &Size { cols, rows: 1 }, VoidListener);
        let mut processor: Processor<StdSyncHandler> = Processor::new();
        for line in text.lines() {
            processor.advance(&mut term, line.as_bytes());
            processor.advance(&mut term, b"\r\n");
        }
        let grid = term.grid();
        let rows = (1..=grid.history_size()).rev().map(|i| grid[Line(-(i as i32))].clone()).collect();
        Self { cols, rows }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Puts these rows above `term`'s screen in place of what was there.
    /// The screen stays as it is, and so does how far up it is scrolled;
    /// a selection goes, since what it covered may have moved. False, and
    /// nothing changed, when the grid is no longer these rows' width.
    pub fn replace<L: EventListener>(&self, term: &mut Term<L>) -> bool {
        let grid = term.grid_mut();
        if grid.columns() != self.cols {
            return false;
        }
        let offset = grid.display_offset();
        let lines = grid.screen_lines();
        let screen: Vec<Row<Cell>> = (0..lines).map(|i| grid[Line(i as i32)].clone()).collect();
        grid.clear_history();
        // A screenful at a time: write them at the top, then scroll them off
        // into history, oldest first.
        for chunk in self.rows.chunks(lines) {
            for (i, row) in chunk.iter().enumerate() {
                grid[Line(i as i32)] = row.clone();
            }
            grid.scroll_up(&(Line(0)..Line(lines as i32)), chunk.len());
        }
        for (i, row) in screen.into_iter().enumerate() {
            grid[Line(i as i32)] = row;
        }
        grid.scroll_display(Scroll::Delta(offset as i32));
        term.selection = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::Column;

    fn text_of(row: &Row<Cell>) -> String {
        let s: String = (0..row.len()).map(|c| row[Column(c)].c).collect();
        s.trim_end().to_string()
    }

    fn scratch(cols: usize, rows: usize) -> (Term<VoidListener>, Processor<StdSyncHandler>) {
        let mut term = Term::new(Config::default(), &Size { cols, rows }, VoidListener);
        // As a pane's grid is: on the alternate screen, with a history.
        let mut processor: Processor<StdSyncHandler> = Processor::new();
        processor.advance(&mut term, b"\x1b[?1049h");
        term.grid_mut().update_history(1000);
        (term, processor)
    }

    fn history_lines<L: EventListener>(term: &Term<L>) -> Vec<String> {
        let grid = term.grid();
        (1..=grid.history_size()).rev().map(|i| text_of(&grid[Line(-(i as i32))])).collect()
    }

    fn screen_lines<L: EventListener>(term: &Term<L>) -> Vec<String> {
        let grid = term.grid();
        (0..grid.screen_lines()).map(|i| text_of(&grid[Line(i as i32)])).collect()
    }

    #[test]
    fn tmux_lines_become_rows_with_their_colors() {
        let h = History::parse("one\n\x1b[31mred\x1b[39m\n\nlast\n", 10);
        assert_eq!(h.len(), 4);
        assert_eq!(text_of(&h.rows[0]), "one");
        assert_eq!(text_of(&h.rows[2]), "", "an empty line is a row");
        assert_eq!(text_of(&h.rows[3]), "last");
        use alacritty_terminal::vte::ansi::{Color, NamedColor};
        assert_eq!(h.rows[1][Column(0)].fg, Color::Named(NamedColor::Red));
        assert_eq!(h.rows[0][Column(0)].fg, Color::Named(NamedColor::Foreground));
    }

    #[test]
    fn a_long_line_wraps_to_the_width() {
        let h = History::parse("abcdefgh\n", 5);
        assert_eq!(h.rows.iter().map(text_of).collect::<Vec<_>>(), ["abcde", "fgh"]);
        assert!(History::parse("", 5).is_empty());
    }

    /// What tmux does with a burst: scroll once and repaint. Lines 3 to 6
    /// never reached the grid; tmux's history puts them back, and the screen
    /// is left as it was.
    #[test]
    fn tmux_history_fills_what_the_grid_missed() {
        let (mut term, mut p) = scratch(10, 3);
        p.advance(&mut term, b"line-1\r\nline-2\r\nline-3");
        // Scroll the whole screen once, then repaint with the burst's end.
        p.advance(&mut term, b"\x1b[3S\x1b[Hline-7\x1b[K\r\nline-8\x1b[K\r\n> \x1b[K");
        assert_eq!(history_lines(&term), ["line-1", "line-2", "line-3"]);
        let screen = screen_lines(&term);
        term.selection = Some(alacritty_terminal::selection::Selection::new(
            alacritty_terminal::selection::SelectionType::Simple,
            alacritty_terminal::index::Point::new(Line(0), Column(0)),
            alacritty_terminal::index::Side::Left,
        ));

        let tmux: String = (1..=6).map(|i| format!("line-{i}\n")).collect();
        assert!(History::parse(&tmux, 10).replace(&mut term));
        assert_eq!(
            history_lines(&term),
            ["line-1", "line-2", "line-3", "line-4", "line-5", "line-6"]
        );
        assert_eq!(screen_lines(&term), screen);
        assert!(term.selection.is_none());
    }

    #[test]
    fn it_keeps_how_far_up_you_are() {
        let (mut term, mut p) = scratch(10, 2);
        p.advance(&mut term, b"a\r\nb\r\nc\r\nd");
        term.scroll_display(Scroll::Delta(1));
        let tmux: String = (1..=5).map(|i| format!("h{i}\n")).collect();
        assert!(History::parse(&tmux, 10).replace(&mut term));
        assert_eq!(term.grid().display_offset(), 1);
        assert_eq!(history_lines(&term).len(), 5);
    }

    #[test]
    fn another_width_changes_nothing() {
        let (mut term, mut p) = scratch(10, 2);
        p.advance(&mut term, b"a\r\nb\r\nc");
        assert!(!History::parse("x\n", 12).replace(&mut term));
        assert_eq!(history_lines(&term), ["a"]);
    }
}
