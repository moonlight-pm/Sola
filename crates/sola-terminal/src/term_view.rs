//! Task 2.5 — the live terminal canvas renderer.
//!
//! [`TermView`] is an iced [`canvas::Program`] built fresh each frame from the
//! active tab's shared `Term` handle. It renders the renderable grid:
//! batched background fills, per-cell glyphs, the cursor, and an existing
//! selection. Geometry is cached in `App`'s [`canvas::Cache`] and invalidated
//! on PTY output (see `main.rs`), so a redraw only happens when the grid
//! actually changed — this is what kept the spike at ~0.12 ms/frame.
//!
//! Hot path:
//! 1. On cache miss: briefly lock the term, snapshot cells/selection/urls,
//!    **drop the lock**, then paint. Holding `FairMutex` across `fill_text`
//!    starved the PTY reader under mouse-mode TUI scroll storms.
//! 2. Cursor is an **uncached** second geometry so blink does not invalidate
//!    the grid cache.

use std::cell::Cell as StdCell;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use iced::advanced::mouse::click;
use iced::widget::canvas::{self, Event, Frame, Geometry, Path, Stroke, Text};
use iced::widget::text::{LineHeight, Shaping};
use iced::{Color, Font, Point, Rectangle, Renderer, Size, Theme, keyboard, mouse};

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{RenderableContent, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Rgb};

use crate::emulator::{self, CursorSnap, Listener};
use crate::input::{self, LeftStep, Mods, WheelAction};
use crate::links::{self, UrlSpan}; // UrlSpan: draw_url_underline (rate-limited pass TBD)
use crate::perf;
use crate::sel_follow;
use sola_kit::fonts;

/// Raw cell captured under the term lock (no colour resolution — that runs
/// after the lock is dropped so a 12k-cell grid doesn't stall the PTY reader).
#[derive(Clone, Copy)]
struct RawCell {
    /// Visible row (0-based in the viewport).
    line: i32,
    /// Absolute buffer line (`display_iter` point). Selection `contains`
    /// uses this so the wash stays on the same glyphs when the viewport
    /// scrolls via `display_offset`.
    buf_line: i32,
    col: usize,
    c: char,
    fg: AnsiColor,
    bg: AnsiColor,
    flags: Flags,
}

/// Padding around the grid, in px. Matches the spike.
const PAD: f32 = 6.0;

/// Per-cell geometry for the monospace grid.
///
/// `cell_w`/`cell_h` are the advance box of one cell; `font_size` is the glyph
/// point size fed to `fill_text`. The dimensions are derived from the font's
/// real metrics via [`CellMetrics::for_font`] so the grid box always
/// matches the glyphs that fill it — a mismatch here reads as uneven kerning.
#[derive(Debug, Clone, Copy)]
pub struct CellMetrics {
    pub cell_w: f32,
    pub cell_h: f32,
    pub font_size: f32,
}

impl CellMetrics {
    /// Derive cell geometry from a glyph point size and the active mono font's
    /// real metrics (`sola_kit::fonts::mono_metrics()` reads them off the TTF),
    /// snapping to integer pixels so glyphs land on the grid crisply (fractional
    /// cell origins rasterize unevenly). The advance/line ratios are NO LONGER
    /// hardcoded to JetBrains Mono — they come from whatever family `mono()`
    /// currently resolves to, so changing the kit's mono font reshapes the cell
    /// box to match. The JetBrains Mono ratios survive only as
    /// [`FontMetrics::default`], the fallback when the font can't be parsed.
    pub fn for_font(px: f32, m: sola_kit::fonts::FontMetrics) -> Self {
        Self {
            cell_w: (m.advance_per_em * px).round().max(1.0),
            // ceil for height so descenders never clip when the ratio lands
            // just over an integer.
            cell_h: (m.line_per_em * px).ceil().max(1.0),
            font_size: px,
        }
    }
}

impl Default for CellMetrics {
    fn default() -> Self {
        // 15px with the JetBrains Mono fallback ratios gives an exact integer
        // advance: 0.6·15 = 9.0, and 1.32·15 = 19.8 → 20. cell_w=9 is what the
        // layout already assumes when no font has been resolved yet.
        Self::for_font(15.0, sola_kit::fonts::FontMetrics::default())
    }
}

/// Columns and rows that fit a pane of `size` at the given cell metrics.
///
/// `floor((w - 2·PAD) / cell_w)` × `floor((h - 2·PAD) / cell_h)`, clamped to
/// ≥ 1 in each axis. Task 2.6 calls this from the resize path; Task 2.5 keeps
/// the default 80×24 grid (no resize wired yet).
pub fn cols_rows_for(size: iced::Size, metrics: CellMetrics) -> (u16, u16) {
    let usable_w = (size.width - PAD * 2.0).max(0.0);
    let usable_h = (size.height - PAD * 2.0).max(0.0);
    let cols = (usable_w / metrics.cell_w).floor().max(1.0) as u16;
    let rows = (usable_h / metrics.cell_h).floor().max(1.0) as u16;
    (cols, rows)
}

/// The height that holds `rows` rows: [`cols_rows_for`]'s inverse.
pub fn height_for(rows: u16, metrics: CellMetrics) -> f32 {
    f32::from(rows) * metrics.cell_h + PAD * 2.0
}

/// Map a pixel position inside the canvas to a visible grid cell `(col, row)`.
///
/// Inverse of [`TermView::cell_xy`]: subtract the padding, divide by the cell
/// advance, floor, and clamp into `0..cols` / `0..rows`. Both axes clamp so a
/// drag that leaves the pane still resolves to an edge cell (matches how
/// terminals extend a selection past the grid border). Returns visible-grid
/// coordinates — [`viewport_cell_to_point`] maps those onto buffer space.
pub fn pixel_to_cell(x: f32, y: f32, metrics: CellMetrics, cols: u16, rows: u16) -> (usize, usize) {
    let col = ((x - PAD) / metrics.cell_w).floor();
    let row = ((y - PAD) / metrics.cell_h).floor();
    let col = col.max(0.0) as usize;
    let row = row.max(0.0) as usize;
    let col = col.min(cols.saturating_sub(1) as usize);
    let row = row.min(rows.saturating_sub(1) as usize);
    (col, row)
}

/// Which half of a cell the pixel `x` falls in — the selection `Side`.
///
/// Left half → `Side::Left` (caret before the glyph), right half → `Side::Right`
/// (caret after it). alacritty uses this to decide whether the cell under the
/// cursor is included in a `Simple` selection.
pub fn cell_side(x: f32, col: usize, metrics: CellMetrics) -> Side {
    let cell_start = PAD + col as f32 * metrics.cell_w;
    if x - cell_start < metrics.cell_w * 0.5 {
        Side::Left
    } else {
        Side::Right
    }
}

/// Lines of scrollback travel per wheel notch (matches alacritty's default).
const WHEEL_LINES_PER_NOTCH: f32 = 3.0;

/// Convert an iced wheel delta into a signed scrollback line count, where a
/// POSITIVE result scrolls UP into history (matching [`Scroll::Delta`]).
///
/// iced forwards the platform's raw wheel sign: a positive `y` means the wheel
/// was pushed up (toward older content). Line deltas (mice) are scaled by
/// [`WHEEL_LINES_PER_NOTCH`]; pixel deltas (touchpads) are divided by the cell
/// height so one cell of travel scrolls one row. Sub-row pixel deltas round to
/// zero and are ignored by the caller.
fn wheel_lines(delta: mouse::ScrollDelta, cell_h: f32) -> i32 {
    let raw = match delta {
        mouse::ScrollDelta::Lines { y, .. } => y * WHEEL_LINES_PER_NOTCH,
        mouse::ScrollDelta::Pixels { y, .. } => {
            if cell_h > 0.0 {
                y / cell_h
            } else {
                0.0
            }
        }
    };
    raw.round() as i32
}

/// Map a visible-grid cell `(col, row)` to a buffer [`GridPoint`].
///
/// The visible grid is the window into the scrollback at the current
/// `display_offset`: visible row 0 is buffer line `-display_offset`. This is the
/// inverse of the renderer's `vis = buf_line + display_offset`, and mirrors
/// alacritty's own `viewport_to_point`. Selections are stored in BUFFER
/// coordinates, so this MUST be applied or the selection drifts by
/// `display_offset` rows whenever the grid is scrolled.
pub fn viewport_cell_to_point(col: usize, row: usize, display_offset: usize) -> GridPoint {
    GridPoint::new(Line(row as i32 - display_offset as i32), Column(col))
}

/// Map an absolute buffer line (as yielded by `display_iter`, negative for
/// lines scrolled up into history) to its 0-based VISIBLE row, given the
/// current `display_offset`. This is the line term's inverse of
/// [`viewport_cell_to_point`]: the renderer positions every cell and the cursor
/// at `buffer_line + display_offset`, so a scrolled-up viewport shifts history
/// down into view and pushes the live bottom rows off-screen. Without this the
/// engine's `display_iter` (which already yields the scrolled window) draws at
/// negative y and the bottom rows blank out.
fn visible_row(buffer_line: i32, display_offset: usize) -> i32 {
    buffer_line + display_offset as i32
}

/// The 16/256-colour table + the named defaults the embedder supplies.
///
/// `renderable_content().colors` is `&Colors([Option<Rgb>; …])` and every
/// entry is `None` by default — alacritty ships NO palette, so this struct is
/// the source of truth for colour resolution.
///
/// [`Palette::default`] is the built-in dark theme, used as the FALLBACK before
/// any bus theme arrives. [`Palette::from_kit_theme`] (Task 4.4) derives the
/// live palette from the kit/bus theme so the terminal matches the rest of
/// Sola and updates on `Topic::Theme`. Only the 16-entry ANSI table plus the
/// `fg`/`bg`/`cursor`/`selection` defaults are themed — truecolor
/// (`Color::Spec`) and `Color::Indexed` cells still resolve literally in
/// [`Palette::resolve`].
#[derive(Debug, Clone)]
pub struct Palette {
    /// Default foreground (NamedColor::Foreground / unset fg).
    pub fg: Color,
    /// Default background (NamedColor::Background / unset bg).
    pub bg: Color,
    /// Block-cursor colour.
    pub cursor: Color,
    /// Selection highlight background (neon accent wash over the grid).
    pub selection: Color,
    /// The 16 ANSI base colours (0..=7 normal, 8..=15 bright).
    pub ansi: [Color; 16],
}

