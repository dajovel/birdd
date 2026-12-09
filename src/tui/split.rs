//! Split panes: up to four agents on screen at once, each in its own pane
//! with a rounded border and its title in the top border (a state-coloured
//! dot and the agent name). Typing goes
//! to the focused pane (teal border); the leader (Ctrl-] by default)
//! commands the layout:
//!
//! - leader `s` (or a right-click with `tui.mouse` on): the pane menu:
//!   Split right, Split down, Swap agent, Close pane
//! - leader arrows: move focus; `z`: zoom / unzoom; `x`: close the pane (the
//!   agent keeps running); `w`: swap agent; `m`: change model (asks first)
//! - leader `d` / `q`: back to the app; leader leader: one real leader byte
//!
//! No header and no footer: `birdd` and the daemon dot sit in the top
//! border of the top-left pane; the waiting hint, `Ctrl-] ?`, notes, the
//! first-run hint, and LEADER sit in the bottom border of the pane in the
//! bottom-right corner. Every row goes to the panes.
//!
//! Each pane holds its own attach (write mode, observe when someone else
//! writes) sized to the pane, so every agent fills its pane. The layout is
//! saved (`tui-layout.json` next to `config.json`) and comes back on the
//! next start when it was open at quit.

use super::attach::{self, Arrow, Cmd, Leader, LeaderFilter};
use super::input::{Decoder, Key, Mouse, MouseKind};
use super::render::{Buffer, Color, Rect, Renderer, Style};
use super::ui::{self, Field};
use super::{agents, data, term, theme, App};
use crate::attach::{frame, input_frames, resize_frame, FRAME_DETACH};
use crate::vt::Vt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// At most this many panes.
pub const MAX: usize = 4;
pub const FILE: &str = "tui-layout.json";
/// Saved once the first-run key hint has been shown (next to the layout).
pub const HINT_FILE: &str = "tui-split-hint";
/// How long the first-run key hint stays in the footer (a key ends it).
const HINT_FOR: Duration = Duration::from_secs(8);
/// The first-run footer: every split key, once per install.
/// Every leader key, shown while the leader waits for its second key.
pub const LEADER_KEYS: &str = "LEADER: s split · ←↑↓→ focus · z zoom · x close pane · a next waiting · w swap · m model · d back · ? keys";
pub const FIRST_HINT: &str = "Ctrl-] then s split · ←↑↓→ focus · z zoom · x close · a next waiting · d back · ? all keys";

/// A new leader byte from the settings: a fresh filter for it (a pending
/// leader of the old key is dropped). True when it changed.
pub fn sync_leader(filter: &mut LeaderFilter, app: &App) -> bool {
    if filter.leader == app.opts.leader {
        return false;
    }
    *filter = LeaderFilter::new(app.opts.leader);
    true
}

/// The configured leader as it reads (`Ctrl-]` by default, `tui.leader`).
pub fn lname(app: &App) -> String {
    attach::leader_name(app.opts.leader)
}
const MIN_W: u16 = 16;
const MIN_H: u16 = 6;

// Layout --------------------------------------------------------------------

/// A layout tree: a pane (one agent), or two halves side by side
/// (`down: false`) or stacked (`down: true`).
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Leaf(String),
    Split { down: bool, ratio: f32, a: Box<Node>, b: Box<Node> },
}

fn split_rect(r: Rect, down: bool, ratio: f32) -> (Rect, Rect) {
    if down {
        let ah = ((r.h as f32 * ratio).round() as u16).clamp(MIN_H.min(r.h / 2), r.h.saturating_sub(MIN_H.min(r.h / 2)));
        (Rect::new(r.x, r.y, r.w, ah), Rect::new(r.x, r.y + ah, r.w, r.h - ah))
    } else {
        let aw = ((r.w as f32 * ratio).round() as u16).clamp(MIN_W.min(r.w / 2), r.w.saturating_sub(MIN_W.min(r.w / 2)));
        (Rect::new(r.x, r.y, aw, r.h), Rect::new(r.x + aw, r.y, r.w - aw, r.h))
    }
}

impl Node {
    fn leaves(&self, out: &mut Vec<String>) {
        match self {
            Node::Leaf(n) => out.push(n.clone()),
            Node::Split { a, b, .. } => {
                a.leaves(out);
                b.leaves(out);
            }
        }
    }

    fn rects(&self, r: Rect, out: &mut Vec<(String, Rect)>) {
        match self {
            Node::Leaf(n) => out.push((n.clone(), r)),
            Node::Split { down, ratio, a, b } => {
                let (ra, rb) = split_rect(r, *down, *ratio);
                a.rects(ra, out);
                b.rects(rb, out);
            }
        }
    }

    /// Where the dividers are: (path to the split, side by side or stacked,
    /// the split's whole rect, the divider's column or row).
    fn dividers(&self, r: Rect, path: &mut Vec<bool>, out: &mut Vec<(Vec<bool>, bool, Rect, u16)>) {
        if let Node::Split { down, ratio, a, b } = self {
            let (ra, rb) = split_rect(r, *down, *ratio);
            out.push((path.clone(), *down, r, if *down { rb.y } else { rb.x }));
            path.push(false);
            a.dividers(ra, path, out);
            path.pop();
            path.push(true);
            b.dividers(rb, path, out);
            path.pop();
        }
    }

    fn at(&mut self, path: &[bool]) -> Option<&mut Node> {
        match (path.split_first(), self) {
            (None, n) => Some(n),
            (Some((side, rest)), Node::Split { a, b, .. }) => if *side { b.at(rest) } else { a.at(rest) },
            _ => None,
        }
    }

