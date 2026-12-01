//! Drawing helpers: boxes, the selected-row look, toggles, the footer, text
//! fields, and dialogs. Focus always has three cues: color, shape, weight.

use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme::{self, lines};
use crate::width::{str_width, truncate};

/// A rounded box with its title as plain text in the top border (as the
/// split view's panes). Focused: teal border, bold title. Unfocused: grey
/// border, grey title.
pub fn draw_box(buf: &mut Buffer, r: Rect, title: &str, focused: bool, ascii: bool) {
    draw_border(buf, r, if focused { theme::FOCUS } else { theme::BORDER }, ascii);
    if !title.is_empty() && r.w > 6 {
        let style = if focused { theme::base().bold() } else { theme::text2() };
        let text = format!(" {title} ");
        buf.put(r.x + 2, r.y, &text, style, r.w - 4);
    }
}

/// A rounded box's border alone, in `color` (the preview of a waiting
/// agent is amber).
pub fn draw_border(buf: &mut Buffer, r: Rect, color: super::render::Color, ascii: bool) {
    if r.w < 2 || r.h < 2 {
        return;
    }
    let l = lines(ascii);
    let border = Style::new(color, theme::SURFACE);
    let (x0, y0, x1, y1) = (r.x, r.y, r.right() - 1, r.bottom() - 1);
    for x in x0 + 1..x1 {
        buf.set(x, y0, l.h, border);
        buf.set(x, y1, l.h, border);
    }
    for y in y0 + 1..y1 {
        buf.set(x0, y, l.v, border);
        buf.set(x1, y, l.v, border);
    }
    buf.set(x0, y0, l.tl, border);
    buf.set(x1, y0, l.tr, border);
    buf.set(x0, y1, l.bl, border);
    buf.set(x1, y1, l.br, border);
}

/// A horizontal divider across a box at row `y`, with an optional label.
pub fn divider(buf: &mut Buffer, r: Rect, y: u16, label: &str, label_style: Style, focused: bool, ascii: bool) {
    let l = lines(ascii);
    let border = Style::new(if focused { theme::FOCUS } else { theme::BORDER }, theme::SURFACE);
    buf.set(r.x, y, l.lt, border);
    for x in r.x + 1..r.right() - 1 {
        buf.set(x, y, l.h, border);
    }
    buf.set(r.right() - 1, y, l.rt, border);
    if !label.is_empty() {
        buf.put(r.x + 2, y, &format!(" {label} "), label_style, r.w.saturating_sub(4));
    }
}

/// Paint row `y` from `x` for `w` columns as selected. In the focused pane:
/// a full-row selection background and bold text (no half block; ASCII
/// mode adds `>`). In an unfocused pane: a faint background only.
pub fn select_row(buf: &mut Buffer, x: u16, y: u16, w: u16, focused: bool, ascii: bool) {
    let r = Rect::new(x, y, w, 1);
    if focused {
        buf.restyle(r, |s| s.bg(theme::SELECT).bold());
        if ascii {
            buf.set(x, y, '>', Style::new(theme::FOCUS, theme::SELECT));
        }
    } else {
        buf.restyle(r, |s| s.bg(theme::SELECT_DIM));
    }
}

/// `[■ on ]` in green or `[ off□]` in dim grey; the word is always there.
pub fn toggle(buf: &mut Buffer, x: u16, y: u16, on: bool, muted: bool, ascii: bool, bg: Style) {
    let edge = if muted { theme::dim() } else { theme::text2() }.bg(bg.bg);
    if on {
        let fill = if muted { theme::dim() } else { Style::new(theme::ON, theme::SURFACE).bold() }.bg(bg.bg);
        buf.put(x, y, "[", edge, 1);
        buf.put(x + 1, y, if ascii { "# on " } else { "■ on " }, fill, 5);
        buf.put(x + 6, y, "]", edge, 1);
    } else {
        let off = theme::dim().bg(bg.bg);
        buf.put(x, y, if ascii { "[ off ]" } else { "[ off□]" }, off, 7);
    }
}