/// Grid selection overlay. Full-chroma kit accent at this alpha — mixing
/// neon toward black is the muddy dark cyan we dropped; overlaying it
/// keeps the wash neon and scannable on ANSI cells.
const SELECTION_WASH_ALPHA: f32 = 0.55;

impl Default for Palette {
    fn default() -> Self {
        let accent = sola_kit::theme::parse(sola_kit::theme::hex::ACCENT);
        Self {
            bg: rgb(0x0a, 0x0c, 0x10),
            fg: rgb(0xc8, 0xcd, 0xd6),
            // Deep gold block cursor — fixed, not theme-derived, so it stays a
            // warm gold (never brown) on any palette. See `from_kit_theme`.
            cursor: rgb(0xff, 0xb8, 0x00),
            selection: with_alpha(accent, SELECTION_WASH_ALPHA),
            ansi: [
                rgb(0x00, 0x00, 0x00), // 0  black
                rgb(0xcc, 0x33, 0x33), // 1  red
                rgb(0x33, 0xaa, 0x33), // 2  green
                rgb(0xcc, 0xaa, 0x33), // 3  yellow
                rgb(0x33, 0x66, 0xcc), // 4  blue
                rgb(0xaa, 0x33, 0xaa), // 5  magenta
                rgb(0x33, 0xaa, 0xaa), // 6  cyan
                rgb(0xcc, 0xcc, 0xcc), // 7  white
                rgb(0x55, 0x55, 0x55), // 8  bright black
                rgb(0xff, 0x55, 0x55), // 9  bright red
                rgb(0x55, 0xff, 0x55), // 10 bright green
                rgb(0xff, 0xff, 0x55), // 11 bright yellow
                rgb(0x55, 0x88, 0xff), // 12 bright blue
                rgb(0xff, 0x55, 0xff), // 13 bright magenta
                rgb(0x55, 0xff, 0xff), // 14 bright cyan
                rgb(0xff, 0xff, 0xff), // 15 bright white
            ],
        }
    }
}

impl Palette {
    /// Derive the terminal palette from the kit's theme [`Atoms`] (the bus
    /// theme's colour tokens, read via `sola_kit::theme::atoms_from_bus_theme`).
    ///
    /// We source from `Atoms` rather than the resulting `iced::Theme`'s
    /// `extended_palette()` because `Atoms` carries every semantic token we
    /// need directly — `warning` (which iced's reduced `Extended` palette does
    /// not surface as a distinct slot), `accent`, all four background tiers
    /// (`bg`/`bg_raised`/`bg_hover`/`border`), `fg`, and `fg_muted` — with no
    /// lossy derivation. It is also a pure value, so the mapping is trivially
    /// unit-testable.
    ///
    /// ## Mapping
    ///
    /// | terminal slot      | kit atom                                  |
    /// | ------------------ | ----------------------------------------- |
    /// | default bg         | `bg` (bg-primary)                         |
    /// | default fg         | `fg` (text-primary)                       |
    /// | cursor             | fixed gold (`#ffb800`)                    |
    /// | selection bg       | `accent` @ 55% alpha (neon wash)          |
    ///
    /// ### ANSI table (0..=7 normal, 8..=15 bright)
    ///
    /// | idx | name           | source                                   |
    /// | --- | -------------- | ---------------------------------------- |
    /// | 0   | black          | `bg_hover` (darkest visible bg tier)     |
    /// | 1   | red            | `danger`                                 |
    /// | 2   | green          | `success`                                |
    /// | 3   | yellow         | `warning`                                |
    /// | 4   | blue           | `accent`                                 |
    /// | 5   | magenta        | standard `#aa33aa` (no kit atom)         |
    /// | 6   | cyan           | standard `#33aaaa` (no kit atom)         |
    /// | 7   | white          | `fg_muted` (muted light grey)            |
    /// | 8   | bright black   | mix(`bg_hover`, `fg_muted`) — a grey     |
    /// | 9   | bright red     | lighten(`danger`)                        |
    /// | 10  | bright green   | lighten(`success`)                       |
    /// | 11  | bright yellow  | lighten(`warning`)                       |
    /// | 12  | bright blue    | lighten(`accent`)                        |
    /// | 13  | bright magenta | lighten standard magenta                 |
    /// | 14  | bright cyan    | lighten standard cyan                    |
    /// | 15  | bright white   | `fg` (full foreground)                   |
    ///
    /// The four semantic ANSI slots (red/green/yellow/blue) are kept true to
    /// their meaning so `ls --color`, `git`, and `btop` read correctly; the two
    /// hueless kit-less slots (magenta/cyan) keep tasteful standard values. Each
    /// bright variant is a lightened version of its normal counterpart, so the
    /// bright row is always visibly brighter.
    pub fn from_kit_theme(atoms: &sola_kit::theme::Atoms) -> Self {
        // Standard magenta/cyan — the kit has no atom for these hues, so we
        // keep recognisable values rather than inventing a tint.
        let magenta = rgb(0xaa, 0x33, 0xaa);
        let cyan = rgb(0x33, 0xaa, 0xaa);
        // The light theme (Settings → Appearance → Light): black is dark
        // and white light, as light terminal schemes have them, so black
        // text still reads on the light ground.
        let light = sola_kit::components::style::relative_luminance(atoms.bg) > 0.5;
        let (black, white) = if light {
            (atoms.fg_muted, atoms.bg_hover)
        } else {
            (atoms.bg_hover, atoms.fg_muted)
        };
        Self {
            bg: atoms.bg,
            fg: atoms.fg,
            // Fixed deep gold, independent of the theme accent — a warm gold
            // cursor reads clearly on every palette and never muddies to
            // brown; darker on the light theme.
            cursor: if light {
                rgb(0xc9, 0x8a, 0x00)
            } else {
                rgb(0xff, 0xb8, 0x00)
            },
            // Neon accent wash — not the graphite `selection` atom (UI rows)
            // and not a darkened-cyan mix of that neon toward black.
            selection: with_alpha(atoms.accent, SELECTION_WASH_ALPHA),
            ansi: [
                black,                                    // 0  black
                atoms.danger,                             // 1  red
                atoms.success,                            // 2  green
                atoms.warning,                            // 3  yellow
                atoms.accent,                             // 4  blue
                magenta,                                  // 5  magenta
                cyan,                                     // 6  cyan
                white,                                    // 7  white
                mix(black, white, 0.5),                   // 8  bright black
                lighten(atoms.danger),                    // 9  bright red
                lighten(atoms.success),                   // 10 bright green
                lighten(atoms.warning),                   // 11 bright yellow
                lighten(atoms.accent),                    // 12 bright blue
                lighten(magenta),                         // 13 bright magenta
                lighten(cyan),                            // 14 bright cyan
                atoms.fg,                                 // 15 bright white
            ],
        }
    }

    /// Resolve an alacritty cell colour to an iced `Color`.
    ///
    /// `colors` is the live (mostly-`None`) embedder palette from
    /// `renderable_content`; a `Some` entry there wins (apps can override the
    /// palette via OSC 4), otherwise we fall back to our own table.
    fn resolve(&self, color: AnsiColor, colors: &Colors) -> Color {
        match color {
            AnsiColor::Spec(rgb) => rgb_to_iced(rgb),
            AnsiColor::Named(named) => {
                if let Some(rgb) = colors[named] {
                    return rgb_to_iced(rgb);
                }
                match named {
                    NamedColor::Foreground => self.fg,
                    NamedColor::Background => self.bg,
                    NamedColor::Cursor => self.cursor,
                    // The 16 base/bright names map onto our ANSI table by their
                    // `NamedColor as usize` index (0..=15). Discriminants are
                    // exactly 0..=15 so the cast is always safe.
                    NamedColor::Black => self.indexed(0),
                    NamedColor::Red => self.indexed(1),
                    NamedColor::Green => self.indexed(2),
                    NamedColor::Yellow => self.indexed(3),
                    NamedColor::Blue => self.indexed(4),
                    NamedColor::Magenta => self.indexed(5),
                    NamedColor::Cyan => self.indexed(6),
                    NamedColor::White => self.indexed(7),
                    NamedColor::BrightBlack => self.indexed(8),
                    NamedColor::BrightRed => self.indexed(9),
                    NamedColor::BrightGreen => self.indexed(10),
                    NamedColor::BrightYellow => self.indexed(11),
                    NamedColor::BrightBlue => self.indexed(12),
                    NamedColor::BrightMagenta => self.indexed(13),
                    NamedColor::BrightCyan => self.indexed(14),
                    NamedColor::BrightWhite => self.indexed(15),
                    // Dim* / BrightForeground / DimForeground: alacritty 0.26
                    // doesn't route these into cell colours, but their
                    // discriminants (259+) would truncate badly under `as u8`.
                    // Return the default foreground as a safe, visible fallback.
                    _ => self.fg,
                }
            }
            AnsiColor::Indexed(idx) => {
                if let Some(rgb) = colors[idx as usize] {
                    return rgb_to_iced(rgb);
                }
                self.indexed(idx)
            }
        }
    }

