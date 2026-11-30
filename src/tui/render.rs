//! Cell buffers and the diff renderer.
//!
//! Each frame is drawn into a back buffer. `Renderer::frame` compares it with
//! what the terminal already shows and writes only the cells that changed,
//! inside synchronized output, in one write. An unchanged frame writes
//! nothing at all.

use crate::width::char_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Rgb(u8, u8, u8),
    Idx(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
    pub strike: bool,
}

impl Style {
    pub const fn new(fg: Color, bg: Color) -> Self {
        Self { fg, bg, bold: false, dim: false, italic: false, underline: false, reverse: false, strike: false }
    }
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
    pub const fn fg(mut self, fg: Color) -> Self {
        self.fg = fg;
        self
    }
    pub const fn bg(mut self, bg: Color) -> Self {
        self.bg = bg;
        self
    }
}

impl Default for Style {
    fn default() -> Self {
        Self::new(Color::Default, Color::Default)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    /// 1 or 2 for a cell that starts a character; 0 for the right half of a
    /// wide character.
    pub width: u8,
    pub style: Style,
}

impl Cell {
    pub fn blank(style: Style) -> Self {
        Self { ch: ' ', width: 1, style }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> u16 {
        self.x + self.w
    }
    pub fn bottom(&self) -> u16 {
        self.y + self.h
    }
    /// The rect shrunk by `n` on every side.
    pub fn inner(&self, n: u16) -> Rect {
        Rect::new(self.x + n, self.y + n, self.w.saturating_sub(2 * n), self.h.saturating_sub(2 * n))
    }
    pub fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub w: u16,
    pub h: u16,
    pub cells: Vec<Cell>,
}

impl Buffer {
    pub fn new(w: u16, h: u16, style: Style) -> Self {
        Self { w, h, cells: vec![Cell::blank(style); w as usize * h as usize] }
    }

    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    pub fn get(&self, x: u16, y: u16) -> Option<&Cell> {
        if x < self.w && y < self.h {
            self.cells.get(y as usize * self.w as usize + x as usize)
        } else {
            None
        }
    }

    fn idx(&self, x: u16, y: u16) -> usize {
        y as usize * self.w as usize + x as usize
    }

    /// Put one cell. A wide character that would not fit is drawn as a space.
    pub fn set(&mut self, x: u16, y: u16, ch: char, style: Style) -> u16 {
        if x >= self.w || y >= self.h {
            return 0;
        }
        let w = char_width(ch);
        if w == 0 {
            return 0;
        }
        self.clear_wide_at(x, y);
        let i = self.idx(x, y);
        if w == 2 {
            if x + 1 >= self.w {
                self.cells[i] = Cell::blank(style);
                return 1;
            }
            self.clear_wide_at(x + 1, y);
            self.cells[i] = Cell { ch, width: 2, style };
            self.cells[i + 1] = Cell { ch: ' ', width: 0, style };
            2
        } else {
            self.cells[i] = Cell { ch, width: 1, style };
            1
        }
    }

    /// Overwriting half of a wide character blanks its other half.
    fn clear_wide_at(&mut self, x: u16, y: u16) {
        let i = self.idx(x, y);
        let cell = self.cells[i];
        if cell.width == 0 && x > 0 {
            let style = self.cells[i - 1].style;
            self.cells[i - 1] = Cell::blank(style);
        } else if cell.width == 2 && x + 1 < self.w {
            let style = self.cells[i + 1].style;
            self.cells[i + 1] = Cell::blank(style);
        }
    }

    /// Write `text` from (x, y), at most `max` columns. Returns columns used.
    pub fn put(&mut self, x: u16, y: u16, text: &str, style: Style, max: u16) -> u16 {
        let mut used = 0u16;
        for ch in text.chars() {
            let w = char_width(ch) as u16;
            if w == 0 {
                continue;
            }
            if used + w > max || x + used + w > self.w {
                break;
            }
            used += self.set(x + used, y, ch, style);
        }
        used
    }

    pub fn fill(&mut self, r: Rect, style: Style) {
        for y in r.y..r.bottom().min(self.h) {
            for x in r.x..r.right().min(self.w) {
                let i = self.idx(x, y);
                self.cells[i] = Cell::blank(style);
            }
        }
    }

    /// Change only the style of the cells in `r` (keeps characters).
    pub fn restyle(&mut self, r: Rect, f: impl Fn(Style) -> Style) {
        for y in r.y..r.bottom().min(self.h) {
            for x in r.x..r.right().min(self.w) {
                let i = self.idx(x, y);
                self.cells[i].style = f(self.cells[i].style);
            }
        }
    }