/// Key hints along the bottom bar: keys bold, words dim; `right` flush right.
pub fn footer(buf: &mut Buffer, y: u16, items: &[(&str, &str)], right: &[(&str, &str)]) {
    let w = buf.w;
    buf.fill(Rect::new(0, y, w, 1), theme::bar());
    let mut x = 1u16;
    for (key, word) in items {
        let need = (str_width(key) + 1 + str_width(word) + 2) as u16;
        if x + need > w.saturating_sub(10) {
            break;
        }
        x += buf.put(x, y, key, theme::bar_key(), w - x);
        x += buf.put(x, y, &format!(" {word}  "), theme::bar_dim(), w - x);
    }
    let rw: u16 = right.iter().map(|(k, v)| (str_width(k) + 1 + str_width(v) + 2) as u16).sum();
    let mut rx = w.saturating_sub(rw);
    for (key, word) in right {
        rx += buf.put(rx, y, key, theme::bar_key(), w - rx);
        rx += buf.put(rx, y, &format!(" {word}  "), theme::bar_dim(), w - rx);
    }
}

/// Text clipped to `max` columns with a `…` when cut.
pub fn clip(text: &str, max: usize) -> String {
    if str_width(text) <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    format!("{}…", truncate(text, max - 1))
}

/// A one-line text field.
#[derive(Clone, Debug, Default)]
pub struct Field {
    pub text: String,
    /// Cursor as a char index.
    pub cursor: usize,
    /// Typed in by the person (defaults may then stop following).
    pub touched: bool,
}

impl Field {
    pub fn new(text: &str) -> Self {
        Self { text: text.to_string(), cursor: text.chars().count(), touched: false }
    }

    pub fn set(&mut self, text: &str) {
        self.text = text.to_string();
        self.cursor = text.chars().count();
    }

    fn byte(&self, ci: usize) -> usize {
        self.text.char_indices().nth(ci).map(|(i, _)| i).unwrap_or(self.text.len())
    }

    /// Apply an editing key. Returns true when the key was used.
    pub fn edit(&mut self, key: &Key) -> bool {
        let len = self.text.chars().count();
        match key {
            Key::Char(c) => {
                let at = self.byte(self.cursor);
                self.text.insert(at, *c);
                self.cursor += 1;
                self.touched = true;
            }
            Key::Paste(p) => {
                let clean: String = p.chars().filter(|c| !c.is_control()).collect();
                let at = self.byte(self.cursor);
                self.text.insert_str(at, &clean);
                self.cursor += clean.chars().count();
                self.touched = true;
            }
            Key::Backspace if self.cursor > 0 => {
                let at = self.byte(self.cursor - 1);
                self.text.remove(at);
                self.cursor -= 1;
                self.touched = true;
            }
            Key::Delete if self.cursor < len => {
                let at = self.byte(self.cursor);
                self.text.remove(at);
                self.touched = true;
            }
            Key::Left if self.cursor > 0 => self.cursor -= 1,
            Key::Right if self.cursor < len => self.cursor += 1,
            Key::Home | Key::Ctrl('a') => self.cursor = 0,
            Key::End | Key::Ctrl('e') => self.cursor = len,
            Key::Ctrl('u') => {
                let at = self.byte(self.cursor);
                self.text.drain(..at);
                self.cursor = 0;
                self.touched = true;
            }
            Key::Ctrl('w') => {
                let chars: Vec<char> = self.text.chars().collect();
                let mut start = self.cursor;
                while start > 0 && chars[start - 1] == ' ' {
                    start -= 1;
                }
                while start > 0 && chars[start - 1] != ' ' {
                    start -= 1;
                }
                let (a, b) = (self.byte(start), self.byte(self.cursor));
                self.text.drain(a..b);
                self.cursor = start;
                self.touched = true;
            }
            Key::Backspace | Key::Delete | Key::Left | Key::Right => {}
            _ => return false,
        }
        true
    }

    /// Draw inside `[ ... ]` at (x, y) with width `w`; returns the cursor
    /// cell when `focused`.
    pub fn draw(&self, buf: &mut Buffer, x: u16, y: u16, w: u16, focused: bool) -> Option<(u16, u16)> {
        let inner = w.saturating_sub(2) as usize;
        let edge = Style::new(if focused { theme::FOCUS } else { theme::BORDER }, theme::DIALOG);
        buf.put(x, y, "[", edge, 1);
        buf.put(x + w - 1, y, "]", edge, 1);
        let chars: Vec<char> = self.text.chars().collect();
        // Scroll so the cursor stays visible.
        let mut start = 0;
        let width_to = |a: usize, b: usize| chars[a..b].iter().map(|c| crate::width::char_width(*c)).sum::<usize>();
        while width_to(start, self.cursor) >= inner && start < self.cursor {
            start += 1;
        }
        let visible: String = chars[start..].iter().collect();
        let style = Style::new(theme::TEXT, theme::DIALOG);
        buf.fill(Rect::new(x + 1, y, inner as u16, 1), style);
        buf.put(x + 1, y, &visible, style, inner as u16);
        if focused {
            Some((x + 1 + width_to(start, self.cursor) as u16, y))
        } else {
            None
        }
    }
}