    /// xterm 256-colour resolution: 0..=15 from our ANSI table, 16..=231 from
    /// the 6×6×6 cube, 232..=255 from the grayscale ramp.
    fn indexed(&self, idx: u8) -> Color {
        let i = idx as usize;
        if i < 16 {
            return self.ansi[i];
        }
        if i < 232 {
            let i = i - 16;
            let r = (i / 36) as u8;
            let g = ((i / 6) % 6) as u8;
            let b = (i % 6) as u8;
            let conv = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            return rgb(conv(r), conv(g), conv(b));
        }
        let v = 8 + (i - 232) as u8 * 10;
        rgb(v, v, v)
    }
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgb8(r, g, b)
}

fn rgb_to_iced(rgb: Rgb) -> Color {
    Color::from_rgb8(rgb.r, rgb.g, rgb.b)
}

/// Return `c` with its alpha channel replaced. Used for the selection wash so
/// the highlight blends over whatever sits beneath it (works on light and dark
/// themes alike) rather than a flat opaque fill.
fn with_alpha(c: Color, a: f32) -> Color {
    Color { a, ..c }
}

/// Linear blend of two colours: `t=0` → `a`, `t=1` → `b`. Alpha follows the
/// same interpolation. Kept channel-space (not gamma-correct) — good enough for
/// deriving a tasteful in-between grey for ANSI "bright black".
fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: f32, y: f32| x + (y - x) * t;
    Color {
        r: lerp(a.r, b.r),
        g: lerp(a.g, b.g),
        b: lerp(a.b, b.b),
        a: lerp(a.a, b.a),
    }
}

/// Lighten a colour toward white by ~45%, giving each "bright" ANSI variant a
/// visibly brighter version of its normal counterpart while preserving hue.
fn lighten(c: Color) -> Color {
    mix(c, Color::WHITE, 0.45)
}

/// Dim a colour for the `DIM` flag (alacritty's faint attribute) — scale
/// toward black at ~2/3 intensity.
fn dim(c: Color) -> Color {
    Color {
        r: c.r * 0.66,
        g: c.g * 0.66,
        b: c.b * 0.66,
        a: c.a,
    }
}

/// The live terminal canvas program.
///
/// Built fresh in `App::view` each frame: the term handle and metrics are
/// cheap to copy, but the [`canvas::Cache`] and [`Palette`] are borrowed from
/// `App` so cached geometry persists across frames and the palette has one
/// owner (Task 4.4's edit point).
pub struct TermView<'a, Message> {
    pub term: Arc<FairMutex<Term<Listener>>>,
    /// Lock-free cursor position (updated by the PTY reader). Overlay paint
    /// must never lock `term` — see [`CursorSnap`].
    pub cursor_snap: Arc<RwLock<CursorSnap>>,
    /// Committed selection follow-state (TUI CUP-rewrites). Shared with
    /// the pane's [`emulator::Emulator`].
    pub selection_track: Arc<Mutex<sel_follow::Track>>,
    pub cache: &'a canvas::Cache,
    pub palette: &'a Palette,
    pub metrics: CellMetrics,
    /// Blink phase for the block cursor: `true` draws it, `false` hides it.
    /// `App` toggles this on a timer and clears the cache so the cursor
    /// appears/disappears between frames. Only honoured for the active pane.
    pub cursor_on: bool,
    /// Whether this pane is the focused one. The active pane gets the
    /// blinking filled block; inactive panes (other split panes) get a
    /// static hollow block — outline only, no fill, no blink.
    pub active: bool,
    /// Message emitted whenever a mouse interaction mutates `term.selection`
    /// (start / extend / clear). `App` handles it by clearing the geometry
    /// cache so the highlight re-renders. Cloned, so cheap variants only.
    pub on_select: Message,
    /// Message emitted whenever the mouse wheel changes the grid's display
    /// offset (scrollback). `App` handles it the same way as `on_select` —
    /// clearing the geometry cache so the new viewport repaints.
    pub on_scroll: Message,
    /// Emitted in place of `on_scroll` when the wheel leaves the bottom, for
    /// a pane whose scrollback tmux keeps whole: `App` clears the cache as
    /// for `on_scroll`, and refills the scrollback from tmux
    /// ([`crate::history`]). Receives the upward lines that could not yet be
    /// applied because the local grid had too little history, so `App` can
    /// scroll by them once tmux's history lands. `None`: scrollback is only
    /// our grid's.
    pub on_history: Option<Box<dyn Fn(i32) -> Message + 'a>>,
    /// Builds the message that opens a URL in the default browser. Fired on a
    /// plain left-click (no drag) over a detected link.
    pub on_open_url: Box<dyn Fn(String) -> Message + 'a>,
    /// Builds the message that forwards encoded mouse-wheel bytes to this
    /// pane's PTY, used when a mouse-tracking app (e.g. Claude Code) has the
    /// wheel and should scroll its own content instead of our scrollback.
    /// `App` writes the bytes to the pane's backend. Called at most once per
    /// wheel event, so it captures the pane id rather than being a plain
    /// message like `on_scroll`.
    pub on_wheel_pty: Box<dyn Fn(Vec<u8>) -> Message + 'a>,
    /// Builds the message that writes left-button reports to this pane's PTY,
    /// while the program in the pane reports the mouse. `App` writes the
    /// bytes and clears the pane's geometry cache, since a press that goes to
    /// the program also drops our own selection.
    pub on_mouse_pty: Box<dyn Fn(Vec<u8>) -> Message + 'a>,
    /// Builds the message that asks for the desk menu at a right-click,
    /// at the click in the window's logical pixels (`sola_kit::desk_menu`).
    /// Not while the program in the pane reports the mouse: the click is
    /// its own then.
    pub on_desk_menu: Box<dyn Fn(Point) -> Message + 'a>,
}

#[derive(Default)]
pub struct SelState {
    dragging: bool,
    /// Whether the current drag has actually extended past its origin cell.
    /// A press+release with no movement is a plain click → clear selection
    /// (or open a pending URL).
    moved: bool,
    /// Latest keyboard modifiers, tracked from `ModifiersChanged`. A
    /// Shift+left-click reads this to *extend* the current selection instead of
    /// starting a new one — the canvas sees every event, so it stays live.
    modifiers: keyboard::Modifiers,
    /// Previous left-press, for double/triple-click detection. `mouse::Click`
    /// owns the timing + proximity thresholds; we just thread the last one
    /// back in. Double-click selects the word (semantic) under the pointer,
    /// triple selects the line.
    last_click: Option<click::Click>,
    /// URL under the pointer at press time. If the press releases without a
    /// drag, we open it; if the pointer moves, we promote to a normal
    /// selection instead (so drag-select still works over links).
    pending_url: Option<String>,
    /// Buffer point + side of the press that armed `pending_url`, used when a
    /// drag cancels the open and starts a selection from that origin.
    pending_origin: Option<(GridPoint, Side)>,
    /// Canvas-local press position for the pending URL open. A drag only
    /// cancels the open once the pointer moves past
    /// [`LINK_DRAG_SLOP_PX`] — platforms often emit a zero/subpixel
    /// `CursorMoved` on press that must not steal the click.
    pending_press_pos: Option<Point>,
    /// This gesture belongs to the program in the pane: it gets the press,
    /// the drag and the release, and our selection stays out of it. Decided
    /// at the press, so a mode change mid-gesture cannot split it.
    reporting: bool,
    /// The cell last reported, so a drag reports once per cell.
    last_cell: (u16, u16),
}

/// Pixel slop before a press-on-URL becomes a drag-select instead of an open.
const LINK_DRAG_SLOP_PX: f32 = 4.0;

/// Whether a left-press should *extend* the current selection (Shift held with
/// something already selected) rather than start a fresh one. Pulled out of the
/// event handler so the decision has a unit test without standing up a `Term`.
fn extends_selection(shift: bool, has_selection: bool) -> bool {
    shift && has_selection
}
/// Whether a right-click opens the desk menu: only while the program in the
/// pane has not asked for mouse reports.
pub fn opens_desk_menu(mode: TermMode) -> bool {
    !mode.intersects(TermMode::MOUSE_MODE)
}

/// Selection granularity for a fresh left-press, by click count: single =
/// character range, double = word (alacritty's semantic selection, which is
/// word-boundary aware — it stops at the configured separators, so it grabs a
/// whole token like a password or URL), triple = the whole line. Matches the
/// convention every terminal uses.
fn selection_type_for_click(kind: click::Kind) -> SelectionType {
    match kind {
        click::Kind::Single => SelectionType::Simple,
        click::Kind::Double => SelectionType::Semantic,
        click::Kind::Triple => SelectionType::Lines,
    }
}

impl<Message> TermView<'_, Message> {
    /// The grid's mode, and the 1-based cell a mouse report names for `pos`.
    /// One lock, so the two see the same screen.
    fn report_cell(&self, pos: Point) -> (TermMode, (u16, u16)) {
        let term = self.term.lock();
        let mode = *term.mode();
        let cols = term.columns() as u16;
        let rows = term.screen_lines() as u16;
        drop(term);
        let (col, row) = pixel_to_cell(pos.x, pos.y, self.metrics, cols, rows);
        (mode, (col as u16 + 1, row as u16 + 1))
    }

    /// Write reports to the pane, keeping the pointer either way.
    fn send_report(&self, bytes: Vec<u8>) -> canvas::Action<Message> {
        if bytes.is_empty() {
            return canvas::Action::capture();
        }
        canvas::Action::publish((self.on_mouse_pty)(bytes)).and_capture()
    }

    fn clear_selection(&self) {
        self.term.lock().selection = None;
        if let Ok(mut track) = self.selection_track.lock() {
            sel_follow::uncommit(&mut track);
        }
    }
}