    /// The text of row `y`, for tests.
    pub fn row_text(&self, y: u16) -> String {
        let mut out = String::new();
        for x in 0..self.w {
            let c = self.cells[self.idx(x, y)];
            if c.width > 0 {
                out.push(c.ch);
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    True,
    Ansi256,
    None,
}

impl ColorMode {
    pub fn detect() -> Self {
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return ColorMode::None;
        }
        match std::env::var("COLORTERM").as_deref() {
            Ok("truecolor") | Ok("24bit") => ColorMode::True,
            _ => ColorMode::Ansi256,
        }
    }
}

/// The nearest xterm-256 index for an RGB color.
pub fn rgb_to_256(r: u8, g: u8, b: u8) -> u8 {
    const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| -> usize {
        let mut best = 0;
        for (i, s) in STEPS.iter().enumerate() {
            if (*s as i32 - v as i32).abs() < (STEPS[best] as i32 - v as i32).abs() {
                best = i;
            }
        }
        best
    };
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let cube = (STEPS[ri], STEPS[gi], STEPS[bi]);
    let dist = |a: (u8, u8, u8)| {
        let d = |x: u8, y: u8| (x as i32 - y as i32).pow(2);
        d(a.0, r) + d(a.1, g) + d(a.2, b)
    };
    let avg = (r as u32 + g as u32 + b as u32) / 3;
    let gi2 = if avg < 8 { 0 } else { ((avg - 8) / 10).min(23) } as u8;
    let gv = 8 + gi2 * 10;
    if dist((gv, gv, gv)) < dist(cube) {
        232 + gi2
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

fn push_color(out: &mut String, color: Color, fg: bool, mode: ColorMode) {
    let base = if fg { 38 } else { 48 };
    match (color, mode) {
        (_, ColorMode::None) | (Color::Default, _) => {}
        (Color::Rgb(r, g, b), ColorMode::True) => out.push_str(&format!(";{base};2;{r};{g};{b}")),
        (Color::Rgb(r, g, b), ColorMode::Ansi256) => out.push_str(&format!(";{base};5;{}", rgb_to_256(r, g, b))),
        (Color::Idx(i), _) if i < 8 => out.push_str(&format!(";{}", if fg { 30 } else { 40 } + i as u32)),
        (Color::Idx(i), _) if i < 16 => out.push_str(&format!(";{}", if fg { 90 } else { 100 } + (i - 8) as u32)),
        (Color::Idx(i), _) => out.push_str(&format!(";{base};5;{i}")),
    }
}

pub fn sgr(style: Style, mode: ColorMode) -> String {
    let mut out = String::from("\x1b[0");
    if style.bold {
        out.push_str(";1");
    }
    if style.dim {
        out.push_str(";2");
    }
    if style.italic {
        out.push_str(";3");
    }
    if style.underline {
        out.push_str(";4");
    }
    if style.reverse {
        out.push_str(";7");
    }
    if style.strike {
        out.push_str(";9");
    }
    push_color(&mut out, style.fg, true, mode);
    push_color(&mut out, style.bg, false, mode);
    out.push('m');
    out
}

pub struct Renderer {
    front: Option<Buffer>,
    pub mode: ColorMode,
}

pub const SYNC_ON: &str = "\x1b[?2026h";
pub const SYNC_OFF: &str = "\x1b[?2026l";

impl Renderer {
    pub fn new(mode: ColorMode) -> Self {
        Self { front: None, mode }
    }

    /// Forget what the terminal shows: the next frame redraws everything.
    pub fn invalidate(&mut self) {
        self.front = None;
    }

    /// The bytes that turn the terminal's screen into `back`, with the
    /// cursor at `cursor` (shown) or hidden. Empty when nothing changed.
    pub fn frame(&mut self, back: &Buffer, cursor: Option<(u16, u16)>, cursor_was: &mut Option<(u16, u16)>) -> Vec<u8> {
        let full = self.front.as_ref().map(|f| f.w != back.w || f.h != back.h).unwrap_or(true);
        let mut body = String::new();
        let mut pen: Option<Style> = None;
        let mut at: Option<(u16, u16)> = None;
        if full {
            body.push_str("\x1b[0m\x1b[H\x1b[2J");
            at = Some((0, 0));
        }
        for y in 0..back.h {
            let mut x = 0u16;
            while x < back.w {
                let i = y as usize * back.w as usize + x as usize;
                let changed = full || self.front.as_ref().map(|f| f.cells[i] != back.cells[i]).unwrap_or(true);
                if !changed {
                    x += 1;
                    continue;
                }
                // Start a run at the beginning of a wide character.
                let mut sx = x;
                if back.cells[i].width == 0 && sx > 0 {
                    sx -= 1;
                }
                if at != Some((sx, y)) {
                    body.push_str(&format!("\x1b[{};{}H", y + 1, sx + 1));
                }
                let mut cx = sx;
                while cx < back.w {
                    let j = y as usize * back.w as usize + cx as usize;
                    let same = !full && self.front.as_ref().map(|f| f.cells[j] == back.cells[j]).unwrap_or(false);
                    if same && cx > x {
                        break;
                    }
                    let cell = back.cells[j];
                    if cell.width == 0 {
                        cx += 1;
                        continue;
                    }
                    if pen != Some(cell.style) {
                        body.push_str(&sgr(cell.style, self.mode));
                        pen = Some(cell.style);
                    }
                    body.push(cell.ch);
                    cx += cell.width as u16;
                }
                at = if cx >= back.w { None } else { Some((cx, y)) };
                x = cx;
            }
        }
        let cursor_changed = *cursor_was != cursor;
        if body.is_empty() && !cursor_changed {
            self.front = Some(back.clone());
            return Vec::new();
        }
        let mut out = String::new();
        out.push_str(SYNC_ON);
        out.push_str("\x1b[?25l");
        out.push_str(&body);
        out.push_str("\x1b[0m");
        if let Some((cx, cy)) = cursor {
            out.push_str(&format!("\x1b[{};{}H\x1b[?25h", cy + 1, cx + 1));
        }
        out.push_str(SYNC_OFF);
        *cursor_was = cursor;
        self.front = Some(back.clone());
        out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> Style {
        Style::new(Color::Rgb(200, 200, 200), Color::Rgb(23, 23, 23))
    }

    #[test]
    fn first_frame_draws_everything_then_nothing() {
        let mut r = Renderer::new(ColorMode::True);
        let mut b = Buffer::new(10, 3, st());
        b.put(0, 0, "hello", st(), 10);
        let mut cur = None;
        let first = r.frame(&b, None, &mut cur);
        let text = String::from_utf8(first).unwrap();
        assert!(text.contains("\x1b[2J") && text.contains("hello"));
        assert!(text.starts_with(SYNC_ON) && text.ends_with(SYNC_OFF));
        assert!(r.frame(&b, None, &mut cur).is_empty(), "unchanged frame writes nothing");
    }

    #[test]
    fn one_changed_cell_writes_one_move_and_one_cell() {
        let mut r = Renderer::new(ColorMode::True);
        let mut b = Buffer::new(10, 3, st());
        let mut cur = None;
        r.frame(&b, None, &mut cur);
        b.set(4, 1, 'x', st());
        let text = String::from_utf8(r.frame(&b, None, &mut cur)).unwrap();
        let body = text.trim_start_matches(SYNC_ON).trim_start_matches("\x1b[?25l");
        assert!(body.starts_with("\x1b[2;5H"), "{body:?}");
        assert_eq!(body.matches('x').count(), 1);
        assert!(!body.contains("\x1b[2J"));
    }

    #[test]
    fn wide_characters_take_two_cells_and_redraw_whole() {
        let mut b = Buffer::new(6, 1, st());
        assert_eq!(b.put(0, 0, "a中b", st(), 6), 4);
        assert_eq!(b.row_text(0), "a中b  ");
        b.set(2, 0, 'z', st());
        assert_eq!(b.row_text(0), "a zb  ");
        let mut r = Renderer::new(ColorMode::True);
        let mut cur = None;
        let mut b2 = Buffer::new(6, 1, st());
        r.frame(&b2, None, &mut cur);
        b2.set(3, 0, '中', st());
        let text = String::from_utf8(r.frame(&b2, None, &mut cur)).unwrap();
        assert!(text.contains("\x1b[1;4H"));
        assert!(text.contains('中'));
        // A wide char that does not fit at the right edge becomes a space.
        let mut b3 = Buffer::new(3, 1, st());
        assert_eq!(b3.put(2, 0, "中", st(), 3), 0);
    }

    #[test]
    fn colors_by_mode() {
        let s = Style::new(Color::Rgb(0x73, 0xda, 0xca), Color::Default).bold();
        assert_eq!(sgr(s, ColorMode::True), "\x1b[0;1;38;2;115;218;202m");
        assert!(sgr(s, ColorMode::Ansi256).contains(";38;5;"));
        assert_eq!(sgr(s, ColorMode::None), "\x1b[0;1m");
        assert_eq!(rgb_to_256(0, 0, 0), 16);
        assert_eq!(rgb_to_256(255, 255, 255), 231);
        assert_eq!(rgb_to_256(0x17, 0x17, 0x17), 233);
    }

    #[test]
    fn cursor_change_alone_is_written() {
        let mut r = Renderer::new(ColorMode::True);
        let b = Buffer::new(4, 2, st());
        let mut cur = None;
        r.frame(&b, None, &mut cur);
        let text = String::from_utf8(r.frame(&b, Some((1, 1)), &mut cur)).unwrap();
        assert!(text.contains("\x1b[2;2H\x1b[?25h"));
        assert!(r.frame(&b, Some((1, 1)), &mut cur).is_empty());
    }
}