/// A centered dialog box on the dialog surface; returns its inner rect.
pub fn dialog(buf: &mut Buffer, w: u16, h: u16, title: &str, ascii: bool) -> Rect {
    let w = w.min(buf.w.saturating_sub(2));
    let h = h.min(buf.h.saturating_sub(2));
    let r = Rect::new((buf.w - w) / 2, (buf.h - h) / 2, w, h);
    buf.fill(r, Style::new(theme::TEXT, theme::DIALOG));
    let l = lines(ascii);
    let border = Style::new(theme::FOCUS, theme::DIALOG);
    for x in r.x + 1..r.right() - 1 {
        buf.set(x, r.y, l.h, border);
        buf.set(x, r.bottom() - 1, l.h, border);
    }
    for y in r.y + 1..r.bottom() - 1 {
        buf.set(r.x, y, l.v, border);
        buf.set(r.right() - 1, y, l.v, border);
    }
    buf.set(r.x, r.y, l.tl, border);
    buf.set(r.right() - 1, r.y, l.tr, border);
    buf.set(r.x, r.bottom() - 1, l.bl, border);
    buf.set(r.right() - 1, r.bottom() - 1, l.br, border);
    buf.put(r.x + 2, r.y, &format!(" {title} "), Style::new(theme::TEXT, theme::DIALOG).bold(), w.saturating_sub(4));
    Rect::new(r.x + 2, r.y + 1, w.saturating_sub(4), h.saturating_sub(2))
}

/// A button: `[ Label ]`, filled teal when focused.
pub fn button(buf: &mut Buffer, x: u16, y: u16, label: &str, focused: bool) -> u16 {
    let text = format!("[ {label} ]");
    let style = if focused { theme::focus_block() } else { Style::new(theme::TEXT2, theme::DIALOG) };
    buf.put(x, y, &text, style, str_width(&text) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_editing() {
        let mut f = Field::new("abc");
        assert!(f.edit(&Key::Left));
        assert!(f.edit(&Key::Char('X')));
        assert_eq!(f.text, "abXc");
        f.edit(&Key::Ctrl('a'));
        f.edit(&Key::Delete);
        assert_eq!(f.text, "bXc");
        f.edit(&Key::End);
        f.edit(&Key::Backspace);
        assert_eq!(f.text, "bX");
        f.set("one two");
        f.edit(&Key::Ctrl('w'));
        assert_eq!(f.text, "one ");
        f.edit(&Key::Ctrl('u'));
        assert_eq!(f.text, "");
        f.edit(&Key::Paste("a\nb".into()));
        assert_eq!(f.text, "ab");
        assert!(!f.edit(&Key::Enter));
    }

    #[test]
    fn clip_adds_ellipsis() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
    }

    /// Box titles are plain text in the border (no filled block); a
    /// selected row is a full-row background with no half block.
    #[test]
    fn titles_are_plain_and_selection_has_no_half_block() {
        for focused in [true, false] {
            let mut buf = Buffer::new(30, 5, theme::base());
            draw_box(&mut buf, Rect::new(0, 0, 30, 5), "AGENTS", focused, false);
            assert!(buf.row_text(0).starts_with("╭─ AGENTS ─"), "{}", buf.row_text(0));
            for x in 2..10 {
                assert_eq!(buf.get(x, 0).unwrap().style.bg, theme::SURFACE, "no filled title");
            }
            assert_eq!(buf.get(3, 0).unwrap().style.bold, focused);
            select_row(&mut buf, 1, 2, 28, focused, false);
            assert_eq!(buf.get(1, 2).unwrap().ch, ' ');
            assert_eq!(buf.get(20, 2).unwrap().style.bg, if focused { theme::SELECT } else { theme::SELECT_DIM });
        }
        let mut buf = Buffer::new(30, 5, theme::base());
        select_row(&mut buf, 1, 2, 28, true, true);
        assert_eq!(buf.get(1, 2).unwrap().ch, '>', "ASCII keeps its marker");
        let mut buf = Buffer::new(60, 20, theme::base());
        dialog(&mut buf, 40, 10, "NEW AGENT", false);
        assert!((0..20).any(|y| buf.row_text(y).contains("╭─ NEW AGENT ─")));
        assert!(buf.cells.iter().all(|c| c.style.bg != theme::FOCUS), "no filled dialog title");
    }
}