    fn split_leaf(&mut self, name: &str, down: bool, new: &str) -> bool {
        match self {
            Node::Leaf(n) if n == name => {
                let old = std::mem::replace(self, Node::Leaf(String::new()));
                *self = Node::Split { down, ratio: 0.5, a: Box::new(old), b: Box::new(Node::Leaf(new.to_string())) };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split_leaf(name, down, new) || b.split_leaf(name, down, new),
        }
    }

    /// This tree without the pane `name` (None: nothing is left).
    fn without(self, name: &str) -> Option<Node> {
        match self {
            Node::Leaf(n) if n == name => None,
            Node::Leaf(n) => Some(Node::Leaf(n)),
            Node::Split { down, ratio, a, b } => match (a.without(name), b.without(name)) {
                (Some(a), Some(b)) => Some(Node::Split { down, ratio, a: Box::new(a), b: Box::new(b) }),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            },
        }
    }

    fn rename(&mut self, old: &str, new: &str) {
        match self {
            Node::Leaf(n) if n == old => *n = new.to_string(),
            Node::Leaf(_) => {}
            Node::Split { a, b, .. } => {
                a.rename(old, new);
                b.rename(old, new);
            }
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Node::Leaf(n) => json!({"pane": n}),
            Node::Split { down, ratio, a, b } => json!({"split": if *down { "down" } else { "right" }, "ratio": ratio, "a": a.to_json(), "b": b.to_json()}),
        }
    }

    fn from_json(v: &Value, depth: usize) -> Option<Node> {
        if depth > 8 {
            return None;
        }
        if let Some(n) = v["pane"].as_str() {
            return crate::name::validate(n).then(|| Node::Leaf(n.to_string()));
        }
        let down = match v["split"].as_str()? {
            "down" => true,
            "right" => false,
            _ => return None,
        };
        let ratio = (v["ratio"].as_f64().unwrap_or(0.5) as f32).clamp(0.15, 0.85);
        Some(Node::Split { down, ratio, a: Box::new(Node::from_json(&v["a"], depth + 1)?), b: Box::new(Node::from_json(&v["b"], depth + 1)?) })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub root: Node,
    pub focus: String,
    pub zoom: bool,
}

impl Layout {
    pub fn single(name: &str) -> Self {
        Self { root: Node::Leaf(name.to_string()), focus: name.to_string(), zoom: false }
    }

    pub fn leaves(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.root.leaves(&mut out);
        out
    }

    pub fn count(&self) -> usize {
        self.leaves().len()
    }

    pub fn full(&self) -> bool {
        self.count() >= MAX
    }

    /// Split the focused pane; the new pane (agent `new`) gets the focus.
    pub fn split(&mut self, down: bool, new: &str) -> Result<(), String> {
        if self.full() {
            return Err(format!("{MAX} panes at most: close one to split"));
        }
        if self.leaves().iter().any(|n| n == new) {
            return Err(format!("{new} is already on screen"));
        }
        let focus = self.focus.clone();
        if !self.root.split_leaf(&focus, down, new) {
            return Err("no pane has the focus".into());
        }
        self.focus = new.to_string();
        self.zoom = false;
        Ok(())
    }

    /// Close a pane. False when it was the last one (nothing is left).
    pub fn close(&mut self, name: &str) -> bool {
        let order = self.leaves();
        let at = order.iter().position(|n| n == name).unwrap_or(0);
        let root = std::mem::replace(&mut self.root, Node::Leaf(String::new()));
        match root.without(name) {
            Some(rest) => {
                self.root = rest;
                if self.focus == name {
                    let left = self.leaves();
                    self.focus = left[at.min(left.len() - 1).saturating_sub(if at > 0 { 1 } else { 0 })].clone();
                }
                self.zoom = false;
                true
            }
            None => false,
        }
    }

    /// Show agent `new` in the focused pane.
    pub fn swap(&mut self, new: &str) -> Result<(), String> {
        if self.leaves().iter().any(|n| n == new) {
            return Err(format!("{new} is already on screen"));
        }
        let old = self.focus.clone();
        self.root.rename(&old, new);
        self.focus = new.to_string();
        Ok(())
    }

    pub fn rename(&mut self, old: &str, new: &str) {
        self.root.rename(old, new);
        if self.focus == old {
            self.focus = new.to_string();
        }
    }

    /// Each visible pane and its rect; zoomed, only the focused one.
    pub fn rects(&self, area: Rect) -> Vec<(String, Rect)> {
        if self.zoom {
            return vec![(self.focus.clone(), area)];
        }
        let mut out = Vec::new();
        self.root.rects(area, &mut out);
        out
    }

    /// Move the focus to the nearest pane in that direction.
    pub fn move_focus(&mut self, area: Rect, dir: Arrow) -> bool {
        let mut all = Vec::new();
        self.root.rects(area, &mut all);
        let Some((_, f)) = all.iter().find(|(n, _)| *n == self.focus).cloned() else {
            return false;
        };
        let overlap = |a0: u16, a1: u16, b0: u16, b1: u16| a0 < b1 && b0 < a1;
        let best = all
            .iter()
            .filter(|(n, _)| *n != self.focus)
            .filter_map(|(n, r)| {
                let d = match dir {
                    Arrow::Right if r.x >= f.right() && overlap(r.y, r.bottom(), f.y, f.bottom()) => r.x - f.right(),
                    Arrow::Left if r.right() <= f.x && overlap(r.y, r.bottom(), f.y, f.bottom()) => f.x - r.right(),
                    Arrow::Down if r.y >= f.bottom() && overlap(r.x, r.right(), f.x, f.right()) => r.y - f.bottom(),
                    Arrow::Up if r.bottom() <= f.y && overlap(r.x, r.right(), f.x, f.right()) => f.y - r.bottom(),
                    _ => return None,
                };
                // Prefer the pane level with this one's top-left corner.
                let side = match dir {
                    Arrow::Left | Arrow::Right => r.y.abs_diff(f.y),
                    _ => r.x.abs_diff(f.x),
                };
                Some(((d, side), n.clone()))
            })
            .min_by_key(|(k, _)| *k);
        match best {
            Some((_, n)) => {
                self.focus = n;
                true
            }
            None => false,
        }
    }

    /// The next or previous pane, in order.
    pub fn cycle(&mut self, delta: isize) {
        let order = self.leaves();
        let at = order.iter().position(|n| *n == self.focus).unwrap_or(0) as isize;
        let n = order.len() as isize;
        self.focus = order[((at + delta) % n + n) as usize % n as usize].clone();
    }

    /// Drop panes whose agent is gone. False when nothing is left.
    pub fn retain(&mut self, alive: impl Fn(&str) -> bool) -> bool {
        for name in self.leaves() {
            if !alive(&name) && !self.close(&name) {
                return false;
            }
        }
        true
    }

    pub fn to_json(&self, open: bool) -> Value {
        json!({"version": 1, "open": open, "focus": self.focus, "zoom": self.zoom, "root": self.root.to_json()})
    }

    /// The layout and whether it was open.
    pub fn from_json(v: &Value) -> Option<(Layout, bool)> {
        let root = Node::from_json(&v["root"], 0)?;
        let mut l = Layout { root, focus: v["focus"].as_str().unwrap_or("").to_string(), zoom: v["zoom"] == true };
        let leaves = l.leaves();
        if leaves.len() > MAX || (1..leaves.len()).any(|i| leaves[..i].contains(&leaves[i])) {
            return None;
        }
        if !leaves.contains(&l.focus) {
            l.focus = leaves[0].clone();
        }
        Some((l, v["open"] == true))
    }
}

pub fn save(layout: &Layout, open: bool) {
    let _ = crate::config::write_private_file(FILE, format!("{}\n", layout.to_json(open)).as_bytes());
}

pub fn load() -> Option<(Layout, bool)> {
    let path = crate::config::dir().ok()?.join(FILE);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.len() > 64 << 10 {
        return None;
    }
    Layout::from_json(&serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?)
}

/// Where a pane's agent is drawn: under the title bar (the pane's top
/// row), inside the side borders, above the bottom border.
pub fn content(r: Rect) -> Rect {
    Rect::new(r.x + 1, r.y + 1, r.w.saturating_sub(2), r.h.saturating_sub(2))
}

/// Is this agent waiting for an answer?
fn waiting_on(app: &App, name: &str) -> bool {
    app.agents.panes.iter().any(|p| agents::name_of(p) == name && agents::state_of(p) == theme::State::Waiting)
}

/// The next waiting pane after the focused one, in layout order, wrapping
/// around; the focused pane itself comes last. None when none waits.
pub fn next_waiting(leaves: &[String], focus: &str, waiting: &dyn Fn(&str) -> bool) -> Option<String> {
    let at = leaves.iter().position(|n| n == focus).unwrap_or(0);
    (1..=leaves.len()).map(|i| &leaves[(at + i) % leaves.len()]).find(|n| waiting(n)).cloned()
}

/// The first-run key hint: true (and remembered) the first time only.
pub fn first_hint() -> bool {
    let Ok(dir) = crate::config::dir() else { return false };
    if std::fs::symlink_metadata(dir.join(HINT_FILE)).is_ok() {
        return false;
    }
    crate::config::write_private_file(HINT_FILE, b"shown\n").is_ok()
}

/// A pane's border colour: amber while its agent waits (even when
/// focused: focus still shows as the bold name), teal when focused, grey.
pub fn border_color(st: theme::State, focused: bool) -> Color {
    if st == theme::State::Waiting {
        theme::WAITING
    } else if focused {
        theme::FOCUS
    } else {
        theme::BORDER
    }
}

/// A pane's frame: a rounded border on all four corners (teal when
/// focused), like a Neovim float with `border = "rounded"`; the title sits
/// in the top border (`╭─ ● name ───╮`), drawn by `draw_pane`. Only box
/// drawing, no half blocks. Panes next to each other have their borders in
/// adjacent columns (or rows): no blank cells between them.
pub fn draw_frame(buf: &mut Buffer, r: Rect, color: Color, ascii: bool) {
    if r.w < 2 || r.h < 2 {
        return;
    }
    let border = Style::new(color, theme::SURFACE);
    let (x0, y0, x1, y1) = (r.x, r.y, r.right() - 1, r.bottom() - 1);
    let (v, h, tl, tr, bl, br) = if ascii { ('|', '-', '+', '+', '+', '+') } else { ('│', '─', '╭', '╮', '╰', '╯') };
    for y in y0 + 1..y1 {
        buf.set(x0, y, v, border);
        buf.set(x1, y, v, border);
    }
    for x in x0 + 1..x1 {
        buf.set(x, y0, h, border);
        buf.set(x, y1, h, border);
    }
    buf.set(x0, y0, tl, border);
    buf.set(x1, y0, tr, border);
    buf.set(x0, y1, bl, border);
    buf.set(x1, y1, br, border);
}

/// The whole title in the top border, at most `room` columns: ` ● name `,
/// with `  observe` when observing. A long name is cut with `…` so that
/// `observe` always fits.
pub fn title_line(name: &str, st: theme::State, gone: bool, focused: bool, observe: bool, room: u16, ascii: bool) -> Vec<(String, Style)> {
    let bg = theme::SURFACE;
    let tail = if observe { "  observe" } else { "" };
    // " ● " before the name, the tail and one space after it.
    let fixed = 3 + tail.len() + 1;
    let max = (room as usize).saturating_sub(fixed).max(1);
    let shown = ui::clip(name, max);
    let mut segs = title_segs(&shown, st, gone, focused, bg, ascii);
    if observe {
        segs.push((tail.into(), Style::new(theme::WAITING, bg)));
    }
    segs.push((" ".into(), Style::new(theme::TEXT, bg)));
    segs
}

/// The title bar's text: the state dot in the state's colour, then the
/// agent name (bold when focused). No harness, model, or state word: the
/// model can change mid-session, and the colour says the state.
pub fn title_segs(name: &str, st: theme::State, gone: bool, focused: bool, bg: Color, ascii: bool) -> Vec<(String, Style)> {
    let (dot, color) = if gone { (theme::State::Unknown.glyph(ascii), theme::DIM) } else { (st.glyph(ascii), st.color()) };
    let dot = dot.to_string();
    let name_style = if focused { Style::new(theme::TEXT, bg).bold() } else { Style::new(theme::TEXT2, bg) };
    vec![(" ".into(), Style::new(theme::TEXT, bg)), (dot, Style::new(color, bg)), (" ".into(), Style::new(theme::TEXT, bg)), (name.to_string(), name_style)]
}

// Connections ---------------------------------------------------------------

/// One pane's attach: write mode, or observe when someone else writes.
pub struct Conn {
    pub stream: Option<UnixStream>,
    pub vt: Vt,
    pub write: bool,
    pub error: Option<String>,
    pub asked: (u16, u16),
    pub retry: Instant,
    /// Rows scrolled back in this pane's local history.
    pub scroll_back: usize,
}

impl Conn {
    pub fn open(rt: &Path, name: &str, size: (u16, u16)) -> Self {
        let params = |mode: &str| json!({"name": name, "mode": mode, "cols": size.0.max(1), "rows": size.1.max(1)});
        let mut write = true;
        let mut got = super::preview::handshake(rt, params("write"));
        if matches!(&got, Err(e) if e.starts_with("attach_busy")) {
            write = false;
            got = super::preview::handshake(rt, params("observe"));
        }
        let retry = Instant::now() + Duration::from_secs(1);
        match got {
            Ok((stream, rest, reply)) => {
                let cols = reply["cols"].as_u64().unwrap_or(size.0 as u64) as usize;
                let rows = reply["rows"].as_u64().unwrap_or(size.1 as u64) as usize;
                let mut vt = Vt::new(cols.max(1), rows.max(1));
                vt.feed(&rest);
                let _ = stream.set_nonblocking(true);
                Self { stream: Some(stream), vt, write, error: None, asked: size, retry, scroll_back: 0 }
            }
            Err(e) => Self { stream: None, vt: Vt::new(1, 1), write: false, error: Some(e), asked: size, retry, scroll_back: 0 },
        }
    }

    pub fn fd(&self) -> Option<i32> {
        self.stream.as_ref().map(|s| s.as_raw_fd())
    }

    /// Read what arrived. False when the stream ended.
    pub fn pump(&mut self) -> bool {
        let Some(stream) = self.stream.as_mut() else { return false };
        let mut tmp = [0u8; 32 * 1024];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => self.vt.feed(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        self.stream = None;
        self.retry = Instant::now() + Duration::from_millis(500);
        false
    }

    /// Size the agent to its pane (once per new size). birdd holds the
    /// agent's state through the redraw that follows.
    pub fn fit(&mut self, size: (u16, u16)) {
        if size == self.asked || size.0 == 0 || size.1 == 0 {
            return;
        }
        self.asked = size;
        if let Some(stream) = self.stream.as_mut() {
            if attach::write_blocking(stream, &resize_frame(size.0, size.1)).is_ok() {
                self.vt.resize(size.0 as usize, size.1 as usize);
            }
        }
    }

    pub fn send(&mut self, bytes: &[u8]) {
        let out = attach::translate(bytes, self.vt.mode(1), self.vt.mode(2004));
        if let Some(stream) = self.stream.as_mut() {
            if !out.is_empty() && attach::write_blocking(stream, &input_frames(&out)).is_err() {
                self.stream = None;
            }
        }
    }

    pub fn close(&mut self) {
        if let Some(mut s) = self.stream.take() {
            let _ = attach::write_blocking(&mut s, &frame(FRAME_DETACH, &[]));
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

// Overlays ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Split(bool),
    Swap,
    Model,
    Close,
    Zoom,
    Focus(Arrow),
    Detach,
    Menu,
    Keys,
    NextWaiting,
}

/// The pane menu's rows: (glyph, label, key shown, action).
pub const MENU: [(&str, &str, &str, Act); 4] = [
    ("→", "Split right", "→", Act::Split(false)),
    ("↓", "Split down", "↓", Act::Split(true)),
    ("⇄", "Swap agent…", "w", Act::Swap),
    ("✕", "Close pane", "x", Act::Close),
];

/// The keys panel's rows: (keys, what, action or None for a note).
pub fn key_rows(lname: &str) -> Vec<(String, &'static str, Option<Act>)> {
    vec![
        (format!("{lname} s"), "split menu (right-click works too)", Some(Act::Menu)),
        (format!("{lname} ←↑↓→"), "move focus to the next pane", Some(Act::Focus(Arrow::Right))),
        (format!("{lname} z"), "zoom this pane / back", Some(Act::Zoom)),
        (format!("{lname} x"), "close pane (the agent keeps running)", Some(Act::Close)),
        (format!("{lname} a"), "jump to the next waiting pane", Some(Act::NextWaiting)),
        (format!("{lname} w"), "swap in another agent", Some(Act::Swap)),
        (format!("{lname} m"), "change model (asks: restarts)", Some(Act::Model)),
        (format!("{lname} d"), "detach: back to the agent list", Some(Act::Detach)),
        (format!("{lname} {lname}"), "sends one real leader key", None),
        ("click".into(), "focus a pane; type goes to it", None),
        ("drag".into(), "a divider resizes the panes", None),
        (format!("{MAX} panes"), "at most; Split is greyed out then", None),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Split(bool),
    Swap,
}

/// The new-pane picker: an agent not on screen, or a new one.
pub struct Picker {
    pub purpose: Purpose,
    /// Agents not on screen: (name, harness, model, state, cwd).
    pub list: Vec<(String, String, String, theme::State, String)>,
    pub sel: usize,
    /// 0: the list; 1 tool, 2 model, 3 folder, 4 name, 5 open, 6 cancel.
    pub focus: usize,
    pub tools: Vec<String>,
    pub tool: usize,
    pub model: Field,
    pub folder: Field,
    pub name: Field,
}

impl Picker {
    /// The name `bird new` would pick: `<tool>-<folder>`, then -2, -3.
    pub fn auto_name(&self, taken: &[String]) -> String {
        let tool = self.tools.get(self.tool).cloned().unwrap_or_default();
        let folder = self.folder.text.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        let clean: String = folder.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
        let base = if clean.is_empty() { tool } else { format!("{tool}-{clean}") };
        let mut name = base.clone();
        let mut n = 2;
        while taken.contains(&name) {
            name = format!("{base}-{n}");
            n += 1;
        }
        name
    }
}

/// Change model: pick or type one, then confirm (the agent restarts).
pub struct ModelPick {
    pub name: String,
    pub current: Option<String>,
    pub options: Vec<String>,
    /// Index into options; options.len() is the "other" text field.
    pub sel: usize,
    pub other: Field,
    pub waiting: bool,
    /// The second step: the warning and the Restart button.
    pub confirm: bool,
}

impl ModelPick {
    pub fn chosen(&self) -> Option<String> {
        let m = if self.sel < self.options.len() { self.options[self.sel].clone() } else { self.other.text.trim().to_string() };
        (!m.is_empty()).then_some(m)
    }
}

pub enum Overlay {
    Menu { sel: usize, at: Option<(u16, u16)> },
    Picker(Box<Picker>),
    Model(Box<ModelPick>),
    Keys { sel: usize },
}

// The workspace -------------------------------------------------------------

pub struct Workspace {
    pub layout: Layout,
    pub conns: HashMap<String, Conn>,
    pub overlay: Option<Overlay>,
    pub note: Option<(String, bool, Instant)>,
    pub pending: bool,
    pub w: u16,
    pub h: u16,
    /// A divider being dragged: its split's path.
    pub drag: Option<Vec<bool>>,
    /// Agents just started here, not in the app's list yet: kept a while.
    pub fresh: Vec<(String, Instant)>,
    /// The first-run key hint in the footer, until then (a key ends it).
    pub hint: Option<Instant>,
}

pub enum End {
    Detached,
    Quit,
}

impl Workspace {
    pub fn new(layout: Layout, w: u16, h: u16) -> Self {
        Self { layout, conns: HashMap::new(), overlay: None, note: None, pending: false, w, h, drag: None, fresh: Vec::new(), hint: None }
    }

    /// The whole screen: no header, no footer.
    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.note = Some((text.into(), error, Instant::now() + Duration::from_secs(4)));
    }

    fn changed(&mut self) {
        save(&self.layout, true);
    }

    /// Open the overlay or run the action for one command.
    pub fn act(&mut self, app: &App, act: Act) -> Option<End> {
        match act {
            Act::Menu => {
                let sel = if self.layout.full() { 2 } else { 0 };
                self.overlay = Some(Overlay::Menu { sel, at: None });
            }
            Act::Split(down) => {
                if self.layout.full() {
                    self.say(format!("{MAX} panes at most: close one to split"), true);
                } else {
                    self.overlay = Some(Overlay::Picker(Box::new(self.picker(app, Purpose::Split(down)))));
                }
            }
            Act::Swap => self.overlay = Some(Overlay::Picker(Box::new(self.picker(app, Purpose::Swap)))),
            Act::Model => self.overlay = Some(Overlay::Model(Box::new(self.model_pick(app)))),
            Act::Close => {
                let name = self.layout.focus.clone();
                if let Some(mut c) = self.conns.remove(&name) {
                    c.close();
                }
                if !self.layout.close(&name) {
                    save(&Layout::single(&name), false);
                    return Some(End::Detached);
                }
                self.changed();
                self.say(format!("closed the pane; {name} keeps running"), false);
            }
            Act::Zoom => {
                self.layout.zoom = !self.layout.zoom;
                self.changed();
            }
            Act::Focus(d) => {
                if self.layout.zoom {
                    self.say(format!("zoomed: {} z first to move between panes", lname(app)), false);
                } else if self.layout.move_focus(self.area(), d) {
                    self.changed();
                }
            }
            Act::Detach => return Some(End::Detached),
            Act::Keys => self.overlay = Some(Overlay::Keys { sel: 0 }),
            Act::NextWaiting => {
                let waiting = |n: &str| waiting_on(app, n);
                match next_waiting(&self.layout.leaves(), &self.layout.focus, &waiting) {
                    Some(n) if n != self.layout.focus => {
                        self.layout.focus = n;
                        self.changed();
                    }
                    Some(_) => {}
                    None => self.say("no pane is waiting", false),
                }
            }
        }
        None
    }

    pub fn picker(&self, app: &App, purpose: Purpose) -> Picker {
        let shown = self.layout.leaves();
        let list = app
            .agents
            .panes
            .iter()
            .filter(|p| !shown.contains(&agents::name_of(p).to_string()))
            .map(|p| {
                (
                    agents::name_of(p).to_string(),
                    harness_of(p),
                    p["model"].as_str().unwrap_or("").to_string(),
                    agents::state_of(p),
                    super::dialog::tilde(p["cwd"].as_str().unwrap_or("")),
                )
            })
            .collect::<Vec<_>>();
        let tools: Vec<String> = app.harnesses.iter().filter(|h| h["enabled"] != false).filter_map(|h| h["name"].as_str().map(String::from)).collect();
        let tools = if tools.is_empty() { vec!["claude".into(), "codex".into(), "grok".into()] } else { tools };
        // Start from the focused agent's folder and tool.
        let here = app.agents.panes.iter().find(|p| agents::name_of(p) == self.layout.focus);
        let folder = here.map(|p| super::dialog::tilde(p["cwd"].as_str().unwrap_or(""))).unwrap_or_default();
        let tool = here.and_then(|p| tools.iter().position(|t| *t == harness_of(p))).unwrap_or(0);
        let focus = if list.is_empty() { 1 } else { 0 };
        Picker { purpose, list, sel: 0, focus, tools, tool, model: Field::default(), folder: Field::new(&folder), name: Field::default() }
    }

    pub fn model_pick(&self, app: &App) -> ModelPick {
        let name = self.layout.focus.clone();
        let p = app.agents.panes.iter().find(|p| agents::name_of(p) == name);
        let harness = p.map(harness_of).unwrap_or_default();
        let current = p.and_then(|p| p["model_requested"].as_str().or(p["model"].as_str())).map(String::from);
        let mut options: Vec<String> = Vec::new();
        if harness == "claude" {
            options.extend(["opus", "sonnet", "haiku"].map(String::from));
        }
        for q in &app.agents.panes {
            if harness_of(q) == harness {
                if let Some(m) = q["model_requested"].as_str() {
                    options.push(m.to_string());
                }
            }
        }
        if let Some(c) = &current {
            options.push(c.clone());
        }
        let mut seen = Vec::new();
        options.retain(|m| !m.contains(' ') && !seen.contains(m) && {
            seen.push(m.clone());
            true
        });
        let waiting = p.is_some_and(|p| agents::state_of(p) == theme::State::Waiting);
        let sel = options.iter().position(|m| Some(m) != current.as_ref()).unwrap_or(options.len());
        ModelPick { name, current, options, sel, other: Field::default(), waiting, confirm: false }
    }

    /// A key while an overlay is open.
    pub fn overlay_key(&mut self, app: &mut App, key: Key) -> Option<End> {
        let Some(ov) = self.overlay.take() else { return None };
        let close = matches!(key, Key::Esc | Key::Ctrl('c'));
        match ov {
            Overlay::Menu { mut sel, at } => {
                let full = self.layout.full();
                let usable = |i: usize| !(full && i < 2);
                let pick = match key {
                    Key::Up | Key::Char('k') => {
                        let mut i = sel;
                        while i > 0 {
                            i -= 1;
                            if usable(i) {
                                sel = i;
                                break;
                            }
                        }
                        None
                    }
                    Key::Down | Key::Char('j') => {
                        sel = (sel + 1).min(MENU.len() - 1);
                        None
                    }
                    Key::Enter => Some(MENU[sel].3),
                    Key::Right => Some(Act::Split(false)),
                    Key::Left => None,
                    Key::Char('w') => Some(Act::Swap),
                    Key::Char('x') => Some(Act::Close),
                    Key::Char('z') => Some(Act::Zoom),
                    Key::Char('q') => return None,
                    _ if close => return None,
                    _ => None,
                };
                // Down from the menu is "Split down" only as a shortcut when
                // the selection is already on it; plain Down moves.
                match pick {
                    Some(Act::Split(_)) if full => {
                        self.say(format!("{MAX} panes at most: close one to split"), true);
                        self.overlay = Some(Overlay::Menu { sel, at });
                    }
                    Some(a) => return self.act(app, a),
                    None => self.overlay = Some(Overlay::Menu { sel, at }),
                }
            }
            Overlay::Keys { mut sel } => {
                let rows = key_rows(&lname(app));
                match key {
                    Key::Up | Key::Char('k') => sel = sel.saturating_sub(1),
                    Key::Down | Key::Char('j') => sel = (sel + 1).min(rows.len() - 1),
                    Key::Enter => {
                        if let Some(a) = rows[sel].2 {
                            return self.act(app, a);
                        }
                    }
                    Key::Char('?') | Key::Char('q') => return None,
                    _ if close => return None,
                    _ => {}
                }
                self.overlay = Some(Overlay::Keys { sel });
            }
            Overlay::Picker(mut p) => {
                if close {
                    return None;
                }
                let n = p.list.len();
                match (p.focus, &key) {
                    (_, Key::Tab) => p.focus = if p.focus >= 6 { if n > 0 { 0 } else { 1 } } else { p.focus + 1 },
                    (_, Key::BackTab) => p.focus = if p.focus <= (if n > 0 { 0 } else { 1 }) { 6 } else { p.focus - 1 },
                    (0, Key::Up | Key::Char('k')) => p.sel = p.sel.saturating_sub(1),
                    (0, Key::Down | Key::Char('j')) => {
                        if p.sel + 1 >= n {
                            p.focus = 1;
                        } else {
                            p.sel += 1;
                        }
                    }
                    (0, Key::Enter) if n > 0 => {
                        let name = p.list[p.sel].0.clone();
                        self.place(p.purpose, &name);
                        return None;
                    }
                    (0, Key::Char('q')) => return None,
                    (1, Key::Left) => p.tool = (p.tool + p.tools.len() - 1) % p.tools.len().max(1),
                    (1, Key::Right | Key::Char(' ')) => p.tool = (p.tool + 1) % p.tools.len().max(1),
                    (1, Key::Up) if n > 0 => p.focus = 0,
                    (f @ 1..=4, Key::Up) => p.focus = f - 1,
                    (f @ 1..=5, Key::Down) => p.focus = f + 1,
                    (2, k) => {
                        p.model.edit(k);
                    }
                    (3, k) => {
                        p.folder.edit(k);
                    }
                    (4, k) if !matches!(k, Key::Enter) => {
                        p.name.edit(k);
                    }
                    (6, Key::Enter) => return None,
                    (5, Key::Left) => p.focus = 6,
                    (6, Key::Left) => p.focus = 5,
                    (5 | 6, Key::Right) => p.focus = if p.focus == 5 { 6 } else { 5 },
                    (1..=5, Key::Enter) => {
                        let taken: Vec<String> = app.agents.panes.iter().map(|q| agents::name_of(q).to_string()).collect();
                        let name = if p.name.text.trim().is_empty() { p.auto_name(&taken) } else { p.name.text.trim().to_string() };
                        let mut argv = vec!["new".to_string(), p.tools[p.tool].clone(), "--name".into(), name.clone()];
                        let folder = p.folder.text.trim();
                        if !folder.is_empty() {
                            let home = std::env::var("HOME").unwrap_or_default();
                            let full = match folder.strip_prefix('~') {
                                Some(rest) => format!("{home}{rest}"),
                                None => folder.to_string(),
                            };
                            argv.extend(["--cwd".into(), full]);
                        }
                        if !p.model.text.trim().is_empty() {
                            argv.extend(["--model".into(), p.model.text.trim().to_string()]);
                        }
                        let done = data::run_now(&argv);
                        if !done.ok {
                            self.say(format!("bird new: {}", done.text), true);
                            self.overlay = Some(Overlay::Picker(p));
                            return None;
                        }
                        let got = done.value["name"].as_str().unwrap_or(&name).to_string();
                        self.fresh.push((got.clone(), Instant::now()));
                        app.poke();
                        self.place(p.purpose, &got);
                        self.say(format!("started {got}"), false);
                        return None;
                    }
                    _ => {}
                }
                self.overlay = Some(Overlay::Picker(p));
            }
            Overlay::Model(mut m) => {
                if close {
                    return None;
                }
                let n = m.options.len();
                if m.confirm {
                    match key {
                        Key::Enter => {
                            let Some(model) = m.chosen() else { return None };
                            let done = data::run_now(&["resume".into(), m.name.clone(), "--stop".into(), "--model".into(), model.clone()]);
                            if done.ok {
                                self.say(format!("{} restarted with --model {model}", m.name), false);
                                if let Some(c) = self.conns.get_mut(&m.name) {
                                    c.close();
                                    c.retry = Instant::now() + Duration::from_millis(300);
                                }
                            } else {
                                self.say(format!("change model: {}", done.text), true);
                            }
                            app.poke();
                            return None;
                        }
                        Key::Char('q') | Key::Backspace | Key::Left => m.confirm = false,
                        _ => {}
                    }
                } else {
                    match &key {
                        Key::Up => m.sel = m.sel.saturating_sub(1),
                        Key::Down | Key::Tab => m.sel = (m.sel + 1).min(n),
                        Key::Enter => {
                            if m.chosen().is_some_and(|c| Some(&c) != m.current.as_ref()) {
                                m.confirm = true;
                            } else {
                                self.say("pick a model other than the current one", false);
                            }
                        }
                        Key::Char('q') if m.sel < n => return None,
                        k if m.sel == n => {
                            m.other.edit(k);
                        }
                        Key::Char('k') => m.sel = m.sel.saturating_sub(1),
                        Key::Char('j') => m.sel = (m.sel + 1).min(n),
                        _ => {}
                    }
                }
                self.overlay = Some(Overlay::Model(m));
            }
        }
        None
    }

    /// Put agent `name` on screen for a split or a swap.
    fn place(&mut self, purpose: Purpose, name: &str) {
        let r = match purpose {
            Purpose::Split(down) => self.layout.split(down, name),
            Purpose::Swap => {
                let old = self.layout.focus.clone();
                let r = self.layout.swap(name);
                if r.is_ok() {
                    if let Some(mut c) = self.conns.remove(&old) {
                        c.close();
                    }
                }
                r
            }
        };
        match r {
            Ok(()) => self.changed(),
            Err(e) => self.say(e, true),
        }
    }

    /// A mouse report: click focuses, right-click opens the menu, a
    /// divider drags.
    pub fn mouse(&mut self, app: &App, m: Mouse) {
        let area = self.area();
        match m.kind {
            MouseKind::Press(b) => {
                if self.overlay.is_some() {
                    if b == 0 {
                        // A click on a menu row runs it; elsewhere closes.
                        if let Some(Overlay::Menu { at, .. }) = &self.overlay {
                            let r = menu_rect(self.w, self.h, *at, &self.layout, area);
                            if r.contains(m.x, m.y) && m.y >= r.y + 2 && ((m.y - r.y - 2) as usize) < MENU.len() {
                                let i = (m.y - r.y - 2) as usize;
                                self.overlay = None;
                                if !(self.layout.full() && i < 2) {
                                    self.act(app, MENU[i].3);
                                }
                                return;
                            }
                        }
                        self.overlay = None;
                    }
                    return;
                }
                if !self.layout.zoom {
                    let mut divs = Vec::new();
                    self.layout.root.dividers(area, &mut Vec::new(), &mut divs);
                    for (path, down, r, at) in divs {
                        let on = if down { m.y == at || m.y + 1 == at } else { m.x == at || m.x + 1 == at };
                        if b == 0 && on && r.contains(m.x, m.y) {
                            self.drag = Some(path);
                            return;
                        }
                    }
                }
                let hit = self.layout.rects(area).into_iter().find(|(_, r)| r.contains(m.x, m.y));
                if let Some((name, _)) = hit {
                    if self.layout.focus != name {
                        self.layout.focus = name;
                        self.changed();
                    }
                    if b == 2 {
                        let sel = if self.layout.full() { 2 } else { 0 };
                        self.overlay = Some(Overlay::Menu { sel, at: Some((m.x, m.y)) });
                    }
                }
            }
            MouseKind::Drag => {
                let Some(path) = self.drag.clone() else { return };
                let mut divs = Vec::new();
                self.layout.root.dividers(area, &mut Vec::new(), &mut divs);
                if let Some((_, down, r, _)) = divs.into_iter().find(|d| d.0 == path) {
                    if let Some(Node::Split { ratio, .. }) = self.layout.root.at(&path) {
                        let v = if down { (m.y.saturating_sub(r.y)) as f32 / r.h.max(1) as f32 } else { (m.x.saturating_sub(r.x)) as f32 / r.w.max(1) as f32 };
                        *ratio = v.clamp(0.15, 0.85);
                    }
                }
            }
            MouseKind::Release => {
                if self.drag.take().is_some() {
                    self.changed();
                }
            }
            MouseKind::ScrollUp | MouseKind::ScrollDown => {
                if self.overlay.is_some() {
                    return;
                }
                let Some((name, rect)) = self.layout.rects(area).into_iter().find(|(_, r)| r.contains(m.x, m.y)) else { return };
                let Some(conn) = self.conns.get_mut(&name) else { return };
                let up = m.kind == MouseKind::ScrollUp;
                if conn.vt.has_scrollback() {
                    if up {
                        conn.scroll_back = conn.scroll_back.saturating_add(3).min(2_000);
                    } else {
                        conn.scroll_back = conn.scroll_back.saturating_sub(3);
                    }
                } else if conn.write {
                    let pane_mouse = conn.vt.mode(1006) && (conn.vt.mode(9) || conn.vt.mode(1000) || conn.vt.mode(1002) || conn.vt.mode(1003));
                    let bytes = if pane_mouse {
                        let pane_area = content(rect);
                        let x = m.x.saturating_sub(pane_area.x).saturating_add(1);
                        let y = m.y.saturating_sub(pane_area.y).saturating_add(1);
                        format!("\x1b[<{};{};{}M", if up { 64 } else { 65 }, x, y).into_bytes()
                    } else if up {
                        b"\x1b[5~".to_vec()
                    } else {
                        b"\x1b[6~".to_vec()
                    };
                    conn.send(&bytes);
                }
            }
        }
    }
}

pub fn harness_of(p: &Value) -> String {
    p["harness"].as_str().or(p["agent"].as_str()).unwrap_or("").to_string()
}

fn menu_rect(w: u16, h: u16, at: Option<(u16, u16)>, layout: &Layout, area: Rect) -> Rect {
    let (mw, mh) = (38u16.min(w), (MENU.len() as u16 + 5).min(h));
    let (x, y) = match at {
        Some((x, y)) => (x + 1, y),
        None => {
            let r = layout.rects(area).into_iter().find(|(n, _)| *n == layout.focus).map(|(_, r)| r).unwrap_or(area);
            (r.x + r.w.saturating_sub(mw) / 2, r.y + 3.min(r.h / 4))
        }
    };
    Rect::new(x.min(w.saturating_sub(mw)), y.min(h.saturating_sub(mh + 1)).max(1), mw, mh)
}

/// Split SGR mouse reports (`ESC [ < b ; x ; y M|m`) out of keyboard bytes.
pub fn take_mouse(bytes: &[u8]) -> (Vec<u8>, Vec<Mouse>) {
    let mut rest = Vec::new();
    let mut events = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\x1b[<") {
            if let Some(end) = bytes[i + 3..].iter().position(|b| *b == b'M' || *b == b'm') {
                let body = String::from_utf8_lossy(&bytes[i + 3..i + 3 + end]).to_string();
                let release = bytes[i + 3 + end] == b'm';
                let parts: Vec<u16> = body.split(';').filter_map(|p| p.parse().ok()).collect();
                if parts.len() == 3 && parts[1] > 0 && parts[2] > 0 {
                    let (b, x, y) = (parts[0], parts[1] - 1, parts[2] - 1);
                    let kind = if release {
                        MouseKind::Release
                    } else if b & 64 != 0 {
                        if b & 1 == 0 { MouseKind::ScrollUp } else { MouseKind::ScrollDown }
                    } else if b & 32 != 0 {
                        MouseKind::Drag
                    } else {
                        MouseKind::Press((b & 3) as u8)
                    };
                    events.push(Mouse { kind, x, y });
                }
                i += 3 + end + 1;
                continue;
            }
        }
        rest.push(bytes[i]);
        i += 1;
    }
    (rest, events)
}

// Drawing -------------------------------------------------------------------

fn segs_width(segs: &[(String, Style)]) -> u16 {
    segs.iter().map(|(t, _)| crate::width::str_width(t) as u16).sum()
}

fn put_segs(buf: &mut Buffer, x: u16, y: u16, max: u16, segs: &[(String, Style)]) {
    let mut cx = x;
    let end = x + max;
    for (t, st) in segs {
        if cx >= end {
            break;
        }
        let left = end - cx;
        let t = ui::clip(t, left as usize);
        cx += buf.put(cx, y, &t, *st, left);
    }
}

pub fn draw_pane(buf: &mut Buffer, r: Rect, name: &str, p: Option<&Value>, conn: Option<&Conn>, focused: bool, zoom: bool, ascii: bool) {
    draw_pane_lead(buf, r, name, p, conn, focused, zoom, ascii, &[], "Ctrl-]");
}

/// `draw_pane` with `lead` first in the top border, then one border cell,
/// then the title: `╭─ birdd ● ─ ● name ───╮` for the top-left pane.
#[allow(clippy::too_many_arguments)]
pub fn draw_pane_lead(buf: &mut Buffer, r: Rect, name: &str, p: Option<&Value>, conn: Option<&Conn>, focused: bool, _zoom: bool, ascii: bool, lead: &[(String, Style)], lname: &str) {
    if r.w < 4 || r.h < 4 {
        return;
    }
    let st = p.map(agents::state_of).unwrap_or(theme::State::Unknown);
    draw_frame(buf, r, border_color(st, focused), ascii);
    // The title in the top border: `╭─ ● name ───╮`.
    let mut tr = Rect::new(r.x + 2, r.y, r.w.saturating_sub(4), 1);
    if !lead.is_empty() {
        put_segs(buf, tr.x, tr.y, tr.w, lead);
        let skip = (segs_width(lead) + 1).min(tr.w);
        tr = Rect::new(tr.x + skip, tr.y, tr.w - skip, 1);
    }
    let observe = conn.is_some_and(|c| c.stream.is_some() && !c.write);
    if tr.w >= 6 {
        let segs = title_line(name, st, p.is_none(), focused, observe, tr.w, ascii);
        put_segs(buf, tr.x, tr.y, tr.w, &segs);
    }
    let inner = content(r);
    match conn {
        Some(c) if c.stream.is_some() => {
            if c.scroll_back == 0 {
                super::preview::draw_vt(&c.vt, buf, inner, ascii, false);
            } else {
                for (i, line) in c.vt.history_view_lines(c.scroll_back).iter().enumerate() {
                    if i >= inner.h as usize { break; }
                    buf.put(inner.x, inner.y + i as u16, line, theme::base(), inner.w);
                }
            }
        }
        Some(c) => {
            let msg = if st == theme::State::Exited {
                format!("exited · {lname} x closes the pane · {lname} m restarts it with a model")
            } else {
                c.error.clone().unwrap_or_else(|| "connecting…".into())
            };
            buf.put(inner.x + 1, inner.y, &ui::clip(&msg, inner.w.saturating_sub(2) as usize), theme::dim(), inner.w.saturating_sub(1));
        }
        None => {
            buf.put(inner.x + 1, inner.y, "…", theme::dim(), 1);
        }
    }
}

/// A dialog centred on the screen (as `ui::dialog`).
fn dialog(buf: &mut Buffer, w: u16, h: u16, title: &str, ascii: bool) -> Rect {
    let w = w.min(buf.w.saturating_sub(2));
    let h = h.min(buf.h.saturating_sub(2));
    dialog_at(buf, Rect::new((buf.w - w) / 2, (buf.h - h) / 2, w, h), title, ascii)
}

/// A dialog box at `r` with a teal title block.
fn dialog_at(buf: &mut Buffer, r: Rect, title: &str, ascii: bool) -> Rect {
    buf.fill(r, Style::new(theme::TEXT, theme::DIALOG));
    let l = theme::lines(ascii);
    let border = Style::new(theme::FOCUS, theme::DIALOG);
    for x in r.x + 1..r.right() - 1 {
        buf.set(x, r.y, l.h, border);
        buf.set(x, r.bottom() - 1, l.h, border);
    }
    for y in r.y + 1..r.bottom() - 1 {
        buf.set(r.x, y, l.v, border);
        buf.set(r.right() - 1, y, l.v, border);
    }
    // Rounded corners, like the panes and the rest of the app.
    buf.set(r.x, r.y, l.tl, border);
    buf.set(r.right() - 1, r.y, l.tr, border);
    buf.set(r.x, r.bottom() - 1, l.bl, border);
    buf.set(r.right() - 1, r.bottom() - 1, l.br, border);
    buf.put(r.x + 2, r.y, &format!(" {title} "), Style::new(theme::TEXT, theme::DIALOG).bold(), r.w.saturating_sub(4));
    Rect::new(r.x + 2, r.y + 1, r.w.saturating_sub(4), r.h.saturating_sub(2))
}

fn d(fg: super::render::Color) -> Style {
    Style::new(fg, theme::DIALOG)
}

fn sel_row(buf: &mut Buffer, x: u16, y: u16, w: u16, ascii: bool) {
    buf.restyle(Rect::new(x, y, w, 1), |s| s.bg(theme::SELECT).bold());
    if ascii {
        buf.set(x, y, '>', Style::new(theme::FOCUS, theme::SELECT));
    }
}

impl Workspace {
    pub fn draw(&self, app: &App, ascii: bool) -> (Buffer, Option<(u16, u16)>) {
        let (w, h) = (self.w, self.h);
        let mut buf = Buffer::new(w, h, theme::base());
        if w < super::MIN_W || h < super::MIN_H {
            buf.put(1, h / 2, &ui::clip("window too small", w as usize), theme::text2(), w);
            return (buf, None);
        }
        let area = self.area();
        let rects = self.layout.rects(area);
        // birdd and the daemon dot lead the top-left pane's top border.
        let (dot, dot_color) = app.daemon_dot(ascii);
        let mut lead = vec![
            (" birdd".to_string(), Style::new(theme::FOCUS, theme::SURFACE).bold()),
            (" ".to_string(), Style::new(theme::TEXT, theme::SURFACE)),
            (dot, Style::new(dot_color, theme::SURFACE)),
            (" ".to_string(), Style::new(theme::TEXT, theme::SURFACE)),
        ];
        if self.layout.zoom {
            // Zoomed: the other panes are hidden, so say so after birdd.
            lead.push(("zoom".to_string(), Style::new(theme::FOCUS, theme::SURFACE)));
            lead.push((" ".to_string(), Style::new(theme::TEXT, theme::SURFACE)));
        }
        let leader = lname(app);
        let mut cursor = None;
        for (name, r) in &rects {
            let (name, r) = (name.clone(), *r);
            let focused = name == self.layout.focus;
            let p = app.agents.panes.iter().find(|p| agents::name_of(p) == name);
            let conn = self.conns.get(&name);
            let top_left = r.x == area.x && r.y == area.y;
            draw_pane_lead(&mut buf, r, &name, p, conn, focused, self.layout.zoom, ascii, if top_left { &lead } else { &[] }, &leader);
            if focused && self.overlay.is_none() && !self.pending {
                if let Some(c) = conn.filter(|c| c.stream.is_some() && c.write && c.scroll_back == 0 && c.vt.cursor_visible()) {
                    let inner = content(r);
                    let (cr, cc) = c.vt.cursor();
                    if cc < inner.w && cr < inner.h {
                        cursor = Some((inner.x + cc, inner.y + cr));
                    }
                }
            }
        }
        // The status (keys, waiting hint, notes, LEADER) in the bottom
        // border of the pane that owns the bottom-right corner.
        if let Some((name, r)) = rects.iter().find(|(_, r)| r.right() == area.right() && r.bottom() == area.bottom()) {
            let p = app.agents.panes.iter().find(|p| agents::name_of(p) == *name);
            let st = p.map(agents::state_of).unwrap_or(theme::State::Unknown);
            let edge = Style::new(border_color(st, *name == self.layout.focus), theme::SURFACE);
            self.draw_status(&mut buf, app, *r, edge, ascii);
        }
        if let Some(ov) = &self.overlay {
            cursor = self.draw_overlay(&mut buf, app, ov, ascii);
        }
        (buf, cursor)
    }

    /// The bottom border of the bottom-right pane: LEADER while the leader
    /// is pending, else a note, else the first-run hint, else only
    /// `Ctrl-] ? keys` (no waiting hint: the amber borders show which panes
    /// wait). Right-aligned, ending in `─╯`. The keys stay inside this
    /// pane's border; LEADER, a note, or the first-run hint may run left
    /// along the bottom row so it can be read whole.
    fn draw_status(&self, buf: &mut Buffer, app: &App, r: Rect, _edge: Style, _ascii: bool) {
        if r.w < 6 || r.h < 2 {
            return;
        }
        let st = |c: Color| Style::new(c, theme::SURFACE);
        let y = r.bottom() - 1;
        let end = r.right() - 2;
        let own = r.w - 4;
        let wide = end.saturating_sub(2);
        let lname = lname(app);
        let lname = lname.as_str();
        let (segs, room): (Vec<(String, Style)>, u16) = if self.pending {
            (vec![(format!(" {LEADER_KEYS} "), st(theme::WAITING).bold())], wide)
        } else if let Some((t, err, _)) = &self.note {
            (vec![(format!(" {t} "), if *err { st(theme::ERROR).bold() } else { st(theme::TEXT) })], wide)
        } else if self.hint.is_some() {
            (vec![(format!(" {} ", FIRST_HINT.replace("Ctrl-]", lname)), st(theme::TEXT2))], wide)
        } else {
            // Only the key list's key: the amber borders show which panes
            // wait, and leader a jumps to the next one.
            let keys = vec![(format!(" {lname} ?"), st(theme::TEXT).bold()), (" keys ".to_string(), st(theme::DIM))];
            let fits = segs_width(&keys) <= own;
            (if fits { keys } else { Vec::new() }, own)
        };
        if segs.is_empty() || room == 0 {
            return;
        }
        let tw = segs_width(&segs).min(room);
        put_segs(buf, end - tw, y, tw, &segs);
    }

    fn draw_overlay(&self, buf: &mut Buffer, app: &App, ov: &Overlay, ascii: bool) -> Option<(u16, u16)> {
        let (w, h) = (self.w, self.h);
        match ov {
            Overlay::Menu { sel, at } => {
                let r = menu_rect(w, h, *at, &self.layout, self.area());
                let inner = dialog_at(buf, r, "PANE", ascii);
                let full = self.layout.full();
                for (i, (g, label, key, _)) in MENU.iter().enumerate() {
                    let y = inner.y + 1 + i as u16;
                    let grey = full && i < 2;
                    let fg = if grey { theme::BORDER } else { theme::TEXT };
                    let glyph = if ascii { ["->", "v ", "<>", "x "][i] } else { g };
                    buf.put(inner.x + 1, y, glyph, d(if grey { theme::BORDER } else { theme::FOCUS }), 2);
                    buf.put(inner.x + 3, y, label, d(fg), inner.w.saturating_sub(10));
                    let right = if grey { format!("{MAX} max") } else if ascii { ["right", "down", "w", "x"][i].to_string() } else { key.to_string() };
                    let rw = crate::width::str_width(&right) as u16;
                    buf.put(inner.right().saturating_sub(rw), y, &right, d(if grey { theme::BORDER } else { theme::DIM }), rw);
                    if i == *sel {
                        sel_row(buf, inner.x - 1, y, inner.w + 2, ascii);
                    }
                }
                let hint = if full { format!("{MAX} panes: close one to split") } else { format!("right-click a pane, or {} s", lname(app)) };
                buf.put(inner.x + 1, inner.y + MENU.len() as u16 + 2, &ui::clip(&hint, inner.w as usize - 1), d(theme::DIM), inner.w - 1);
                None
            }
            Overlay::Keys { sel } => {
                let rows = key_rows(&lname(app));
                let dw = 60u16.min(w.saturating_sub(4));
                let r = dialog(buf, dw, rows.len() as u16 + 6, "KEYS  split panes", ascii);
                for (i, (k, about, act)) in rows.iter().enumerate() {
                    let y = r.y + 1 + i as u16;
                    buf.put(r.x + 1, y, k, d(theme::TEXT).bold(), 14);
                    buf.put(r.x + 16, y, about, d(if act.is_some() { theme::TEXT2 } else { theme::DIM }), r.w.saturating_sub(16));
                    if i == *sel {
                        sel_row(buf, r.x - 1, y, r.w + 2, ascii);
                    }
                }
                let hy = r.y + rows.len() as u16 + 2;
                buf.put(r.x + 1, hy, "Everything else you type goes to the focused agent.", d(theme::DIM), r.w - 1);
                buf.put(r.x + 1, hy + 1, if ascii { "up/down Enter | ? close" } else { "↑↓ Enter · ? close" }, d(theme::DIM), r.w - 1);
                None
            }
            Overlay::Picker(p) => {
                let dw = 76u16.min(w.saturating_sub(4));
                // Fit the window: the list shrinks first (it scrolls to the
                // selection), then the gaps and the hint go, so the fields
                // and the buttons always show.
                let avail = h.saturating_sub(2);
                let most = p.list.len().clamp(1, 6) as u16;
                let roomy = avail >= 16;
                let list_h = if roomy { avail.saturating_sub(15).clamp(1, most) } else { avail.saturating_sub(12).clamp(1, most) };
                let gap = u16::from(roomy);
                let title = match p.purpose {
                    Purpose::Split(false) => "NEW PANE  split right",
                    Purpose::Split(true) => "NEW PANE  split down",
                    Purpose::Swap => "SWAP AGENT",
                };
                let r = dialog(buf, dw, list_h + 12 + 3 * gap, title, ascii);
                let mut y = r.y + 1;
                buf.put(r.x + 1, y, "Show an agent", d(theme::FOCUS).bold(), 14);
                buf.put(r.x + 15, y, " that is not on screen yet", d(theme::DIM), r.w.saturating_sub(15));
                y += 1;
                if p.list.is_empty() {
                    buf.put(r.x + 1, y, "every agent is on screen", d(theme::DIM), r.w - 1);
                }
                let top = p.sel.saturating_sub(list_h as usize - 1);
                for (i, (name, hs, model, st, cwd)) in p.list.iter().enumerate().skip(top).take(list_h as usize) {
                    let yy = y + (i - top) as u16;
                    let segs = vec![
                        (format!("{} ", st.glyph(ascii)), d(st.color())),
                        (format!("{:<16}", ui::clip(name, 15)), d(theme::TEXT)),
                        (format!("{:<8}", ui::clip(hs, 7)), d(theme::TEXT2)),
                        (format!("{:<18}", ui::clip(model, 17)), d(theme::DIM)),
                        (format!("{:<8}", st.word()), d(st.color())),
                        (cwd.clone(), d(theme::DIM)),
                    ];
                    put_segs(buf, r.x + 1, yy, r.w - 1, &segs);
                    if i == p.sel && p.focus == 0 {
                        sel_row(buf, r.x - 1, yy, r.w + 2, ascii);
                    }
                }
                y += list_h + gap;
                let l = theme::lines(ascii);
                for x in r.x - 1..r.right() + 1 {
                    buf.set(x, y, l.h, d(theme::BORDER));
                }
                y += 1;
                buf.put(r.x + 1, y, "Or start a new one", d(theme::FOCUS).bold(), 20);
                y += 1;
                let taken: Vec<String> = app.agents.panes.iter().map(|q| agents::name_of(q).to_string()).collect();
                let auto = p.auto_name(&taken);
                let tool = p.tools.get(p.tool).cloned().unwrap_or_default();
                let mut cursor = None;
                let rows: [(&str, String, &str); 4] = [
                    ("Tool", format!("{tool} {}", if ascii { "<>" } else { "◂▸" }), "←→ choose · from the harness list"),
                    ("Model", String::new(), "--model; empty: the agent's default"),
                    ("Folder", String::new(), "the agent's working folder"),
                    ("Name", String::new(), "empty: <tool>-<folder>, -2, -3"),
                ];
                for (i, (k, v, about)) in rows.iter().enumerate() {
                    let yy = y + i as u16;
                    let focused = p.focus == i + 1;
                    buf.put(r.x + 1, yy, k, d(if focused { theme::FOCUS } else { theme::TEXT2 }), 7);
                    let fx = r.x + 9;
                    let fw = 22u16;
                    match i {
                        0 => {
                            let edge = d(if focused { theme::FOCUS } else { theme::BORDER });
                            buf.put(fx, yy, "[", edge, 1);
                            buf.put(fx + fw - 1, yy, "]", edge, 1);
                            buf.put(fx + 1, yy, v, d(theme::TEXT), fw - 2);
                        }
                        1 => cursor = p.model.draw(buf, fx, yy, fw, focused).or(cursor),
                        2 => cursor = p.folder.draw(buf, fx, yy, fw, focused).or(cursor),
                        _ => {
                            let c = p.name.draw(buf, fx, yy, fw, focused);
                            if p.name.text.is_empty() {
                                buf.put(fx + 1, yy, &ui::clip(&auto, fw as usize - 2), d(theme::DIM), fw - 2);
                            }
                            cursor = c.or(cursor);
                        }
                    }
                    buf.put(fx + fw + 2, yy, &ui::clip(about, r.w.saturating_sub(fw + 12) as usize), d(theme::DIM), r.w.saturating_sub(fw + 12));
                }
                y += 4 + gap;
                let bx = r.x + 1;
                let ow = ui::button(buf, bx, y, "Open in pane", p.focus == 5);
                ui::button(buf, bx + ow + 3, y, "Cancel", p.focus == 6);
                if roomy {
                    let hint = if ascii { "up/down pick | Tab next field | Enter open | Esc close" } else { "↑↓ pick · Tab next field · Enter open · Esc close" };
                    buf.put(r.x + 1, r.bottom() - 1, hint, d(theme::DIM), r.w - 1);
                }
                cursor
            }
            Overlay::Model(m) => {
                let dw = 66u16.min(w.saturating_sub(4));
                let n = m.options.len();
                // Fit the window: the choices scroll so the selected one
                // (and the confirm buttons) always show.
                let rows = n + 1;
                let extra = if m.confirm { 12 + m.waiting as usize } else { 7 };
                let shown = rows.min((h.saturating_sub(2) as usize).saturating_sub(extra).max(1));
                let top = m.sel.saturating_sub(shown - 1).min(rows - shown);
                let dh = (shown + extra) as u16;
                let r = dialog(buf, dw, dh, &format!("CHANGE MODEL  {}", m.name), ascii);
                let mut y = r.y + 1;
                let cur = m.current.clone().unwrap_or_else(|| "(the agent's default)".into());
                put_segs(buf, r.x + 1, y, r.w - 1, &[("Now   ".into(), d(theme::TEXT2)), (cur, d(theme::TEXT).bold())]);
                y += 1;
                buf.put(r.x + 1, y, "New", d(theme::TEXT2), 4);
                let mut cursor = None;
                for i in top..top + shown {
                    let yy = y + (i - top) as u16;
                    let on = i == m.sel;
                    let dot = if on { if ascii { "(*)" } else { "●" } } else if ascii { "( )" } else { "○" };
                    buf.put(r.x + 7, yy, dot, d(if on { theme::FOCUS } else { theme::DIM }), 3);
                    if i < n {
                        let cur = m.current.as_deref() == Some(&m.options[i]);
                        put_segs(buf, r.x + 10, yy, r.w.saturating_sub(10), &[(m.options[i].clone(), d(theme::TEXT)), (if cur { "  (current)".into() } else { String::new() }, d(theme::DIM))]);
                    } else {
                        buf.put(r.x + 10, yy, "other:", d(theme::TEXT2), 7);
                        let c = m.other.draw(buf, r.x + 17, yy, 24, on && !m.confirm);
                        if on && !m.confirm {
                            cursor = c;
                        }
                    }
                    if on && !m.confirm {
                        sel_row(buf, r.x + 6, yy, 36, ascii);
                    }
                }
                y += shown as u16 + 1;
                if m.confirm {
                    let model = m.chosen().unwrap_or_default();
                    put_segs(buf, r.x + 1, y, r.w - 1, &[((if ascii { "! " } else { "⚠ " }).into(), d(theme::WAITING)), (format!("This restarts {} with --model {model}.", m.name), d(theme::WAITING))]);
                    let mut lines = Vec::new();
                    if m.waiting {
                        lines.push("It is waiting on a question: that answer is lost.");
                    }
                    lines.push("It resumes its conversation when a session id is known;");
                    lines.push("else it starts clean (a new conversation).");
                    for (i, l) in lines.iter().enumerate() {
                        buf.put(r.x + 3, y + 1 + i as u16, l, d(theme::TEXT2), r.w - 3);
                    }
                    let by = r.bottom() - 2;
                    let label = " Restart with model ";
                    buf.put(r.x + 1, by, label, Style::new(theme::BAR, theme::WAITING).bold(), label.len() as u16);
                    ui::button(buf, r.x + 25, by, "Cancel", false);
                    buf.put(r.x + 1, r.bottom() - 1, "Enter restart · q back · nothing changes until then", d(theme::DIM), r.w - 1);
                } else {
                    buf.put(r.x + 1, y, "Enter: next (asks before it restarts) · Esc cancel", d(theme::DIM), r.w - 1);
                }
                cursor
            }
        }
    }
}

// The loop ------------------------------------------------------------------

/// Run the split view until the person goes back to the app (or quits).
pub fn run(app: &mut App, rx: &Receiver<data::Msg>, wake: i32, layout: Layout, menu: bool) -> End {
    let Some(rt) = app.rt.clone() else {
        app.toast("not connected", true);
        return End::Detached;
    };
    let (w, h) = term::size();
    let mut ws = Workspace::new(layout, w, h);
    save(&ws.layout, true);
    if first_hint() {
        ws.hint = Some(Instant::now() + HINT_FOR);
    }
    if menu {
        ws.act(app, Act::Menu);
    }
    let ascii = app.opts.ascii;
    let mouse = true;
    let mouse_was = term::mouse_on();
    term::set_mouse(mouse);
    let mut renderer = Renderer::new(super::render::ColorMode::detect());
    let mut cursor_was = None;
    let mut filter = LeaderFilter::new(app.opts.leader);
    let mut dec = Decoder::default();
    let mut dirty = true;
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; 32 * 1024];
    let end = loop {
        if term::QUIT.load(Ordering::SeqCst) {
            save(&ws.layout, true);
            break End::Quit;
        }
        while let Ok(msg) = rx.try_recv() {
            app.on_msg(msg);
            dirty = true;
        }
        // tui.leader changed while open: the keys follow the hints.
        if sync_leader(&mut filter, app) {
            ws.pending = false;
        }
        let (nw, nh) = term::size();
        if term::WINCH.swap(false, Ordering::SeqCst) || (nw, nh) != (ws.w, ws.h) {
            if (nw, nh) != (ws.w, ws.h) {
                ws.w = nw;
                ws.h = nh;
                app.w = nw;
                app.h = nh;
            }
            renderer.invalidate();
            cursor_was = None;
            dirty = true;
        }
        // Agents removed meanwhile leave the layout.
        if app.agents.loaded && app.agents.up {
            let names: Vec<String> = app.agents.panes.iter().map(|p| agents::name_of(p).to_string()).collect();
            ws.fresh.retain(|(n, at)| at.elapsed() < Duration::from_secs(10) && !names.contains(n));
            let fresh: Vec<String> = ws.fresh.iter().map(|(n, _)| n.clone()).collect();
            let before = ws.layout.count();
            if !ws.layout.retain(|n| names.iter().any(|m| m == n) || fresh.iter().any(|m| m == n)) {
                break End::Detached;
            }
            if ws.layout.count() != before {
                ws.changed();
                dirty = true;
            }
        }
        // Connect, size, and drop connections to fit the layout.
        let rects = ws.layout.rects(ws.area());
        let shown: Vec<String> = ws.layout.leaves();
        ws.conns.retain(|n, c| {
            let keep = shown.contains(n);
            if !keep {
                c.close();
            }
            keep
        });
        for (name, r) in &rects {
            let size = (content(*r).w, content(*r).h);
            let exited = app.agents.panes.iter().find(|p| agents::name_of(p) == name).is_some_and(|p| agents::state_of(p) == theme::State::Exited);
            let reconnect = ws.conns.get(name).map(|c| c.stream.is_none() && !exited && Instant::now() >= c.retry).unwrap_or(true);
            if reconnect && !(exited && ws.conns.contains_key(name)) {
                ws.conns.insert(name.clone(), Conn::open(&rt, name, size));
                dirty = true;
            }
            if let Some(c) = ws.conns.get_mut(name) {
                c.fit(size);
            }
        }
        if ws.note.as_ref().is_some_and(|n| Instant::now() >= n.2) {
            ws.note = None;
            dirty = true;
        }
        if ws.hint.is_some_and(|t| Instant::now() >= t) {
            ws.hint = None;
            dirty = true;
        }
        let since = last.elapsed();
        if dirty && since >= Duration::from_millis(33) {
            let (frame, cursor) = ws.draw(app, ascii);
            let bytes = renderer.frame(&frame, cursor, &mut cursor_was);
            if !bytes.is_empty() && term::write_all(&bytes).is_err() {
                break End::Quit;
            }
            dirty = false;
            last = Instant::now();
        }
        let mut timeout = if dirty { (33u128.saturating_sub(since.as_millis())) as i32 + 1 } else { 500 };
        if dec.pending() || filter.partial() {
            timeout = timeout.min(25);
        }
        let names: Vec<String> = ws.conns.keys().cloned().collect();
        let mut fds = vec![
            libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
        ];
        for n in &names {
            fds.push(libc::pollfd { fd: ws.conns[n].fd().unwrap_or(-1), events: libc::POLLIN, revents: 0 });
        }
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break End::Quit;
        }
        // Leader then a lone Escape: nothing followed it, so it does nothing.
        if rc == 0 && !filter.flush().is_empty() {
            ws.pending = false;
            ws.say(format!("{} ? shows the split keys", lname(app)), false);
            dirty = true;
        }
        if rc == 0 && dec.pending() {
            if let Some(k) = dec.flush() {
                if let Some(e) = ws.overlay_key(app, k) {
                    break e;
                }
                dirty = true;
            }
        }
        if fds[1].revents != 0 {
            term::drain(wake);
        }
        for (i, n) in names.iter().enumerate() {
            if fds[i + 2].revents != 0 {
                if let Some(c) = ws.conns.get_mut(n) {
                    if !c.pump() {
                        app.poke();
                    }
                }
                dirty = true;
            }
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let n = match term::read_stdin(&mut buf) {
                Ok(0) => break End::Quit,
                Ok(n) => n,
                Err(_) => continue,
            };
            dirty = true;
            // Any key (or click) ends the first-run hint.
            ws.hint = None;
            let (bytes, events) = if mouse { take_mouse(&buf[..n]) } else { (buf[..n].to_vec(), Vec::new()) };
            for m in events {
                ws.mouse(app, m);
            }
            if ws.overlay.is_some() {
                dec.push(&bytes);
                let mut out = None;
                while let Some(k) = dec.next() {
                    if let Some(e) = ws.overlay_key(app, k) {
                        out = Some(e);
                        break;
                    }
                    if ws.overlay.is_none() {
                        break;
                    }
                }
                if let Some(e) = out {
                    break e;
                }
                continue;
            }
            ws.pending = false;
            let mut out = None;
            for item in filter.feed(&bytes) {
                match item {
                    Leader::Send(b) => {
                        let focus = ws.layout.focus.clone();
                        match ws.conns.get_mut(&focus) {
                            Some(c) if c.stream.is_some() && c.write => c.send(&b),
                            Some(c) if c.stream.is_some() => ws.say(format!("{focus}: observing (another writer is attached), input is ignored"), false),
                            _ => ws.say(format!("{focus} is not connected"), false),
                        }
                    }
                    Leader::Detach => out = Some(End::Detached),
                    Leader::Switch(dlt) => {
                        if !ws.layout.zoom {
                            ws.layout.cycle(dlt);
                            ws.changed();
                        }
                    }
                    Leader::Help => out = ws.act(app, Act::Keys),
                    Leader::Pending => ws.pending = true,
                    Leader::Unknown => ws.say(format!("{} ? shows the split keys", lname(app)), false),
                    Leader::Cmd(c) => {
                        let a = match c {
                            Cmd::Menu => Act::Menu,
                            Cmd::Focus(d) => Act::Focus(d),
                            Cmd::Zoom => Act::Zoom,
                            Cmd::Close => Act::Close,
                            Cmd::Swap => Act::Swap,
                            Cmd::Model => Act::Model,
                            Cmd::NextWaiting => Act::NextWaiting,
                        };
                        out = ws.act(app, a);
                    }
                }
                if out.is_some() || ws.overlay.is_some() {
                    break;
                }
            }
            if let Some(e) = out {
                break e;
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            break End::Quit;
        }
    };
    if matches!(end, End::Detached) {
        save(&ws.layout, false);
    }
    for c in ws.conns.values_mut() {
        c.close();
    }
    term::set_mouse(mouse_was);
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::new(0, 1, 100, 21)
    }

    fn layouts() -> Vec<(&'static str, Layout)> {
        let mut side = Layout::single("a");
        side.split(false, "b").unwrap();
        let mut stack = Layout::single("a");
        stack.split(true, "b").unwrap();
        let mut three = Layout::single("a");
        three.split(false, "b").unwrap();
        three.split(true, "c").unwrap();
        let mut grid = Layout::single("a");
        grid.split(false, "b").unwrap();
        grid.focus = "a".into();
        grid.split(true, "c").unwrap();
        grid.focus = "b".into();
        grid.split(true, "d").unwrap();
        vec![("2 side", side), ("2 stacked", stack), ("3", three), ("4 grid", grid)]
    }

    /// The gutter between panes is even: neighbours side by side have their
    /// borders in adjacent columns (one column apart, centre to centre), and
    /// stacked ones have the upper bottom line right above the lower title
    /// bar (half a row apart). No blank cell between panes and none at the
    /// outer edges, for every layout and several terminal sizes.
    #[test]
    fn panes_have_an_even_one_cell_gutter_at_every_size() {
        for (w, h) in [(80u16, 24u16), (100, 23), (120, 40), (160, 48), (237, 61)] {
            let area = Rect::new(0, 1, w, h - 2);
            for (kind, l) in layouts() {
                let rects = l.rects(area);
                let mut buf = Buffer::new(w, h, theme::base());
                for (n, r) in &rects {
                    draw_pane(&mut buf, *r, n, None, None, *n == l.focus, false, false);
                }
                let ch = |x: u16, y: u16| buf.get(x, y).unwrap().ch;
                let at = format!("{kind} at {w}x{h}");
                // Outer edges: flush with the area on every side.
                assert_eq!(rects.iter().map(|(_, r)| r.x).min(), Some(0), "{at}");
                assert_eq!(rects.iter().map(|(_, r)| r.right()).max(), Some(w), "{at}");
                assert_eq!(rects.iter().map(|(_, r)| r.y).min(), Some(1), "{at}");
                assert_eq!(rects.iter().map(|(_, r)| r.bottom()).max(), Some(h - 1), "{at}");
                let mut side_pairs = 0;
                let mut stack_pairs = 0;
                for (_, a) in &rects {
                    // Every pane: title bar on its top row with half-block ends,
                    // side borders below it, a rounded bottom.
                    assert_eq!((ch(a.x, a.y), ch(a.right() - 1, a.y)), ('╭', '╮'), "{at}");
                    assert_eq!((ch(a.x, a.y + 1), ch(a.right() - 1, a.y + 1)), ('│', '│'), "{at}");
                    assert_eq!((ch(a.x, a.bottom() - 1), ch(a.right() - 1, a.bottom() - 1)), ('╰', '╯'), "{at}");
                    // The title is in the top border (`╭─ ● name ───╮`): no
                    // filled bar, no half blocks.
                    assert_eq!(ch(a.x + 1, a.y), '─', "{at}");
                    assert!(buf.row_text(a.y)[..].contains(&format!("─ · {} ─", ["a", "b", "c", "d"].iter().find(|n| rects.iter().any(|(m, r)| m == *n && r == a)).unwrap())), "{at}");
                    for x in a.x..a.right() {
                        assert!(!('\u{2580}'..='\u{259f}').contains(&ch(x, a.y)), "{at}: half block at {x}");
                        assert_eq!(buf.get(x, a.y).unwrap().style.bg, theme::SURFACE, "{at}: no filled title bar at {x}");
                    }
                    for (_, b) in &rects {
                        let rows = a.y.max(b.y)..a.bottom().min(b.bottom());
                        if a.right() == b.x && !rows.is_empty() {
                            side_pairs += 1;
                            // Adjacent columns: a's right border, b's left border.
                            for y in rows {
                                let pair = (ch(a.right() - 1, y), ch(b.x, y));
                                assert!(matches!(pair.0, '│' | '╮' | '╯') && matches!(pair.1, '│' | '╭' | '╰'), "{at}: row {y} {pair:?}");
                            }
                        }
                        let cols = a.x.max(b.x)..a.right().min(b.right());
                        if a.bottom() == b.y && !cols.is_empty() {
                            stack_pairs += 1;
                            // Adjacent rows: a's bottom line, b's top border.
                            for x in cols.clone().skip(1).take(cols.len().saturating_sub(2)) {
                                assert_eq!(ch(x, a.bottom() - 1), '─', "{at}: col {x}");
                            }
                            assert_eq!((ch(b.x, b.y), ch(b.right() - 1, b.y)), ('╭', '╮'), "{at}");
                        }
                    }
                }
                let want = match kind {
                    "2 side" => (1, 0),
                    "2 stacked" => (0, 1),
                    "3" => (2, 1),
                    _ => (2, 2),
                };
                assert_eq!((side_pairs, stack_pairs), want, "{at}");
            }
        }
    }

    #[test]
    fn split_dialogs_have_rounded_corners() {
        let mut buf = Buffer::new(40, 10, theme::base());
        dialog_at(&mut buf, Rect::new(2, 1, 30, 8), "KEYS  split panes", false);
        let ch = |x: u16, y: u16| buf.get(x, y).unwrap().ch;
        assert_eq!((ch(2, 1), ch(31, 1), ch(2, 8), ch(31, 8)), ('╭', '╮', '╰', '╯'));
    }

    fn pane_json(activity: &str, lifecycle: &str) -> Value {
        serde_json::json!({"name": "codex-rating", "agent": "codex", "harness": "codex", "model": "gpt-5.5", "lifecycle": lifecycle, "activity": activity})
    }

    /// Each state has its own shape in the border title (and its colour),
    /// in Unicode and in ASCII; nothing else is in the title row.
    #[test]
    fn title_is_a_shape_per_state_and_the_name_only() {
        use theme::State;
        let cases = [
            ("working", "running", State::Working, '●', '*'),
            ("blocked", "running", State::Waiting, '◆', '!'),
            ("idle", "running", State::Idle, '○', 'o'),
            ("done", "running", State::Done, '✓', '+'),
            ("idle", "exited", State::Exited, '✕', 'x'),
        ];
        let mut seen = Vec::new();
        for (activity, lifecycle, st, glyph, ascii_glyph) in cases {
            let p = pane_json(activity, lifecycle);
            assert_eq!(agents::state_of(&p), st, "{activity}/{lifecycle}");
            for (ascii, g) in [(false, glyph), (true, ascii_glyph)] {
                let mut buf = Buffer::new(60, 10, theme::base());
                draw_pane(&mut buf, Rect::new(0, 0, 60, 10), "codex-rating", Some(&p), None, false, false, ascii);
                let row = buf.row_text(0);
                let (tl, h, tr) = if ascii { ('+', '-', '+') } else { ('╭', '─', '╮') };
                assert_eq!(row, format!("{tl}{h} {g} codex-rating {}{tr}", h.to_string().repeat(41)), "{st:?} ascii={ascii}");
                assert_eq!(buf.get(3, 0).unwrap().style.fg, st.color(), "{st:?}: the shape has the state's colour");
                if !ascii {
                    seen.push(g);
                }
            }
        }
        seen.dedup();
        assert_eq!(seen.len(), 5, "five different shapes: {seen:?}");
        // A pane whose agent is gone: a dim dot.
        let segs = title_segs("x", State::Working, true, false, theme::SURFACE, false);
        assert_eq!((segs[1].0.as_str(), segs[1].1.fg), ("·", theme::DIM));
        assert_eq!(theme::State::Idle.color(), theme::DIM);
        assert_eq!(theme::State::Exited.color(), theme::EXITED);
    }

    /// Amber wins over teal: a waiting pane has an amber border even when
    /// focused, and focus still shows as the bold name.
    #[test]
    fn waiting_border_is_amber_even_when_focused() {
        use theme::State;
        assert_eq!(border_color(State::Waiting, true), theme::WAITING);
        assert_eq!(border_color(State::Waiting, false), theme::WAITING);
        assert_eq!(border_color(State::Working, true), theme::FOCUS);
        assert_eq!(border_color(State::Idle, false), theme::BORDER);
        for (focused, activity) in [(true, "blocked"), (false, "blocked"), (true, "idle"), (false, "idle")] {
            let mut buf = Buffer::new(60, 10, theme::base());
            draw_pane(&mut buf, Rect::new(0, 0, 60, 10), "codex-rating", Some(&pane_json(activity, "running")), None, focused, false, false);
            let want = match (activity, focused) {
                ("blocked", _) => theme::WAITING,
                (_, true) => theme::FOCUS,
                _ => theme::BORDER,
            };
            for (x, y) in [(0, 0), (59, 0), (0, 5), (59, 9), (30, 9)] {
                assert_eq!(buf.get(x, y).unwrap().style.fg, want, "{activity} focused={focused} at {x},{y}");
            }
            assert_eq!(buf.get(5, 0).unwrap().style.bold, focused, "{activity}: bold name only when focused");
        }
    }

    /// Ctrl-] a: the next waiting pane after the focus, wrapping; the focus
    /// itself last; none when nothing waits.
    #[test]
    fn next_waiting_cycles_through_waiting_panes() {
        let leaves: Vec<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        let two = |n: &str| n == "b" || n == "d";
        assert_eq!(next_waiting(&leaves, "a", &two).as_deref(), Some("b"));
        assert_eq!(next_waiting(&leaves, "b", &two).as_deref(), Some("d"));
        assert_eq!(next_waiting(&leaves, "d", &two).as_deref(), Some("b"));
        assert_eq!(next_waiting(&leaves, "c", &two).as_deref(), Some("d"));
        let only = |n: &str| n == "c";
        assert_eq!(next_waiting(&leaves, "c", &only).as_deref(), Some("c"), "the focus itself, last");
        assert_eq!(next_waiting(&leaves, "a", &|_: &str| false), None);
    }

    /// A long name is cut with … so `observe` always fits; a short one is
    /// untouched; the title never passes its room.
    #[test]
    fn long_names_are_cut_so_observe_fits() {
        let long = "claude-refactor-the-attach-pipeline-and-the-preview-path";
        for room in [16u16, 20, 30, 46, 80, 120] {
            let segs = title_line(long, theme::State::Working, false, false, true, room, false);
            let text: String = segs.iter().map(|(t, _)| t.as_str()).collect();
            let w = crate::width::str_width(&text);
            assert!(w <= room as usize, "{room}: {text:?} is {w} wide");
            assert!(text.ends_with("  observe "), "{room}: {text:?}");
            if long.len() + 13 > room as usize {
                assert!(text.contains('…'), "{room}: {text:?}");
            } else {
                assert!(text.contains(long), "{room}: {text:?}");
            }
            // Without observe, the name gets the room.
            let plain: String = title_line(long, theme::State::Working, false, false, false, room, false).iter().map(|(t, _)| t.as_str()).collect();
            assert!(crate::width::str_width(&plain) <= room as usize && !plain.contains("observe"), "{room}: {plain:?}");
        }
        let short: String = title_line("grok-nvim", theme::State::Idle, false, false, true, 46, false).iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(short, " ○ grok-nvim  observe ");
        // Drawn in a 40-column pane: the corner is intact.
        let mut buf = Buffer::new(40, 4, theme::base());
        let line = title_line(long, theme::State::Working, false, true, true, 36, false);
        draw_frame(&mut buf, Rect::new(0, 0, 40, 4), theme::FOCUS, false);
        put_segs(&mut buf, 2, 0, 36, &line);
        let row = buf.row_text(0);
        assert!(row.starts_with("╭─ ● claude-") && row.contains("…  observe ") && row.ends_with('╮'), "{row:?}");
    }

    #[test]
    fn layouts_split_close_swap_and_cap_at_four() {
        let mut l = Layout::single("a");
        assert_eq!(l.rects(area()), vec![("a".to_string(), area())]);
        l.split(false, "b").unwrap();
        let r = l.rects(area());
        assert_eq!(r[0].1, Rect::new(0, 1, 50, 21));
        assert_eq!(r[1].1, Rect::new(50, 1, 50, 21));
        assert_eq!(l.focus, "b");
        l.split(true, "c").unwrap();
        let r = l.rects(area());
        assert_eq!(r.len(), 3);
        assert_eq!((r[1].1.y, r[2].1.x), (1, 50), "b on top right, c under it");
        assert!(l.split(true, "b").unwrap_err().contains("already on screen"));
        l.focus = "a".into();
        l.split(true, "d").unwrap();
        assert!(l.full());
        assert!(l.split(false, "e").unwrap_err().contains("4 panes at most"));
        // A 2x2 grid: every pane half wide.
        assert!(l.rects(area()).iter().all(|(_, r)| r.w == 50));
        l.swap("e").unwrap();
        assert_eq!(l.focus, "e");
        assert!(l.leaves().contains(&"e".to_string()) && !l.leaves().contains(&"d".to_string()));
        assert!(l.close("e"));
        assert_eq!(l.count(), 3);
        assert!(l.close("a") && l.close("b"));
        assert!(!l.close("c"), "the last pane closes the view");
    }

    #[test]
    fn focus_moves_by_arrows_and_zoom_shows_one() {
        let mut l = Layout::single("a");
        l.split(false, "b").unwrap();
        l.split(true, "c").unwrap();
        assert!(l.move_focus(area(), Arrow::Up));
        assert_eq!(l.focus, "b");
        assert!(l.move_focus(area(), Arrow::Left));
        assert_eq!(l.focus, "a");
        assert!(!l.move_focus(area(), Arrow::Left));
        assert!(l.move_focus(area(), Arrow::Right));
        assert_eq!(l.focus, "b", "the pane level with the top");
        l.zoom = true;
        assert_eq!(l.rects(area()), vec![("b".to_string(), area())]);
    }

    #[test]
    fn layout_round_trips_through_json_and_rejects_junk() {
        let mut l = Layout::single("a");
        l.split(false, "b").unwrap();
        l.split(true, "c").unwrap();
        let (back, open) = Layout::from_json(&l.to_json(true)).unwrap();
        assert_eq!(back, l);
        assert!(open);
        assert!(Layout::from_json(&json!({"root": {"pane": "../x"}})).is_none());
        assert!(Layout::from_json(&json!({"root": {"split": "right", "a": {"pane": "a"}, "b": {"pane": "a"}}})).is_none(), "a pane twice");
        let mut l = Layout::single("a");
        l.split(false, "gone").unwrap();
        assert!(l.retain(|n| n != "gone"));
        assert_eq!(l.leaves(), vec!["a".to_string()]);
        assert!(!l.retain(|_| false));
    }

    #[test]
    fn mouse_reports_come_out_of_the_keys() {
        let (rest, ev) = take_mouse(b"ab\x1b[<2;10;5Mc\x1b[<0;3;4m\x1b[<32;7;8M");
        assert_eq!(rest, b"abc".to_vec());
        assert_eq!(ev[0], Mouse { kind: MouseKind::Press(2), x: 9, y: 4 });
        assert_eq!(ev[1].kind, MouseKind::Release);
        assert_eq!(ev[2], Mouse { kind: MouseKind::Drag, x: 6, y: 7 });
    }

    #[test]
    fn content_is_inside_the_border_and_the_title_bar() {
        assert_eq!(content(Rect::new(0, 1, 50, 21)), Rect::new(1, 2, 48, 19));
    }

    /// Layouts as the user builds them, with the pane that owns the
    /// bottom-right corner: 1, 2 side by side, 2 stacked, 3 (both ways), 4.
    fn corner_layouts() -> Vec<(&'static str, Layout, &'static str)> {
        let mut out = vec![("1", Layout::single("a"), "a")];
        for (kind, l) in layouts() {
            let br = match kind {
                "2 side" | "2 stacked" => "b",
                "3" => "c",
                _ => "d",
            };
            out.push((kind, l, br));
        }
        // a over b, then a split right: (a | c) over b; b owns the corner.
        let mut three = Layout::single("a");
        three.split(true, "b").unwrap();
        three.focus = "a".into();
        three.split(false, "c").unwrap();
        out.push(("3 wide bottom", three, "b"));
        out
    }

    fn ws_app(l: Layout, w: u16, h: u16, waiting: &[&str]) -> (Workspace, App) {
        let mut app = App::new(w, h);
        app.agents.up = true;
        app.agents.loaded = true;
        let panes = l
            .leaves()
            .iter()
            .map(|n| json!({"name": n, "id": n, "lifecycle": "running", "activity": if waiting.contains(&n.as_str()) { "blocked" } else { "idle" }, "cwd": "/tmp"}))
            .collect();
        app.agents.set(Some(panes), vec![]);
        (Workspace::new(l, w, h), app)
    }

    /// No header and no footer: the panes cover every row; birdd and the
    /// daemon dot lead the top-left pane's top border, and `Ctrl-] ?` ends
    /// the bottom border of the pane in the bottom-right corner, for 1, 2,
    /// 3, and 4 panes.
    #[test]
    fn birdd_and_the_keys_sit_in_the_corner_pane_borders() {
        for (w, h) in [(120u16, 40u16), (166, 46), (244, 86)] {
            for (kind, l, br) in corner_layouts() {
                let at = format!("{kind} at {w}x{h}");
                let (ws, app) = ws_app(l, w, h, &[]);
                let (buf, _) = ws.draw(&app, false);
                let rects = ws.layout.rects(ws.area());
                assert_eq!(ws.area(), Rect::new(0, 0, w, h), "{at}");
                assert_eq!(rects.iter().map(|(_, r)| r.y).min(), Some(0), "{at}: no header rows");
                assert_eq!(rects.iter().map(|(_, r)| r.bottom()).max(), Some(h), "{at}: no footer row");
                let top = buf.row_text(0);
                assert!(top.starts_with("╭─ birdd ● ─ ○ a "), "{at}: {top:?}");
                assert_eq!(buf.get(3, 0).unwrap().style.fg, theme::FOCUS, "{at}: teal birdd");
                assert!(buf.get(3, 0).unwrap().style.bold, "{at}");
                assert_eq!((buf.get(9, 0).unwrap().ch.to_string(), buf.get(9, 0).unwrap().style.fg), app.daemon_dot(false), "{at}: the daemon dot");
                assert_eq!(top.matches("birdd").count(), 1, "{at}");
                for y in 0..h {
                    assert!(!buf.row_text(y).contains("split "), "{at}: no split N/N on row {y}");
                }
                let (_, r) = rects.iter().find(|(n, _)| n == br).unwrap();
                assert_eq!((r.right(), r.bottom()), (w, h), "{at}: {br} owns the corner");
                let bottom = buf.row_text(h - 1);
                assert!(bottom.ends_with(" Ctrl-] ? keys ─╯"), "{at}: {bottom:?}");
                let kx = bottom.chars().count() - " Ctrl-] ? keys ─╯".chars().count();
                assert!(kx as u16 > r.x, "{at}: inside {br}'s border");
                assert_eq!(bottom.matches("Ctrl-] ?").count(), 1, "{at}");
                // Every other pane keeps a plain bottom border.
                for (n, o) in &rects {
                    if n != br {
                        let line: String = (o.x + 1..o.right() - 1).map(|x| buf.get(x, o.bottom() - 1).unwrap().ch).collect();
                        assert!(line.chars().all(|c| c == '─'), "{at}: {n}: {line:?}");
                    }
                }
            }
        }
    }

    /// The panes get the four rows the header and footer had: an agent in
    /// one pane, or in a 2x2 grid, is four rows (two per pane) taller.
    #[test]
    fn panes_gain_the_four_header_and_footer_rows() {
        let grid = layouts().pop().unwrap().1;
        let inner = |l: &Layout, area: Rect| -> Vec<(u16, u16)> { l.rects(area).iter().map(|(_, r)| content(*r)).map(|c| (c.w, c.h)).collect() };
        for (w, h, one, four) in [(166u16, 46u16, (164, 44), (81, 21)), (244, 86, (242, 84), (120, 41))] {
            let ws = Workspace::new(Layout::single("a"), w, h);
            let old = Rect::new(0, 3, w, h - 4);
            assert_eq!(inner(&ws.layout, ws.area()), vec![one]);
            assert_eq!(inner(&ws.layout, old), vec![(one.0, one.1 - 4)]);
            let ws = Workspace::new(grid.clone(), w, h);
            assert_eq!(inner(&ws.layout, ws.area()), vec![four; 4], "{w}x{h}");
            let rows: u16 = ws.layout.rects(ws.area()).iter().filter(|(_, r)| r.x == 0).map(|(_, r)| content(*r).h).sum();
            let was: u16 = ws.layout.rects(old).iter().filter(|(_, r)| r.x == 0).map(|(_, r)| content(*r).h).sum();
            assert_eq!(rows, was + 4, "{w}x{h}");
        }
    }

    /// The waiting hint, a note, the first-run hint, and LEADER all show in
    /// the bottom-right pane's bottom border; never in a row of their own.
    #[test]
    fn keys_notes_and_leader_are_in_the_border_and_no_waiting_hint() {
        let grid = layouts().pop().unwrap().1;
        // No waiting hint in the border, with 0, 1, or 2 panes waiting
        // (and the focused one waiting); waiting panes keep amber borders.
        for waiting in [&[][..], &["b"], &["b", "c"], &["a", "d"]] {
            let (ws, app) = ws_app(grid.clone(), 166, 46, waiting);
            let (buf, _) = ws.draw(&app, false);
            let screen: Vec<String> = (0..46).map(|y| buf.row_text(y)).collect();
            let bottom = &screen[45];
            assert!(bottom.starts_with("╰") && bottom.ends_with("─ Ctrl-] ? keys ─╯"), "{waiting:?}: {bottom:?}");
            assert_eq!(bottom.matches("Ctrl-]").count(), 1, "{bottom:?}");
            assert!(!screen.iter().any(|l| l.contains("is waiting") || l.contains("jump") || l.contains('◆') && !l.contains("╭")), "{waiting:?}: {screen:#?}");
            for (n, r) in ws.layout.rects(ws.area()) {
                let fg = buf.get(r.x, r.y + 1).unwrap().style.fg;
                assert_eq!(fg == theme::WAITING, waiting.contains(&n.as_str()), "{waiting:?}: {n}'s border");
            }
        }
        let (mut ws, app) = ws_app(grid, 166, 46, &["b"]);
        let last = |ws: &Workspace| ws.draw(&app, false).0.row_text(45);
        // A note takes the place of the keys, then goes.
        ws.say("no pane is waiting", false);
        let row = last(&ws);
        assert!(row.ends_with(" no pane is waiting ─╯") && !row.contains("keys"), "{row:?}");
        ws.say("4 panes at most: close one to split", true);
        let (buf, _) = ws.draw(&app, false);
        let row = buf.row_text(45);
        let x = row.find("4 panes").map(|b| row[..b].chars().count()).unwrap() as u16;
        assert_eq!(buf.get(x, 45).unwrap().style.fg, theme::ERROR, "{row:?}");
        ws.note = None;
        // The first-run hint, whole, even though it is wider than the pane.
        ws.hint = Some(Instant::now());
        let row = last(&ws);
        assert!(row.ends_with(&format!(" {FIRST_HINT} ─╯")), "{row:?}");
        assert!(row.starts_with("╰"), "{row:?}");
        ws.hint = None;
        // LEADER while pending, in amber.
        ws.pending = true;
        let row = last(&ws);
        assert!(row.contains("LEADER: s split") && row.ends_with("? keys ─╯"), "{row:?}");
        ws.pending = false;
        // Narrow, with a pane waiting: still only the keys.
        let (ws, app) = ws_app(layouts().pop().unwrap().1, 80, 24, &["b"]);
        let row = ws.draw(&app, false).0.row_text(23);
        assert!(row.ends_with("─ Ctrl-] ? keys ─╯") && !row.contains("waiting"), "{row:?}");
        // One pane: birdd and the keys on the same pane.
        let (ws, app) = ws_app(Layout::single("a"), 120, 40, &[]);
        let (buf, _) = ws.draw(&app, false);
        assert!(buf.row_text(0).starts_with("╭─ birdd ● ─ ○ a ") && buf.row_text(39).ends_with(" Ctrl-] ? keys ─╯"));
        // ASCII: the same words, plain lines.
        let (ws, app) = ws_app(layouts().pop().unwrap().1, 166, 46, &["b"]);
        let (buf, _) = ws.draw(&app, true);
        assert!(buf.row_text(0).starts_with("+- birdd * - o a "), "{}", buf.row_text(0));
        assert!(buf.row_text(45).ends_with("- Ctrl-] ? keys -+") && !buf.row_text(45).contains('!'), "{}", buf.row_text(45));
    }

    /// The pane menu: Split right, Split down, Swap agent, Close pane; no
    /// Change model, and m in the menu does nothing (Ctrl-] m still works).
    #[test]
    fn pane_menu_has_no_change_model_and_no_m() {
        assert_eq!(MENU.iter().map(|m| m.1).collect::<Vec<_>>(), vec!["Split right", "Split down", "Swap agent…", "Close pane"]);
        assert!(!MENU.iter().any(|m| m.2 == "m" || matches!(m.3, Act::Model)));
        let (mut ws, mut app) = ws_app(Layout::single("a"), 120, 40, &[]);
        ws.overlay = Some(Overlay::Menu { sel: 0, at: None });
        let (buf, _) = ws.draw(&app, false);
        let screen: Vec<String> = (0..40).map(|y| buf.row_text(y)).collect();
        assert!(!screen.iter().any(|l| l.contains("Change model")), "{screen:#?}");
        let top = screen.iter().position(|l| l.contains("PANE")).unwrap();
        for (i, label) in ["Split right", "Split down", "Swap agent", "Close pane"].iter().enumerate() {
            assert!(screen[top + 2 + i].contains(label), "{screen:#?}");
        }
        assert!(screen[top + 7].contains("right-click a pane"), "the hint is inside the box: {screen:#?}");
        assert!(screen[top + 8].contains('╰'), "{screen:#?}");
        ws.overlay_key(&mut app, Key::Char('m'));
        assert!(matches!(ws.overlay, Some(Overlay::Menu { .. })), "m does nothing in the menu");
        // The leader's m (Ctrl-] m) is still listed.
        assert!(key_rows("Ctrl-]").iter().any(|(k, _, a)| k == "Ctrl-] m" && matches!(a, Some(Act::Model))));
    }

    /// Every split hint shows the configured leader: the border's keys and
    /// waiting hint, notes, the first-run hint, the menu's hint, the key
    /// list, and an exited pane's note; Ctrl-] shows nowhere.
    #[test]
    fn every_split_hint_shows_the_configured_leader() {
        let grid = layouts().pop().unwrap().1;
        let (mut ws, mut app) = ws_app(grid, 166, 46, &["b"]);
        let screen = |ws: &Workspace, app: &App| -> String { let (buf, _) = ws.draw(app, false); (0..46).map(|y| buf.row_text(y)).collect::<Vec<_>>().join("\n") };
        // Default: Ctrl-].
        assert!(screen(&ws, &app).lines().last().unwrap().ends_with("─ Ctrl-] ? keys ─╯"));
        app.opts.leader = 0x02;
        let s = screen(&ws, &app);
        assert!(s.lines().last().unwrap().ends_with("─ Ctrl-b ? keys ─╯") && !s.contains("jump"), "{s}");
        ws.hint = Some(Instant::now());
        let s = screen(&ws, &app);
        assert!(s.contains("Ctrl-b then s split") && !s.contains("Ctrl-]"), "{s}");
        ws.hint = None;
        // The menu's hint (three panes: splitting is still allowed).
        let full = std::mem::replace(&mut ws.layout, layouts()[2].1.clone());
        ws.overlay = Some(Overlay::Menu { sel: 0, at: None });
        let s = screen(&ws, &app);
        ws.layout = full;
        assert!(s.contains("right-click a pane, or Ctrl-b s") && !s.contains("Ctrl-]"), "{s}");
        ws.overlay = Some(Overlay::Keys { sel: 0 });
        let s = screen(&ws, &app);
        for k in ["Ctrl-b s", "Ctrl-b z", "Ctrl-b x", "Ctrl-b a", "Ctrl-b m", "Ctrl-b d", "Ctrl-b Ctrl-b"] {
            assert!(s.contains(k), "{k}: {s}");
        }
        assert!(!s.contains("Ctrl-]"), "{s}");
        ws.overlay = None;
        // Notes made from keys.
        ws.layout.zoom = true;
        ws.act(&app, Act::Focus(Arrow::Left));
        assert!(screen(&ws, &app).contains("zoomed: Ctrl-b z first"), "{}", screen(&ws, &app));
        ws.layout.zoom = false;
        ws.note = None;
        // An exited pane says how to close or restart it with this leader.
        let mut buf = Buffer::new(80, 10, theme::base());
        let p = json!({"name": "a", "lifecycle": "exited", "activity": "idle"});
        let c = Conn { stream: None, vt: Vt::new(10, 4), write: true, error: None, asked: (10, 4), retry: Instant::now(), scroll_back: 0 };
        draw_pane_lead(&mut buf, Rect::new(0, 0, 80, 10), "a", Some(&p), Some(&c), false, false, false, &[], "Ctrl-b");
        assert!(buf.row_text(1).contains("Ctrl-b x closes the pane · Ctrl-b m restarts"), "{}", buf.row_text(1));
    }

    /// Zoomed, a small `zoom` marker follows birdd and the dot in the
    /// top-left border (the header that said so is gone); not otherwise.
    #[test]
    fn zoom_marker_follows_birdd() {
        let grid = layouts().pop().unwrap().1;
        let (mut ws, app) = ws_app(grid, 166, 46, &[]);
        let top = |ws: &Workspace| ws.draw(&app, false).0.row_text(0);
        assert!(!top(&ws).contains("zoom"), "{}", top(&ws));
        ws.layout.focus = "d".into();
        ws.act(&app, Act::Zoom);
        assert!(ws.layout.zoom);
        let row = top(&ws);
        assert!(row.starts_with("╭─ birdd ● zoom ─ ○ d "), "{row:?}");
        let (buf, _) = ws.draw(&app, false);
        assert_eq!(buf.get(11, 0).unwrap().style.fg, theme::FOCUS, "teal marker");
        assert!(buf.row_text(45).ends_with(" Ctrl-] ? keys ─╯"), "one pane: the keys in its border");
        ws.act(&app, Act::Zoom);
        assert!(!top(&ws).contains("zoom"));
    }

    /// At the smallest window (60x16) with many agents, the split dialogs
    /// fit: whatever has the focus (the selected agent, each field, each
    /// button) is on screen and inside the box. Larger windows keep the
    /// roomy layout with its hint.
    #[test]
    fn split_dialogs_fit_a_small_window_with_many_agents() {
        let names: Vec<String> = (1..=12).map(|i| format!("agent-{i:02}")).collect();
        let mut l = Layout::single(&names[0]);
        l.split(false, &names[1]).unwrap();
        for (w, h) in [(60u16, 16u16), (60, 18), (80, 24), (120, 40)] {
            let mut ws = Workspace::new(l.clone(), w, h);
            let mut app = App::new(w, h);
            app.agents.loaded = true;
            app.agents.up = true;
            app.agents.set(Some(names.iter().map(|n| json!({"name": n, "id": n, "lifecycle": "running", "activity": "idle", "cwd": "/tmp"})).collect()), vec![]);
            let base = ws.picker(&app, Purpose::Split(false));
            assert_eq!(base.list.len(), 10, "{w}x{h}");
            for focus in 0..=6 {
                for sel in [0, 5, 9] {
                    let mut p = ws.picker(&app, Purpose::Split(false));
                    p.focus = focus;
                    p.sel = sel;
                    ws.overlay = Some(Overlay::Picker(Box::new(p)));
                    let (buf, _) = ws.draw(&app, false);
                    let rows: Vec<String> = (0..h).map(|y| buf.row_text(y)).collect();
                    let at = format!("{w}x{h} focus {focus} sel {sel}");
                    let find = |t: &str| rows.iter().position(|r| r.contains(t)).unwrap_or_else(|| panic!("{at}: {t} off screen: {rows:#?}"));
                    let top = find("NEW PANE");
                    let bottom = (top + 1..h as usize).find(|&y| rows[y].contains('╰')).unwrap_or_else(|| panic!("{at}: no bottom: {rows:#?}"));
                    for t in ["Show an agent", "Or start a new one", "Tool", "Model", "Folder", "Name", "Open in pane", "Cancel", &names[2 + sel]] {
                        let y = find(t);
                        assert!(y > top && y < bottom, "{at}: {t} outside the box: {rows:#?}");
                    }
                    assert_eq!(rows.iter().any(|r| r.contains("Tab next field")), h >= 18, "{at}: the hint only when it fits");
                }
            }
            // Change model: many choices, the selected one and the buttons show.
            let options: Vec<String> = (1..=9).map(|i| format!("model-{i}")).collect();
            for (sel, confirm, waiting) in [(0, false, false), (5, false, false), (9, false, false), (8, true, true), (9, true, false)] {
                let mut other = Field::default();
                other.text = "custom-x".into();
                let m = ModelPick { name: names[0].clone(), current: Some("model-1".into()), options: options.clone(), sel, other, waiting, confirm };
                ws.overlay = Some(Overlay::Model(Box::new(m)));
                let (buf, _) = ws.draw(&app, false);
                let rows: Vec<String> = (0..h).map(|y| buf.row_text(y)).collect();
                let at = format!("{w}x{h} model sel {sel} confirm {confirm}");
                let find = |t: &str| rows.iter().position(|r| r.contains(t)).unwrap_or_else(|| panic!("{at}: {t} off screen: {rows:#?}"));
                let top = find("CHANGE MODEL");
                let bottom = (top + 1..h as usize).find(|&y| rows[y].contains('╰')).unwrap();
                let chosen = if sel == 9 { "other:".to_string() } else { options[sel].clone() };
                let mut want = vec!["Now".to_string(), chosen];
                if confirm {
                    want.extend(["Restart with model".to_string(), "Cancel".to_string(), "This restarts".to_string()]);
                } else {
                    want.push("Enter: next".to_string());
                }
                for t in &want {
                    let y = find(t);
                    assert!(y > top && y < bottom, "{at}: {t} outside the box: {rows:#?}");
                }
            }
            ws.overlay = None;
        }
    }

    /// tui.leader changed while the split view is open: the filter takes
    /// the new key (the hints already show it); the old key is then plain.
    #[test]
    fn a_leader_change_reaches_the_filter() {
        let (_, mut app) = ws_app(Layout::single("a"), 120, 40, &[]);
        let mut f = LeaderFilter::new(app.opts.leader);
        assert!(!sync_leader(&mut f, &app), "no change, no new filter");
        assert_eq!(f.feed(b"\x1d"), vec![Leader::Pending]);
        app.opts.leader = 0x02;
        assert!(sync_leader(&mut f, &app));
        assert_eq!(f.leader, 0x02);
        assert_eq!(f.feed(b"z"), vec![Leader::Send(b"z".to_vec())], "the old key's pending leader is dropped");
        assert_eq!(f.feed(b"\x02z"), vec![Leader::Cmd(Cmd::Zoom)]);
        assert_eq!(f.feed(b"\x1dz"), vec![Leader::Send(b"\x1dz".to_vec())], "Ctrl-] is a plain key now");
        assert!(!sync_leader(&mut f, &app));
    }

    #[test]
    fn picker_auto_name_is_tool_dash_folder_then_numbers() {
        let p = Picker {
            purpose: Purpose::Swap,
            list: vec![],
            sel: 0,
            focus: 1,
            tools: vec!["claude".into()],
            tool: 0,
            model: Field::default(),
            folder: Field::new("~/herd"),
            name: Field::default(),
        };
        assert_eq!(p.auto_name(&[]), "claude-herd");
        assert_eq!(p.auto_name(&["claude-herd".into(), "claude-herd-2".into()]), "claude-herd-3");
    }
}