impl<Message: Clone> canvas::Program<Message> for TermView<'_, Message> {
    type State = SelState;

    /// Mouse-driven selection + plain-click link open, or reports for a
    /// program that asked for the mouse.
    ///
    /// While the program in the pane reports the mouse, the left button is
    /// its own: it selects and copies by itself, and only it knows where its
    /// lines wrapped. Shift keeps the button for us. A plain click on a link
    /// still opens the link and the program never hears of it, so that press
    /// is held back until the pointer moves.
    ///
    /// - Left press on a URL (single click): arm a pending open; no selection
    ///   yet. Release without movement opens the URL; movement promotes the
    ///   press into a normal drag-select from the same origin.
    /// - Left press elsewhere: start a selection (simple/semantic/lines by
    ///   click count), Shift extends an existing one.
    /// - Cursor move while dragging: extend the selection.
    /// - Left release: disarm. Plain click with no pending URL clears selection.
    ///
    /// All term mutation happens under a brief lock that is released before
    /// returning — `draw` only locks inside its own `cache.draw` closure and
    /// iced never runs `draw` and `update` concurrently, so there's no
    /// re-entrancy with the render lock.
    fn update(
        &self,
        state: &mut SelState,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        // Track modifiers from keyboard events so a Shift-click can extend the
        // selection. Observe only — return `None` so other widgets still see it.
        if let Event::Keyboard(keyboard::Event::ModifiersChanged(mods)) = event {
            state.modifiers = *mods;
            return None;
        }
        let Event::Mouse(mouse_event) = event else {
            return None;
        };

        // Resolve a canvas-local pixel position to a BUFFER point under the
        // current scroll offset, plus the cell side the x falls in.
        let point_at = |pos: Point| -> (GridPoint, Side) {
            let term = self.term.lock();
            let cols = term.columns() as u16;
            let rows = term.screen_lines() as u16;
            let display_offset = term.grid().display_offset();
            drop(term);
            let (col, row) = pixel_to_cell(pos.x, pos.y, self.metrics, cols, rows);
            let side = cell_side(pos.x, col, self.metrics);
            (viewport_cell_to_point(col, row, display_offset), side)
        };

        match mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let Some(pos) = cursor.position_in(bounds) else {
                    return None;
                };
                // Count consecutive clicks (iced owns the timing + proximity
                // thresholds) so a double/triple-click can widen the grab.
                let click = click::Click::new(pos, mouse::Button::Left, state.last_click);
                state.last_click = Some(click);
                state.pending_url = None;
                state.pending_origin = None;
                state.pending_press_pos = None;

                let (point, side) = point_at(pos);
                let mods = Mods::from(state.modifiers);
                let (mode, cell) = self.report_cell(pos);
                state.reporting = input::reports_mouse(mode, mods);
                state.last_cell = cell;

                // Single-click on a URL: arm open-on-release. Double/triple
                // still select the word/line so the URL remains copyable.
                // Shift+click always extends selection (never opens). Ctrl or
                // Alt on a program's mouse is the program's (Claude Code opens
                // links on Ctrl+click itself).
                let program_chord = state.reporting && (mods.ctrl() || mods.alt());
                if matches!(click.kind(), click::Kind::Single)
                    && !state.modifiers.shift()
                    && !program_chord
                {
                    let term = self.term.lock();
                    let uri = links::url_at_point(&term, point);
                    drop(term);
                    if let Some(uri) = uri {
                        state.pending_url = Some(uri);
                        state.pending_origin = Some((point, side));
                        state.pending_press_pos = Some(pos);
                        state.dragging = true;
                        state.moved = false;
                        // Capture so the pointer stays ours through release;
                        // do not publish yet — nothing on screen changed.
                        return Some(canvas::Action::capture());
                    }
                }

                if state.reporting {
                    state.dragging = true;
                    state.moved = false;
                    self.clear_selection();
                    let press = input::left_report(mode, LeftStep::Press, mods, cell.0, cell.1);
                    return Some(self.send_report(press.unwrap_or_default()));
                }

                let mut term = self.term.lock();
                // Shift+click extends the existing selection from its original
                // anchor (`Selection::update` moves only the far end), so a
                // selection can grow past one viewport: select, scroll, then
                // Shift+click to continue. Otherwise start a fresh selection
                // whose granularity is set by the click count: single =
                // character, double = word, triple = line.
                let deliberate =
                    if extends_selection(state.modifiers.shift(), term.selection.is_some()) {
                        if let Some(sel) = term.selection.as_mut() {
                            sel.update(point, side);
                        }
                        if let Ok(mut track) = self.selection_track.lock() {
                            sel_follow::uncommit(&mut track);
                        }
                        true
                    } else {
                        let ty = selection_type_for_click(click.kind());
                        term.selection = Some(Selection::new(ty, point, side));
                        if let Ok(mut track) = self.selection_track.lock() {
                            sel_follow::begin(&term, &mut track);
                        }
                        // A word/line pick is deliberate — keep it on release. A
                        // single click that never drags stays a deselect.
                        !matches!(click.kind(), click::Kind::Single)
                    };
                drop(term);
                state.dragging = true;
                state.moved = deliberate;
                Some(canvas::Action::publish(self.on_select.clone()).and_capture())
            }
            mouse::Event::CursorMoved { .. } if state.dragging => {
                // Use the clamped in-bounds position so a drag past the edge
                // still extends to an edge cell.
                let pos = cursor.position_in(bounds).or_else(|| {
                    cursor
                        .position()
                        .map(|p| Point::new(p.x - bounds.x, p.y - bounds.y))
                })?;
                let (point, side) = point_at(pos);

                // Pending link open: ignore sub-slop jitter so a press still
                // opens on release. Past the slop → promote to drag-select.
                if state.pending_url.is_some() {
                    let origin_pos = state.pending_press_pos.unwrap_or(pos);
                    let dx = pos.x - origin_pos.x;
                    let dy = pos.y - origin_pos.y;
                    if dx * dx + dy * dy < LINK_DRAG_SLOP_PX * LINK_DRAG_SLOP_PX {
                        return Some(canvas::Action::capture());
                    }
                    let (origin, origin_side) =
                        state.pending_origin.take().unwrap_or((point, side));
                    state.pending_url = None;
                    state.pending_press_pos = None;
                    if state.reporting {
                        // A drag after all: the program gets the press it was
                        // spared, from where it happened.
                        let mods = Mods::from(state.modifiers);
                        let (mode, cell) = self.report_cell(pos);
                        let (col, row) = state.last_cell;
                        let mut bytes = input::left_report(mode, LeftStep::Press, mods, col, row)
                            .unwrap_or_default();
                        if cell != state.last_cell {
                            state.last_cell = cell;
                            bytes.extend(
                                input::left_report(mode, LeftStep::Drag, mods, cell.0, cell.1)
                                    .unwrap_or_default(),
                            );
                        }
                        self.clear_selection();
                        return Some(self.send_report(bytes));
                    }
                    let mut term = self.term.lock();
                    let mut sel = Selection::new(SelectionType::Simple, origin, origin_side);
                    sel.update(point, side);
                    term.selection = Some(sel);
                    if let Ok(mut track) = self.selection_track.lock() {
                        sel_follow::begin(&term, &mut track);
                    }
                    drop(term);
                    state.moved = true;
                    return Some(canvas::Action::publish(self.on_select.clone()).and_capture());
                }

                if state.reporting {
                    let (mode, cell) = self.report_cell(pos);
                    if cell == state.last_cell {
                        return Some(canvas::Action::capture());
                    }
                    state.last_cell = cell;
                    let mods = Mods::from(state.modifiers);
                    let drag = input::left_report(mode, LeftStep::Drag, mods, cell.0, cell.1);
                    return Some(self.send_report(drag.unwrap_or_default()));
                }

                let mut term = self.term.lock();
                if let Some(sel) = term.selection.as_mut() {
                    sel.update(point, side);
                }
                drop(term);
                state.moved = true;
                Some(canvas::Action::publish(self.on_select.clone()).and_capture())
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) if state.dragging => {
                state.dragging = false;
                let was_drag = state.moved;
                state.moved = false;
                state.pending_origin = None;
                state.pending_press_pos = None;
                let reporting = std::mem::take(&mut state.reporting);
                if let Some(uri) = state.pending_url.take() {
                    // Press+release with no drag on a URL → open it.
                    // (A drag already cleared pending_url above.)
                    return Some(canvas::Action::publish((self.on_open_url)(uri)).and_capture());
                }
                if reporting {
                    // The mode now, not at the press: a program that has quit
                    // hears nothing, and the shell after it reads no bytes.
                    let mode = *self.term.lock().mode();
                    let mods = Mods::from(state.modifiers);
                    let (col, row) = state.last_cell;
                    let release = input::left_report(mode, LeftStep::Release, mods, col, row);
                    return Some(self.send_report(release.unwrap_or_default()));
                }
                if was_drag {
                    // Real drag → keep the installed selection for copy.
                    let term = self.term.lock();
                    if let Ok(mut track) = self.selection_track.lock() {
                        sel_follow::commit(&term, &mut track);
                    }
                    drop(term);
                    Some(canvas::Action::capture())
                } else {
                    // Plain click, no movement → clear any selection.
                    self.clear_selection();
                    Some(canvas::Action::publish(self.on_select.clone()).and_capture())
                }
            }
            mouse::Event::ButtonPressed(mouse::Button::Right) => {
                let local = cursor.position_in(bounds)?;
                let mode = *self.term.lock().mode();
                if !opens_desk_menu(mode) {
                    return None;
                }
                // The window's point: the kit frame saw the press first.
                let at = sola_kit::desk_menu::pointer()
                    .or_else(|| cursor.position())
                    .unwrap_or(Point::new(bounds.x + local.x, bounds.y + local.y));
                Some(canvas::Action::publish((self.on_desk_menu)(at)).and_capture())
            }
            mouse::Event::WheelScrolled { delta } => {
                // Require the pointer over the grid so the event still falls
                // through to other widgets (e.g. the sidebar) when it isn't.
                let Some(pos) = cursor.position_in(bounds) else {
                    return None;
                };
                let notches = wheel_lines(*delta, self.metrics.cell_h);
                if notches == 0 {
                    return None;
                }
                let (mode, (col, row)) = self.report_cell(pos);
                let mods = Mods::from(state.modifiers);

                // Positive `notches` scrolls up into history. Mouse tracking
                // takes one report. Otherwise, including the alternate
                // screen, we scroll our own scrollback. Shift forces that
                // local scroll while the app is tracking the mouse.
                match input::wheel_dispatch(mode, mods, notches, col, row) {
                    WheelAction::Report(bytes) => {
                        // The app is tracking the mouse (Grok). Do not touch
                        // our scrollback.
                        Some(canvas::Action::publish((self.on_wheel_pty)(bytes)).and_capture())
                    }
                    WheelAction::Scroll(n) => {
                        // `scroll_display` clamps to [0, history_size], so
                        // over-scrolling either end is a harmless no-op.
                        let mut term = self.term.lock();
                        let before = term.grid().display_offset();
                        let leaving = n > 0 && before == 0;
                        term.scroll_display(Scroll::Delta(n));
                        let moved = term.grid().display_offset().saturating_sub(before) as i32;
                        let unapplied = (n - moved).max(0);
                        drop(term);
                        let msg = match &self.on_history {
                            Some(history) if leaving => history(unapplied),
                            _ => self.on_scroll.clone(),
                        };
                        Some(canvas::Action::publish(msg).and_capture())
                    }
                }
            }
            _ => None,
        }
    }

    /// Text I-beam over the grid by default. Over a URL (or while a link
    /// click is armed) switch to the pointing hand so the target stays
    /// obvious through press → release.
    fn mouse_interaction(
        &self,
        state: &SelState,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if !cursor.is_over(bounds) {
            return mouse::Interaction::None;
        }
        // Keep the finger cursor for the whole click if we armed a URL open,
        // even if the platform briefly reports the pointer outside bounds
        // mid-press (which would otherwise fall through to the default arrow).
        if state.pending_url.is_some() {
            return mouse::Interaction::Pointer;
        }
        if let Some(pos) = cursor.position_in(bounds) {
            // Never block the UI thread waiting on the PTY reader just to pick
            // an I-beam vs hand cursor. try_lock: if the reader holds the term
            // mid-advance, keep the default text cursor this sample.
            let Some(term) = self.term.try_lock_unfair() else {
                return mouse::Interaction::Text;
            };
            let cols = term.columns() as u16;
            let rows = term.screen_lines() as u16;
            let display_offset = term.grid().display_offset();
            let (col, row) = pixel_to_cell(pos.x, pos.y, self.metrics, cols, rows);
            let point = viewport_cell_to_point(col, row, display_offset);
            // url_at_point is O(line) only — must stay that way (see links.rs).
            if links::url_at_point(&term, point).is_some() {
                return mouse::Interaction::Pointer;
            }
        }
        mouse::Interaction::Text
    }

    fn draw(
        &self,
        state: &SelState,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry<Renderer>> {
        let t_draw = Instant::now();
        let metrics = self.metrics;
        let palette = self.palette;

        // Filled by the cache rebuild closure when it actually runs.
        let rebuilt = StdCell::new(false);
        let lock_us = StdCell::new(Duration::ZERO);
        let paint_us = StdCell::new(Duration::ZERO);
        let cell_n = StdCell::new(0usize);
        let glyph_n = StdCell::new(0usize);

        let grid = self.cache.draw(renderer, bounds.size(), |frame| {
            rebuilt.set(true);
            // Backdrop — one fill behind the whole pane.
            frame.fill_rectangle(Point::ORIGIN, frame.size(), palette.bg);

            // ── Minimal snapshot under lock ─────────────────────────────
            // Copy only Copy fields + the Colors table. NO colour resolve and
            // NO URL scan here — those were ~3–6 ms on a ~12k-cell grid and
            // starved the PTY reader (see sola-terminal-perf.log lock_us).
            let t_lock = Instant::now();
            let (raw_cells, selection, colors) = {
                // Unfair: don't queue behind the reader's fair-lease. Snapshot
                // is brief (raw Copy fields only); starving a single advance
                // is fine.
                let mut term = self.term.lock_unfair();
                if let Ok(mut track) = self.selection_track.lock() {
                    sel_follow::follow(&mut *term, &mut track, state.dragging);
                }
                let content = term.renderable_content();
                let RenderableContent {
                    display_iter,
                    colors,
                    selection,
                    display_offset,
                    ..
                } = content;
                let screen_lines = term.screen_lines();
                let cols = term.columns();
                // `Colors` is Copy (fixed-size array of Option<Rgb>).
                let colors = *colors;
                let mut raw = Vec::with_capacity(screen_lines * cols);
                for indexed in display_iter {
                    let cell = indexed.cell;
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    raw.push(RawCell {
                        line: visible_row(indexed.point.line.0, display_offset),
                        buf_line: indexed.point.line.0,
                        col: indexed.point.column.0,
                        c: cell.c,
                        fg: cell.fg,
                        bg: cell.bg,
                        flags: cell.flags,
                    });
                }
                // Refresh lock-free cursor while we still hold the term.
                emulator::publish_cursor(&*term, &self.cursor_snap);
                (raw, selection, colors)
            };
            lock_us.set(t_lock.elapsed());

            let t_paint = Instant::now();
            // NOTE: Do NOT call `links::visible_urls` here. Post-fix perf logs
            // showed paint_avg_us ~3.2 ms with only ~600 glyphs — the URL scan
            // of a 12k-cell grid was burning ~2 ms per rebuild at ~30 rebuilds/s
            // under Grok's continuous TUI refresh. Click-to-open still uses
            // `url_at_point` on press; underlines are deferred (cheap follow-up:
            // rate-limited cache on SelState).

            let mut glyphs = 0usize;

            // ── Pass 1: backgrounds, batched into contiguous same-bg runs ──
            // Resolve bg only (not fg) and only emit non-default runs.
            let mut run: Option<(i32, usize, usize, Color)> = None;
            let flush = |frame: &mut Frame<Renderer>, run: &Option<(i32, usize, usize, Color)>| {
                if let Some((line, start, end, bg)) = *run {
                    if bg != palette.bg {
                        let x = PAD + start as f32 * metrics.cell_w;
                        let y = PAD + line as f32 * metrics.cell_h;
                        let w = (end - start + 1) as f32 * metrics.cell_w;
                        frame.fill_rectangle(Point::new(x, y), Size::new(w, metrics.cell_h), bg);
                    }
                }
            };

            for r in &raw_cells {
                let bg = resolved_bg(palette, r, &colors);
                match run.as_mut() {
                    Some((rl, _rs, re, rbg)) if *rl == r.line && *re + 1 == r.col && *rbg == bg => {
                        *re = r.col;
                    }
                    _ => {
                        flush(frame, &run);
                        run = Some((r.line, r.col, r.col, bg));
                    }
                }
            }
            flush(frame, &run);

            // ── Selection highlight ──
            // Paint from the same cells as the glyphs (`contains` on buffer
            // points) so a display_offset scroll moves the wash with the
            // text. A TUI that CUP-rewrites is handled by `sel_follow`
            // above, before this snapshot.
            if let Some(range) = selection {
                draw_selection_cells(frame, &raw_cells, &range, metrics, palette.selection);
            }

            // ── Pass 2: glyphs (resolve fg only for non-blank cells) ──
            // Reuse one String to avoid per-glyph heap churn (iced Text wants
            // owned content).
            let mut glyph_str = String::with_capacity(4);
            for r in &raw_cells {
                if r.c == ' ' || r.c == '\0' {
                    continue;
                }
                if r.flags.contains(Flags::HIDDEN) {
                    continue;
                }

                let mut fg = resolved_fg(palette, r, &colors);
                if r.flags.contains(Flags::DIM) {
                    fg = dim(fg);
                }
                let font = glyph_font(r.flags);
                let (x, y) = cell_xy_metrics(metrics, r.line, r.col);
                glyph_str.clear();
                glyph_str.push(r.c);
                frame.fill_text(Text {
                    content: glyph_str.clone(),
                    position: Point::new(x.round(), y.round()),
                    color: fg,
                    size: metrics.font_size.into(),
                    font,
                    line_height: LineHeight::Absolute(metrics.cell_h.into()),
                    shaping: Shaping::Basic,
                    ..Text::default()
                });
                glyphs += 1;

                if r.flags.contains(Flags::UNDERLINE) {
                    let uy = y + metrics.cell_h - 2.0;
                    stroke_h(frame, x, uy, metrics.cell_w, fg);
                }
                if r.flags.contains(Flags::STRIKEOUT) {
                    let sy = y + metrics.cell_h * 0.5;
                    stroke_h(frame, x, sy, metrics.cell_w, fg);
                }
            }

            paint_us.set(t_paint.elapsed());
            cell_n.set(raw_cells.len());
            glyph_n.set(glyphs);
        });

        // ── Uncached cursor overlay (NO term lock) ───────────────────────
        // Perf log: reader holds the term ~4 ms per 4 KB advance under Grok;
        // locking here every frame dropped the UI to ~15 fps. Cursor is
        // published by the reader / grid snapshot into `cursor_snap`.
        let mut cursor_frame = Frame::new(renderer, bounds.size());
        {
            let snap = self.cursor_snap.read().map(|g| *g).unwrap_or_default();
            let (cx, cy) = cell_xy_metrics(
                metrics,
                visible_row(snap.line, snap.display_offset),
                snap.col,
            );

            if self.active {
                if self.cursor_on {
                    let block = Path::rectangle(
                        Point::new(cx, cy),
                        Size::new(metrics.cell_w, metrics.cell_h),
                    );
                    cursor_frame.fill(
                        &block,
                        Color {
                            a: 0.85,
                            ..palette.cursor
                        },
                    );
                }
            } else {
                let outline = Path::rectangle(
                    Point::new(cx + 0.5, cy + 0.5),
                    Size::new(metrics.cell_w - 1.0, metrics.cell_h - 1.0),
                );
                cursor_frame.stroke(
                    &outline,
                    Stroke::default()
                        .with_color(Color {
                            a: 0.6,
                            ..palette.cursor
                        })
                        .with_width(1.0),
                );
            }
        }
        let cursor_geom = cursor_frame.into_geometry();

        perf::draw(
            t_draw.elapsed(),
            lock_us.get(),
            paint_us.get(),
            rebuilt.get(),
            cell_n.get(),
            glyph_n.get(),
        );

        vec![grid, cursor_geom]
    }
}

/// Cell origin from metrics (same math as `TermView::cell_xy`).
fn cell_xy_metrics(metrics: CellMetrics, row: i32, col: usize) -> (f32, f32) {
    (
        PAD + col as f32 * metrics.cell_w,
        PAD + row as f32 * metrics.cell_h,
    )
}

/// Resolve background (with inverse) for a raw cell.
#[inline]
fn resolved_bg(palette: &Palette, r: &RawCell, colors: &Colors) -> Color {
    if r.flags.contains(Flags::INVERSE) {
        palette.resolve(r.fg, colors)
    } else {
        // Fast path: default background is the common case on sparse TUIs.
        match r.bg {
            AnsiColor::Named(NamedColor::Background) => palette.bg,
            other => palette.resolve(other, colors),
        }
    }
}

/// Resolve foreground (with inverse) for a raw cell.
#[inline]
fn resolved_fg(palette: &Palette, r: &RawCell, colors: &Colors) -> Color {
    if r.flags.contains(Flags::INVERSE) {
        palette.resolve(r.bg, colors)
    } else {
        match r.fg {
            AnsiColor::Named(NamedColor::Foreground) => palette.fg,
            other => palette.resolve(other, colors),
        }
    }
}

/// Underline a URL span across its visible cells. Handles wrap-joined spans
/// that cross multiple viewport rows.
///
/// Currently unused in the hot paint path (URL scan was too expensive under
/// continuous TUI refresh). Kept for a rate-limited underline pass.
#[allow(dead_code)]
fn draw_url_underline(
    frame: &mut Frame<Renderer>,
    span: &UrlSpan,
    metrics: CellMetrics,
    color: Color,
    display_offset: usize,
    screen_lines: usize,
    cols: usize,
) {
    let to_visible = |line: i32| -> Option<i32> {
        let vis = line + display_offset as i32;
        if vis < 0 || vis as usize >= screen_lines {
            None
        } else {
            Some(vis)
        }
    };

    for buf_line in span.start.line.0..=span.end.line.0 {
        let Some(vis) = to_visible(buf_line) else {
            continue;
        };
        let (col_start, col_end) = if span.start.line.0 == span.end.line.0 {
            (span.start.column.0, span.end.column.0)
        } else if buf_line == span.start.line.0 {
            (span.start.column.0, cols.saturating_sub(1))
        } else if buf_line == span.end.line.0 {
            (0, span.end.column.0)
        } else {
            (0, cols.saturating_sub(1))
        };
        if col_end < col_start {
            continue;
        }
        let x = PAD + col_start as f32 * metrics.cell_w;
        let y = PAD + vis as f32 * metrics.cell_h + metrics.cell_h - 2.0;
        let w = (col_end - col_start + 1) as f32 * metrics.cell_w;
        // Slightly thicker than a normal cell underline so the hint is
        // obvious even on light glyphs.
        let path = Path::line(Point::new(x, y), Point::new(x + w, y));
        frame.stroke(&path, Stroke::default().with_color(color).with_width(1.5));
    }
}

/// Font for a glyph given its cell flags. Bold/italic carry synthetic
/// weight/style on the mono family until dedicated faces ship.
fn glyph_font(flags: Flags) -> Font {
    // BOLD_ITALIC is the BOLD|ITALIC bit pair, so the individual checks cover
    // it. A real bold/italic mono face is a follow-up; for now only the
    // synthetic weight/style on the Font struct distinguishes the variants.
    let mut font = fonts::mono();
    if flags.contains(Flags::BOLD) {
        font.weight = iced::font::Weight::Bold;
    }
    if flags.contains(Flags::ITALIC) {
        font.style = iced::font::Style::Italic;
    }
    font
}

/// Stroke a 1px horizontal line of `width` at (`x`, `y`).
fn stroke_h(frame: &mut Frame<Renderer>, x: f32, y: f32, width: f32, color: Color) {
    let path = Path::line(Point::new(x, y), Point::new(x + width, y));
    frame.stroke(&path, Stroke::default().with_color(color).with_width(1.0));
}

/// Paint the selection wash on the same cells the glyphs use.
///
/// `range` is in buffer coordinates (`SelectionRange::contains`); each
/// `RawCell.line` is already the visible row, so a `display_offset` change
/// moves the wash with the text instead of leaving a screen-fixed plate.
fn draw_selection_cells(
    frame: &mut Frame<Renderer>,
    cells: &[RawCell],
    range: &SelectionRange,
    metrics: CellMetrics,
    color: Color,
) {
    let mut run: Option<(i32, usize, usize)> = None;
    let flush = |frame: &mut Frame<Renderer>, run: &Option<(i32, usize, usize)>| {
        if let Some((line, start, end)) = *run {
            let x = PAD + start as f32 * metrics.cell_w;
            let y = PAD + line as f32 * metrics.cell_h;
            let w = (end - start + 1) as f32 * metrics.cell_w;
            frame.fill_rectangle(Point::new(x, y), Size::new(w, metrics.cell_h), color);
        }
    };
    for r in cells {
        let pt = GridPoint::new(Line(r.buf_line), Column(r.col));
        if range.contains(pt) {
            match run.as_mut() {
                Some((rl, _rs, re)) if *rl == r.line && *re + 1 == r.col => {
                    *re = r.col;
                }
                _ => {
                    flush(frame, &run);
                    run = Some((r.line, r.col, r.col));
                }
            }
        } else if run.is_some() {
            flush(frame, &run);
            run = None;
        }
    }
    flush(frame, &run);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_desk_menu_waits_while_the_program_has_the_mouse() {
        assert!(opens_desk_menu(TermMode::default()));
        assert!(!opens_desk_menu(TermMode::MOUSE_REPORT_CLICK));
        assert!(!opens_desk_menu(TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE));
        assert!(opens_desk_menu(TermMode::SGR_MOUSE | TermMode::BRACKETED_PASTE));
    }

    use super::*;

    #[test]
    fn for_font_matches_jetbrains_mono_fallback_ratios() {
        // The JetBrains Mono fallback ratios (FontMetrics::default) at 15px
        // still yield the 9×20 cell the layout assumes — so when the active
        // mono IS JetBrains Mono, behaviour is unchanged from the old
        // hardcoded path.
        let fm = sola_kit::fonts::FontMetrics::default();
        let m = CellMetrics::for_font(15.0, fm);
        assert_eq!(m.font_size, 15.0);
        assert_eq!(m.cell_w, 9.0, "0.6·15 = 9.0 exactly");
        assert_eq!(m.cell_h, 20.0, "1.32·15 = 19.8 → ceil 20");
        // cell_w is always the advance ratio rounded to an integer pixel.
        assert_eq!(m.cell_w, (fm.advance_per_em * m.font_size).round());
        // default() is the 15px fallback derivation.
        let d = CellMetrics::default();
        assert_eq!((d.cell_w, d.cell_h, d.font_size), (9.0, 20.0, 15.0));
    }

    #[test]
    fn cols_rows_for_known_size() {
        // Default metrics: 9×20 cells, 6px padding each side.
        let m = CellMetrics::default();
        // usable: (800 - 12) / 9 = 87.55 → 87 cols; (480 - 12) / 20 = 23.4 → 23 rows.
        let (cols, rows) = cols_rows_for(iced::Size::new(800.0, 480.0), m);
        assert_eq!(cols, 87);
        assert_eq!(rows, 23);
    }

    #[test]
    fn cols_rows_for_clamps_to_at_least_one() {
        let m = CellMetrics::default();
        // A pane smaller than the padding still yields a 1×1 grid, never 0.
        let (cols, rows) = cols_rows_for(iced::Size::new(1.0, 1.0), m);
        assert_eq!(cols, 1);
        assert_eq!(rows, 1);
    }

    #[test]
    fn cols_rows_for_exact_fit() {
        // 10 cols exactly: 6 + 10·9 + 6 = 102 wide. cell_w = 9 at the default
        // 15px size with the JetBrains Mono fallback ratios, so derive the
        // metrics rather than hardcoding them.
        let m = CellMetrics::for_font(15.0, sola_kit::fonts::FontMetrics::default());
        let (cols, _rows) = cols_rows_for(iced::Size::new(6.0 + 90.0 + 6.0, 200.0), m);
        assert_eq!(cols, 10);
    }

    #[test]
    fn cols_rows_for_clamps_rows_independently() {
        // Default metrics: cell_w=9, cell_h=20, PAD=6.
        // Width is wide enough for many columns: usable_w = 200 - 12 = 188 → 20 cols.
        // Height is smaller than one cell + padding (< 12 + 20 = 32): rows clamps to 1.
        // This catches a regression where only the cols axis was clamped.
        let m = CellMetrics::default();
        let (cols, rows) = cols_rows_for(iced::Size::new(200.0, 1.0), m);
        assert!(cols >= 2, "expected multiple cols, got {cols}");
        assert_eq!(rows, 1);
    }

    #[test]
    fn pixel_to_cell_maps_interior_point() {
        // Default metrics: cell_w=9, cell_h=20, PAD=6.
        let m = CellMetrics::default();
        // A pixel one past the top-left of cell (col 3, row 2):
        // x = PAD + 3*9 + 1 = 34, y = PAD + 2*20 + 1 = 47.
        let (col, row) = pixel_to_cell(34.0, 47.0, m, 80, 24);
        assert_eq!((col, row), (3, 2));
    }

    #[test]
    fn pixel_to_cell_clamps_below_and_above_grid() {
        let m = CellMetrics::default();
        // Above/left of the grid clamps to (0, 0).
        assert_eq!(pixel_to_cell(-50.0, -50.0, m, 80, 24), (0, 0));
        // Far past the bottom-right clamps to the last cell (cols-1, rows-1).
        assert_eq!(pixel_to_cell(100_000.0, 100_000.0, m, 80, 24), (79, 23));
    }

    #[test]
    fn cell_side_splits_on_the_half_cell() {
        let m = CellMetrics::default(); // cell_w = 9.
        // Col 3 starts at PAD + 3*9 = 33; half is at +4.5.
        assert_eq!(cell_side(34.0, 3, m), Side::Left); // 1px in → left half.
        assert_eq!(cell_side(40.0, 3, m), Side::Right); // 7px in → right half.
    }

    #[test]
    fn extends_selection_only_on_shift_with_existing() {
        // Shift + an existing selection → continue it (the reported bug).
        assert!(extends_selection(true, true));
        // Shift but nothing selected yet → start fresh (no anchor to extend).
        assert!(!extends_selection(true, false));
        // No Shift → always a fresh selection, even over an existing one.
        assert!(!extends_selection(false, true));
        assert!(!extends_selection(false, false));
    }

    #[test]
    fn click_count_sets_selection_granularity() {
        use super::click::Kind;
        // Single click → character-precise range (the existing behaviour).
        assert_eq!(
            selection_type_for_click(Kind::Single),
            SelectionType::Simple
        );
        // Double click → word (semantic, delimiter-aware) — grabs a token like
        // a password or URL. This is the reported ask.
        assert_eq!(
            selection_type_for_click(Kind::Double),
            SelectionType::Semantic
        );
        // Triple click → whole line.
        assert_eq!(selection_type_for_click(Kind::Triple), SelectionType::Lines);
    }

    #[test]
    fn wheel_up_scrolls_into_history() {
        // Positive iced y (wheel up) → positive delta (up into scrollback),
        // scaled by 3 lines per notch.
        assert_eq!(
            wheel_lines(mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 }, 20.0),
            3
        );
    }

    #[test]
    fn wheel_down_scrolls_toward_bottom() {
        assert_eq!(
            wheel_lines(mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 }, 20.0),
            -3
        );
    }

    #[test]
    fn wheel_pixels_convert_by_cell_height() {
        // 40px up with 20px cells → 2 rows up.
        assert_eq!(
            wheel_lines(mouse::ScrollDelta::Pixels { x: 0.0, y: 40.0 }, 20.0),
            2
        );
    }

    #[test]
    fn wheel_sub_row_pixels_round_to_zero() {
        assert_eq!(
            wheel_lines(mouse::ScrollDelta::Pixels { x: 0.0, y: 5.0 }, 20.0),
            0
        );
    }

    #[test]
    fn viewport_cell_to_point_no_scroll_is_identity_in_line() {
        // With display_offset 0, visible row N == buffer line N.
        let p = viewport_cell_to_point(5, 2, 0);
        assert_eq!(p.line, Line(2));
        assert_eq!(p.column, Column(5));
    }

    #[test]
    fn viewport_cell_to_point_offset_shifts_into_scrollback() {
        // Scrolled up by 10: the top visible row (row 0) is buffer line -10,
        // and row 3 is buffer line -7. This is the offset that, if dropped,
        // makes a scrolled selection drift.
        assert_eq!(viewport_cell_to_point(0, 0, 10).line, Line(-10));
        assert_eq!(viewport_cell_to_point(4, 3, 10).line, Line(-7));
        assert_eq!(viewport_cell_to_point(4, 3, 10).column, Column(4));
    }

    #[test]
    fn visible_row_is_inverse_of_viewport_cell_to_point() {
        // The renderer's line mapping must invert the selection mapping, or a
        // scrolled viewport draws cells at the wrong rows.
        let offset = 7;
        for row in 0..24usize {
            let p = viewport_cell_to_point(0, row, offset);
            assert_eq!(visible_row(p.line.0, offset), row as i32);
        }
    }

    #[test]
    fn visible_row_shifts_history_down_by_offset() {
        // Scrolled up 5: buffer line -5 (5 into history) is the top row...
        assert_eq!(visible_row(-5, 5), 0);
        // ...and the live top line 0 is pushed down to row 5.
        assert_eq!(visible_row(0, 5), 5);
        // At rest (offset 0), buffer line == visible row.
        assert_eq!(visible_row(3, 0), 3);
    }

    // Task 4.4 — the kit-theme mapping. Build the palette from a hand-built
    // Atoms with distinct, recognisable channel values and assert each slot
    // lands where the mapping promises.
    fn sample_atoms() -> sola_kit::theme::Atoms {
        use sola_kit::theme::parse;
        sola_kit::theme::Atoms {
            bg: parse("#0d1117"),
            bg_raised: parse("#161b22"),
            bg_hover: parse("#1a2030"),
            border: parse("#2d333b"),
            fg: parse("#e6edf3"),
            fg_muted: parse("#6e7681"),
            accent: parse("#00d4ff"),
            success: parse("#3fb950"),
            warning: parse("#d29922"),
            danger: parse("#f85149"),
            selection: parse("#1f6feb"),
            highlight: parse("#222324"),
        }
    }

    #[test]
    fn from_kit_theme_maps_defaults_and_semantic_ansi() {
        let a = sample_atoms();
        let p = Palette::from_kit_theme(&a);

        // Defaults.
        assert_eq!(p.bg, a.bg, "default bg ← bg-primary");
        assert_eq!(p.fg, a.fg, "default fg ← text-primary");
        // Cursor is a fixed deep gold, not theme-derived.
        assert_eq!(
            p.cursor,
            Color::from_rgb8(0xff, 0xb8, 0x00),
            "cursor ← fixed gold"
        );
        // Selection is the neon accent wash, not the graphite selection atom.
        assert_eq!(p.selection.r, a.accent.r);
        assert_eq!(p.selection.g, a.accent.g);
        assert_eq!(p.selection.b, a.accent.b);
        assert!(
            (p.selection.a - SELECTION_WASH_ALPHA).abs() < 1e-6,
            "selection ← accent @ {SELECTION_WASH_ALPHA}"
        );
        assert_ne!(
            p.selection.r, a.selection.r,
            "grid selection must not follow the graphite selection atom"
        );

        // Semantic ANSI slots map to the matching kit atoms.
        assert_eq!(p.ansi[1], a.danger, "ansi[1] red ← danger");
        assert_eq!(p.ansi[2], a.success, "ansi[2] green ← success");
        assert_eq!(p.ansi[3], a.warning, "ansi[3] yellow ← warning");
        assert_eq!(p.ansi[4], a.accent, "ansi[4] blue ← accent");
        assert_eq!(p.ansi[7], a.fg_muted, "ansi[7] white ← fg_muted");
        assert_eq!(p.ansi[15], a.fg, "ansi[15] bright white ← fg");
    }

    #[test]
    fn from_kit_theme_brights_are_brighter() {
        let a = sample_atoms();
        let p = Palette::from_kit_theme(&a);
        // Each bright variant (8..=14, paired with 0..=6) must be at least as
        // light as its normal counterpart in every channel, and strictly
        // brighter overall — `lighten`/`mix` move toward white.
        for (normal, bright) in [
            (1usize, 9usize),
            (2, 10),
            (3, 11),
            (4, 12),
            (5, 13),
            (6, 14),
        ] {
            let n = p.ansi[normal];
            let b = p.ansi[bright];
            let lum = |c: Color| c.r + c.g + c.b;
            assert!(
                lum(b) > lum(n),
                "bright slot {bright} not brighter than normal slot {normal}"
            );
        }
    }

    // The fallback dark theme must still read sensibly: red is red-dominant,
    // green is green-dominant, blue is blue-dominant. Guards against a future
    // edit that breaks the pre-theme palette.
    #[test]
    fn default_palette_primaries_have_correct_hue() {
        let p = Palette::default();
        let red = p.ansi[1];
        assert!(
            red.r > red.g && red.r > red.b,
            "ansi[1] should be red-dominant"
        );
        let green = p.ansi[2];
        assert!(
            green.g > green.r && green.g > green.b,
            "ansi[2] should be green-dominant"
        );
        let blue = p.ansi[4];
        assert!(
            blue.b > blue.r && blue.b > blue.g,
            "ansi[4] should be blue-dominant"
        );
    }

    #[test]
    fn default_selection_is_kit_neon_accent_wash() {
        let accent = sola_kit::theme::parse(sola_kit::theme::hex::ACCENT);
        let p = Palette::default();
        assert_eq!(p.selection.r, accent.r);
        assert_eq!(p.selection.g, accent.g);
        assert_eq!(p.selection.b, accent.b);
        assert!((p.selection.a - SELECTION_WASH_ALPHA).abs() < 1e-6);
        // Neon cyan, not a darkened mix (g and b both well above r).
        assert!(p.selection.g > p.selection.r && p.selection.b > p.selection.r);
    }

    // ── the left button, through the real `update` ────────────────────

    use crate::emulator::{Emulator, Listener};
    use std::sync::mpsc;

    /// Program asks for button + drag tracking in SGR, then prints a link at
    /// columns 4 through 24 of the top row.
    const REPORTS_DRAGS: &[u8] = b"\x1b[?1002h\x1b[?1006hsee https://example.com/x here";

    #[derive(Debug, Clone, PartialEq)]
    enum Out {
        Selected,
        Open(String),
        Pty(Vec<u8>),
        History(i32),
        Other,
    }

    struct Pane {
        emulator: Emulator,
        cache: canvas::Cache,
        palette: Palette,
        state: SelState,
    }

    impl Pane {
        fn new(bytes: &[u8]) -> Self {
            let (ptx, _) = mpsc::channel::<(String, Vec<u8>)>();
            let (ntx, _) = mpsc::channel::<String>();
            let (ttx, _) = mpsc::channel::<(String, String)>();
            let mut emulator = Emulator::new(80, 24, Listener::new("t".into(), ptx, ntx, ttx));
            emulator.advance(bytes);
            Self {
                emulator,
                cache: canvas::Cache::new(),
                palette: Palette::default(),
                state: SelState::default(),
            }
        }

        fn update(&mut self, event: Event, at: Point) -> Option<Out> {
            self.update_with_history(event, at, false)
        }

        fn update_with_history(&mut self, event: Event, at: Point, with_history: bool) -> Option<Out> {
            let view = TermView {
                term: self.emulator.term(),
                cursor_snap: self.emulator.cursor_snap(),
                selection_track: self.emulator.selection_track(),
                cache: &self.cache,
                palette: &self.palette,
                metrics: CellMetrics::default(),
                cursor_on: true,
                active: true,
                on_select: Out::Selected,
                on_scroll: Out::Other,
                on_history: with_history.then(|| Box::new(Out::History) as Box<dyn Fn(i32) -> Out>),
                on_open_url: Box::new(Out::Open),
                on_wheel_pty: Box::new(|_| Out::Other),
                on_mouse_pty: Box::new(Out::Pty),
                on_desk_menu: Box::new(|_| Out::Other),
            };
            let bounds = Rectangle::new(Point::ORIGIN, Size::new(2000.0, 2000.0));
            let cursor = mouse::Cursor::Available(at);
            let action = canvas::Program::update(&view, &mut self.state, &event, bounds, cursor);
            action.and_then(|action| action.into_inner().0)
        }

        fn press(&mut self, col: usize, row: usize) -> Option<Out> {
            let press = mouse::Event::ButtonPressed(mouse::Button::Left);
            self.update(Event::Mouse(press), cell(col, row))
        }

        fn drag(&mut self, col: usize, row: usize) -> Option<Out> {
            self.drag_px(cell(col, row))
        }

        fn drag_px(&mut self, position: Point) -> Option<Out> {
            let moved = mouse::Event::CursorMoved { position };
            self.update(Event::Mouse(moved), position)
        }

        fn release(&mut self, col: usize, row: usize) -> Option<Out> {
            let release = mouse::Event::ButtonReleased(mouse::Button::Left);
            self.update(Event::Mouse(release), cell(col, row))
        }

        fn hold(&mut self, mods: keyboard::Modifiers) {
            let changed = keyboard::Event::ModifiersChanged(mods);
            self.update(Event::Keyboard(changed), Point::ORIGIN);
        }

        fn selection(&self) -> Option<String> {
            self.emulator.term().lock().selection_to_string()
        }
    }

    /// The middle of a cell. A selection pressed here starts from the cell's
    /// right half, so it leaves that cell out: `see` from column 0 reads `ee`.
    fn cell(col: usize, row: usize) -> Point {
        let m = CellMetrics::default();
        Point::new(
            PAD + (col as f32 + 0.5) * m.cell_w,
            PAD + (row as f32 + 0.5) * m.cell_h,
        )
    }

    fn pty(bytes: &[u8]) -> Option<Out> {
        Some(Out::Pty(bytes.to_vec()))
    }

    #[test]
    fn a_drag_goes_to_the_program() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        assert_eq!(pane.press(10, 2), pty(b"\x1b[<0;11;3M"));
        assert_eq!(pane.drag(10, 2), None, "still the pressed cell");
        assert_eq!(pane.drag(12, 2), pty(b"\x1b[<32;13;3M"));
        assert_eq!(pane.drag(12, 2), None, "one report per cell");
        assert_eq!(pane.drag(0, 4), pty(b"\x1b[<32;1;5M"));
        assert_eq!(pane.release(0, 4), pty(b"\x1b[<0;1;5m"));
        assert_eq!(pane.selection(), None, "the program selected, not us");
    }

    #[test]
    fn a_drag_past_the_edge_reports_the_edge_cell() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        pane.press(10, 2);
        assert_eq!(
            pane.drag_px(Point::new(5000.0, 5000.0)),
            pty(b"\x1b[<32;80;24M")
        );
        assert_eq!(pane.release(79, 23), pty(b"\x1b[<0;80;24m"));
    }

    #[test]
    fn click_tracking_hears_the_click_but_no_drag() {
        let mut pane = Pane::new(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(pane.press(3, 1), pty(b"\x1b[<0;4;2M"));
        assert_eq!(pane.drag(9, 1), None);
        assert_eq!(pane.release(9, 1), pty(b"\x1b[<0;10;2m"));
    }

    #[test]
    fn plain_click_on_a_link_opens_it_and_the_program_hears_nothing() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        assert_eq!(pane.press(6, 0), None);
        assert_eq!(
            pane.release(6, 0),
            Some(Out::Open("https://example.com/x".into()))
        );
    }

    /// Not a link we open, so the click is the program's like any other.
    #[test]
    fn a_click_on_a_non_web_link_goes_to_the_program() {
        let mut pane = Pane::new(
            b"\x1b[?1002h\x1b[?1006h\x1b]8;;file:///etc/passwd\x1b\\the docs\x1b]8;;\x1b\\",
        );
        assert_eq!(pane.press(1, 0), pty(b"\x1b[<0;2;1M"));
        assert_eq!(pane.release(1, 0), pty(b"\x1b[<0;2;1m"));
    }

    #[test]
    fn a_shaky_click_on_a_link_still_opens_it() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        pane.press(6, 0);
        let at = cell(6, 0);
        assert_eq!(pane.drag_px(Point::new(at.x + 1.0, at.y)), None);
        assert_eq!(
            pane.release(6, 0),
            Some(Out::Open("https://example.com/x".into()))
        );
    }

    /// The case that started this: dragging over a URL to copy it.
    #[test]
    fn a_drag_from_a_link_gives_the_program_its_press() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        assert_eq!(pane.press(6, 0), None);
        assert_eq!(pane.drag(20, 0), pty(b"\x1b[<0;7;1M\x1b[<32;21;1M"));
        assert_eq!(pane.drag(21, 0), pty(b"\x1b[<32;22;1M"));
        assert_eq!(pane.release(21, 0), pty(b"\x1b[<0;22;1m"));
    }

    #[test]
    fn ctrl_click_on_a_link_is_the_programs() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        pane.hold(keyboard::Modifiers::CTRL);
        assert_eq!(pane.press(6, 0), pty(b"\x1b[<16;7;1M"));
        assert_eq!(pane.release(6, 0), pty(b"\x1b[<16;7;1m"));
    }

    #[test]
    fn shift_drag_selects_for_us() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        pane.hold(keyboard::Modifiers::SHIFT);
        assert_eq!(pane.press(0, 0), Some(Out::Selected));
        assert_eq!(pane.drag(2, 0), Some(Out::Selected));
        assert_eq!(pane.release(2, 0), None);
        assert_eq!(pane.selection().as_deref(), Some("ee"));
    }

    #[test]
    fn a_press_for_the_program_drops_our_selection() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        pane.hold(keyboard::Modifiers::SHIFT);
        pane.press(0, 0);
        pane.drag(2, 0);
        pane.release(2, 0);
        assert!(pane.selection().is_some());
        pane.hold(keyboard::Modifiers::empty());
        assert_eq!(pane.press(40, 5), pty(b"\x1b[<0;41;6M"));
        assert_eq!(pane.selection(), None);
    }

    /// A release after the program quit would be typed into the shell.
    #[test]
    fn a_program_that_quit_mid_drag_hears_nothing_more() {
        let mut pane = Pane::new(REPORTS_DRAGS);
        pane.press(10, 2);
        pane.emulator.advance(b"\x1b[?1002l\x1b[?1006l");
        assert_eq!(pane.drag(12, 2), None);
        assert_eq!(pane.release(12, 2), None);
        assert_eq!(pane.selection(), None);
    }

    #[test]
    fn a_mouse_request_mid_drag_leaves_our_selection_ours() {
        let mut pane = Pane::new(b"see https://example.com/x here");
        pane.press(0, 0);
        pane.emulator.advance(b"\x1b[?1002h\x1b[?1006h");
        assert_eq!(pane.drag(2, 0), Some(Out::Selected));
        assert_eq!(pane.release(2, 0), None);
        assert_eq!(pane.selection().as_deref(), Some("ee"));
    }

    #[test]
    fn without_mouse_reports_the_button_is_still_ours() {
        let mut pane = Pane::new(b"see https://example.com/x here");
        assert_eq!(pane.press(0, 0), Some(Out::Selected));
        assert_eq!(pane.drag(2, 0), Some(Out::Selected));
        assert_eq!(pane.release(2, 0), None);
        assert_eq!(pane.selection().as_deref(), Some("ee"));

        assert_eq!(pane.press(6, 0), None);
        assert_eq!(
            pane.release(6, 0),
            Some(Out::Open("https://example.com/x".into()))
        );
    }

    #[test]
    fn wheel_up_reports_unapplied_lines_when_local_history_is_empty() {
        let mut pane = Pane::new(b"hello");
        let wheel_up = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        });
        // Local grid has no scrollback yet: all 3 lines are unapplied so the app
        // can scroll by them once tmux's history arrives.
        assert_eq!(
            pane.update_with_history(wheel_up.clone(), cell(0, 0), true),
            Some(Out::History(3))
        );

        // Once history is populated, scrolling up moves locally immediately and
        // unapplied is 0.
        let history = crate::history::History::parse("a\nb\nc\nd\n", 80);
        assert!(history.replace(&mut pane.emulator.term().lock()));
        assert_eq!(
            pane.update_with_history(wheel_up, cell(0, 0), true),
            Some(Out::History(0))
        );
        assert_eq!(pane.emulator.term().lock().grid().display_offset(), 3);
    }
}
