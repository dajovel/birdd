//! The birdd terminal app: bare `birdd` in a terminal, or `bird tui`.
//!
//! A client of the same socket as `bird`; every change runs the `bird`
//! binary. See docs/TUI-DESIGN.md.

pub mod agents;
pub mod attach;
pub mod cmds;
pub mod data;
pub mod dialog;
pub mod form;
pub mod inboxtab;
pub mod input;
pub mod keys;
pub mod preview;
pub mod render;
pub mod settings;
pub mod split;
pub mod term;
pub mod theme;
pub mod ui;

use dialog::Dialog;
use input::{Decoder, Key};
use serde_json::Value;
use std::sync::mpsc::{channel, Receiver, Sender};
use render::{Buffer, ColorMode, Rect, Renderer, Style};
use std::time::{Duration, Instant};

pub const MIN_W: u16 = 60;
pub const MIN_H: u16 = 16;
/// Rows the tab bar takes: the active tab is boxed (a row above and below).
pub const TOP: u16 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Agents,
    Inbox,
    Commands,
    Config,
}

impl Tab {
    pub fn label(self) -> &'static str {
        match self {
            Tab::Agents => "Agents",
            Tab::Inbox => "Inbox",
            Tab::Commands => "Commands",
            Tab::Config => "Config",
        }
    }
}

/// Settings of the app itself (`tui.*` in config.json).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opts {
    pub mouse: bool,
    pub ascii: bool,
    pub motion: bool,
    /// The attach leader byte (Ctrl-] is 0x1d).
    pub leader: u8,
    /// Draw attached panes inside the app (else hand the terminal over).
    pub rendered: bool,
    /// State labels as coloured shapes only (`tui.labels shapes`).
    pub shapes: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self { mouse: false, ascii: false, motion: false, leader: 0x1d, rendered: true, shapes: false }
    }
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    pub until: Instant,
}

/// What a key asks the app to do.
pub enum Action {
    None,
    Redraw,
    Toast(String, bool),
    Dialog(Dialog),
    /// Run `bird ARGV` in the background; `tag` names it in the result.
    Run { tag: String, argv: Vec<String> },
    Attach { name: String, observe: bool },
    NewAgent,
    /// Put text on the terminal's clipboard (OSC 52).
    Copy(String),
    /// Show this agent on the Agents tab.
    Goto(String),
    /// Open the split view on this agent.
    Split(String),
}

pub fn cmds_wrap(text: &str, w: usize) -> Vec<String> {
    cmds::wrap(text, w)
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub struct App {
    pub tab: Tab,
    pub w: u16,
    pub h: u16,
    pub opts: Opts,
    pub inbox_on: bool,
    /// The keys panel (`?`), docked in place of the left pane.
    pub panel: Option<keys::Panel>,
    pub quit: bool,
    pub toast: Option<Toast>,
    pub agents: agents::Agents,
    pub commands: cmds::Commands,
    pub config: settings::Settings,
    pub harnesses: Vec<Value>,
    pub inbox: inboxtab::Inbox,
    pub snapshots: u64,
    pub dialog: Option<Dialog>,
    pub settings: Value,
    pub outdated: bool,
    pub tx: Option<Sender<data::Msg>>,
    pub refresh: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Commands still running: (tag, shown command line).
    pub running: Vec<(String, String)>,
    /// An attach the event loop should start.
    pub attach: Option<(String, bool)>,
    /// The split view the event loop should open: (agent, open its menu);
    /// an empty name restores the saved layout.
    pub split_want: Option<(String, bool)>,
    pub rt: Option<std::path::PathBuf>,
    pub preview: Option<preview::Preview>,
    /// The pane the preview should show, and since when it was wanted.
    pub preview_want: Option<(String, Instant)>,
    /// Where each tab label was drawn (x from, x to), for mouse clicks.
    pub tab_hits: std::cell::RefCell<Vec<(u16, u16, Tab)>>,
    pub color: ColorMode,
}

impl App {
    pub fn new(w: u16, h: u16) -> Self {
        Self {
            tab: Tab::Agents,
            w,
            h,
            opts: Opts::default(),
            inbox_on: false,
            panel: None,
            quit: false,
            toast: None,
            agents: agents::Agents::default(),
            commands: cmds::Commands::default(),
            config: settings::Settings::default(),
            harnesses: Vec::new(),
            inbox: inboxtab::Inbox::default(),
            snapshots: 0,
            dialog: None,
            settings: Value::Null,
            outdated: false,
            tx: None,
            refresh: None,
            running: Vec::new(),
            attach: None,
            split_want: None,
            rt: None,
            preview: None,
            preview_want: None,
            tab_hits: Default::default(),
            color: ColorMode::True,
        }
    }

    /// A mouse report (only arrives while tui.mouse is on).
    fn mouse(&mut self, m: input::Mouse) -> bool {
        use input::MouseKind;
        if self.dialog.is_some() || self.panel.is_some() {
            return false;
        }
        let scroll = match m.kind {
            MouseKind::ScrollUp => -3,
            MouseKind::ScrollDown => 3,
            MouseKind::Press(0) => 0,
            _ => return false,
        };
        if m.y < TOP && scroll == 0 {
            let hit = self.tab_hits.borrow().iter().find(|(a, b, _)| m.x >= *a && m.x < *b).map(|h| h.2);
            if let Some(tab) = hit {
                self.tab = tab;
                return true;
            }
            return false;
        }
        let in_rows = |(r, top): (Rect, usize)| r.contains(m.x, m.y).then(|| top + (m.y - r.y) as usize);
        match self.tab {
            Tab::Agents => {
                let (r, _) = self.agents.hit.get();
                if scroll != 0 {
                    self.agents.scroll_by(scroll);
                } else if r.contains(m.x, m.y) {
                    self.agents.focus_preview = false;
                    self.agents.click_row((m.y - r.y) as usize);
                } else if m.x >= r.right() {
                    self.agents.focus_preview = true;
                }
                self.sync_preview();
            }
            Tab::Commands => {
                let n = self.commands.visible().len();
                if scroll != 0 {
                    if self.commands.focus_detail {
                        self.commands.scroll = (self.commands.scroll as isize + scroll).max(0) as usize;
                    } else {
                        self.commands.sel = (self.commands.sel as isize + scroll).clamp(0, n.saturating_sub(1) as isize) as usize;
                    }
                } else if let Some(i) = in_rows(self.commands.hit.get()) {
                    if i < n {
                        self.commands.sel = i;
                        self.commands.focus_detail = false;
                        self.commands.show_result = false;
                    }
                } else if m.x >= self.commands.hit.get().0.right() {
                    self.commands.focus_detail = true;
                }
            }
            Tab::Config => {
                let rows = settings::rows(&self.settings, &self.harnesses);
                let target = if scroll != 0 {
                    Some((self.config.sel as isize + scroll).clamp(0, rows.len() as isize - 1) as usize)
                } else {
                    in_rows(self.config.hit.get())
                };
                if let Some(i) = target.filter(|i| rows.get(*i).is_some_and(|r| !matches!(r.kind, settings::RowKind::Header))) {
                    self.config.sel = i;
                }
            }
            Tab::Inbox => {
                let n = self.inbox.entries.len();
                if scroll != 0 {
                    self.inbox.sel = (self.inbox.sel as isize + scroll).clamp(0, n.saturating_sub(1) as isize) as usize;
                } else if let Some(i) = in_rows(self.inbox.hit.get()).filter(|i| *i < n) {
                    self.inbox.sel = i;
                }
            }
        }
        true
    }

    /// Check what the preview shows against the selection; schedule a
    /// (re)connect after a short pause so scrolling does not reconnect per row.
    pub fn sync_preview(&mut self) {
        let Some(p) = self.agents.selected() else {
            self.preview = None;
            self.preview_want = None;
            return;
        };
        let id = p["id"].as_str().unwrap_or("").to_string();
        let exited = agents::state_of(p) == theme::State::Exited;
        let size = (p["cols"].as_u64(), p["rows"].as_u64());
        let ok = match &self.preview {
            Some(pv) if pv.id == id && pv.exited == exited => {
                exited
                    || (pv.stream.is_some()
                        && match size {
                            (Some(c), Some(r)) => pv.size() == (c as u16, r as u16),
                            _ => true,
                        })
            }
            _ => false,
        };
        if ok {
            self.preview_want = None;
        } else if self.preview_want.as_ref().map(|(w, _)| w != &id).unwrap_or(true) {
            self.preview_want = Some((id, Instant::now()));
        }
    }

    /// Open the wanted preview once its pause has passed. True if opened.
    pub fn open_preview(&mut self) -> bool {
        let Some((id, since)) = &self.preview_want else {
            return false;
        };
        if since.elapsed() < Duration::from_millis(150) {
            return false;
        }
        let id = id.clone();
        self.preview_want = None;
        let Some(p) = self.agents.panes.iter().find(|p| p["id"].as_str() == Some(&id)).cloned() else {
            return false;
        };
        let Some(rt) = self.rt.clone() else {
            return false;
        };
        let name = agents::name_of(&p).to_string();
        let show = self.settings["show_last_screen"] != false;
        self.preview = Some(if agents::state_of(&p) == theme::State::Exited {
            preview::Preview::frozen(&rt, &name, &id, show)
        } else {
            preview::Preview::open(&rt, &name, &id, self.preview_size())
        });
        true
    }

    /// Take the terminal's size. True when it changed; the previewed agent
    /// is sent the new preview size at once.
    pub fn refit(&mut self, (w, h): (u16, u16)) -> bool {
        if (w, h) == (self.w, self.h) {
            return false;
        }
        self.w = w;
        self.h = h;
        self.fit_preview();
        true
    }

    /// The preview's inner size (where the agent's screen is drawn).
    pub fn preview_size(&self) -> (u16, u16) {
        if self.w < MIN_W || self.h < MIN_H {
            return (0, 0);
        }
        let (_, r) = agents::Agents::layout(Rect::new(0, TOP, self.w, self.h - TOP - 1));
        (r.w.saturating_sub(2), r.h.saturating_sub(2))
    }

    /// Keep the previewed agent the size of the preview (new agents, a
    /// window resize, and after an attach used another size).
    pub fn fit_preview(&mut self) {
        let size = self.preview_size();
        if let Some(pv) = self.preview.as_mut() {
            if !pv.exited {
                pv.fit(size);
            }
        }
    }

    /// Start reading from birdd. Returns the channel the loop drains.
    pub fn connect(&mut self) -> Receiver<data::Msg> {
        let (tx, rx) = channel();
        self.rt = data::runtime_dir();
        let f = data::start(tx.clone());
        self.refresh = Some(f.refresh);
        self.tx = Some(tx);
        rx
    }

    pub fn poke(&self) {
        if let Some(r) = &self.refresh {
            r.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn on_msg(&mut self, msg: data::Msg) {
        match msg {
            data::Msg::Snapshot(snap) => {
                self.snapshots += 1;
                self.settings = snap.settings;
                self.harnesses = snap.harnesses;
                if let Some((e, a, l, k)) = snap.inbox {
                    self.inbox.set(e, a, l, k);
                }
                let t = &self.settings["tui"];
                let opts = Opts {
                    mouse: t["mouse"] == true,
                    ascii: t["ascii"] == true,
                    motion: t["motion"] == true,
                    leader: match t["leader"].as_str() {
                        Some("C-^") => 0x1e,
                        Some("C-_") => 0x1f,
                        _ => 0x1d,
                    },
                    rendered: t["attach"] != "passthrough",
                    shapes: t["labels"] == "shapes",
                };
                self.agents.shapes = opts.shapes;
                if opts.mouse != self.opts.mouse {
                    term::set_mouse(opts.mouse);
                }
                self.opts = opts;
                // Bird off: open on Config, where it can be turned on.
                if self.snapshots == 1 && self.settings["enabled"] != true {
                    self.tab = Tab::Config;
                }
                self.outdated = snap.outdated;
                self.inbox_on = self.settings.pointer("/inbox/enabled") == Some(&Value::Bool(true));
                if !self.tabs().contains(&self.tab) {
                    self.tab = Tab::Agents;
                }
                self.agents.set(snap.panes, snap.pending);
                self.sync_preview();
            }
            data::Msg::Done(done) => {
                self.running.retain(|(t, _)| t != &done.tag);
                if done.tag.starts_with("cmd:") {
                    let line = format!("exit {}: {}", done.code, dialog::shown(&done.argv));
                    let ok = done.ok;
                    self.commands.on_done(done);
                    self.toast(line, !ok);
                    self.poke();
                    return;
                }
                if done.ok {
                    let what = if done.text.is_empty() { format!("done: {}", dialog::shown(&done.argv)) } else { done.text.clone() };
                    self.toast(what, false);
                } else {
                    let msg = if done.text.is_empty() { format!("failed: {}", dialog::shown(&done.argv)) } else { done.text.clone() };
                    self.toast(msg, true);
                }
                self.poke();
            }
        }
    }

    pub fn act(&mut self, action: Action) -> bool {
        match action {
            Action::None => return false,
            Action::Redraw => {}
            Action::Toast(t, e) => self.toast(t, e),
            Action::Dialog(d) => self.dialog = Some(d),
            Action::Run { tag, argv } => self.run(&tag, argv),
            Action::Attach { name, observe } => self.attach = Some((name, observe)),
            Action::Split(name) => self.split_want = Some((name, false)),
            Action::Goto(name) => {
                if let Some(id) = self.agents.panes.iter().find(|p| agents::name_of(p) == name).and_then(|p| p["id"].as_str()) {
                    self.agents.sel_id = Some(id.to_string());
                    self.agents.search = None;
                    self.tab = Tab::Agents;
                    self.sync_preview();
                } else {
                    self.toast(format!("{name} is not in the agent list any more"), false);
                }
            }
            Action::Copy(text) => {
                let _ = term::write_all(format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).as_bytes());
                self.toast(format!("copied: {text}"), false);
            }
            Action::NewAgent => {
                let done = data::run_now(&["harness".into(), "list".into(), "--enabled".into()]);
                if !done.ok {
                    self.toast(format!("harness list: {}", done.text), true);
                } else {
                    let list = done.value.as_array().cloned().unwrap_or_default();
                    self.dialog = Some(agents::Agents::new_agent_dialog(list));
                }
            }
        }
        true
    }

    pub fn run(&mut self, tag: &str, argv: Vec<String>) {
        let shown = dialog::shown(&argv);
        let Some(tx) = self.tx.clone() else {
            self.toast(format!("not connected: {shown}"), true);
            return;
        };
        self.toast(format!("runs: {shown}"), false);
        self.running.push((tag.to_string(), shown.clone()));
        if tag.starts_with("cmd:") {
            // The form already put --json in (or left it out on purpose).
            let pid = data::run_bg(tx, tag, argv, false, Duration::from_secs(150));
            self.commands.running = Some((shown, Instant::now(), pid));
            self.commands.show_result = false;
        } else {
            data::run_bg(tx, tag, argv, true, Duration::from_secs(30));
        }
    }

    pub fn tabs(&self) -> Vec<Tab> {
        let mut out = vec![Tab::Agents];
        if self.inbox_on {
            out.push(Tab::Inbox);
        }
        out.push(Tab::Commands);
        out.push(Tab::Config);
        out
    }

    fn cycle(&mut self, delta: isize) {
        let tabs = self.tabs();
        let at = tabs.iter().position(|t| *t == self.tab).unwrap_or(0) as isize;
        let n = tabs.len() as isize;
        self.tab = tabs[((at + delta) % n + n) as usize % n as usize];
    }

    pub fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast { text: text.into(), error, until: Instant::now() + Duration::from_secs(4) });
    }

    /// Handle one key. Returns true when the screen should be redrawn.
    pub fn key(&mut self, key: Key) -> bool {
        if let Some(p) = self.panel.as_mut() {
            if let Key::Mouse(_) = key {
                return false;
            }
            match p.key(&key) {
                keys::Outcome::Stay => {}
                keys::Outcome::Close => self.panel = None,
                keys::Outcome::Info(t) => self.toast(t, false),
                keys::Outcome::Send(k) => {
                    self.panel = None;
                    return self.key(k) || true;
                }
            }
            return true;
        }
        if let Some(d) = self.dialog.as_mut() {
            match d.key(&key) {
                dialog::Outcome::Stay => {}
                dialog::Outcome::Close => self.dialog = None,
                dialog::Outcome::Next(next) => self.dialog = Some(*next),
                dialog::Outcome::Run { tag, argv } => {
                    self.dialog = None;
                    self.run(&tag, argv);
                }
            }
            return true;
        }
        if let Key::Mouse(m) = key {
            return self.mouse(m);
        }
        if self.tab_typing() {
            return self.tab_key(key);
        }
        match key {
            Key::Tab => self.cycle(1),
            Key::BackTab => self.cycle(-1),
            Key::Char(c @ '1'..='4') => {
                let tabs = self.tabs();
                if let Some(t) = tabs.get((c as u8 - b'1') as usize) {
                    self.tab = *t;
                }
            }
            Key::Char('?') => self.panel = Some(keys::Panel::new(self.tab)),
            Key::Char('q') | Key::Ctrl('c') => self.quit = true,
            key => return self.tab_key(key),
        }
        true
    }

    fn tab_typing(&self) -> bool {
        match self.tab {
            Tab::Agents => self.agents.typing(),
            Tab::Commands => self.commands.typing(),
            _ => false,
        }
    }

    fn page(&self) -> usize {
        (self.h as usize).saturating_sub(12).max(1)
    }

    fn tab_key(&mut self, key: Key) -> bool {
        let page = self.page();
        let action = match self.tab {
            Tab::Agents => self.agents.key(&key, page),
            Tab::Commands => {
                let pane = self.agents.selected().map(|p| agents::name_of(p).to_string());
                let harness = self.harnesses.iter().find(|h| h["enabled"] != false).and_then(|h| h["name"].as_str()).map(String::from);
                self.commands.key(&key, page, pane, harness)
            }
            Tab::Config => {
                let rows = settings::rows(&self.settings, &self.harnesses);
                self.config.key(&key, &rows)
            }
            Tab::Inbox => self.inbox.key(&key, page, &self.agents.pending),
        };
        let changed = self.act(action);
        if self.tab == Tab::Agents {
            self.sync_preview();
        }
        changed
    }

    /// Draw the whole screen. Returns the buffer and the cursor, if shown.
    pub fn draw(&mut self) -> (Buffer, Option<(u16, u16)>) {
        let mut buf = Buffer::new(self.w, self.h, theme::base());
        if self.w < MIN_W || self.h < MIN_H {
            let msg = format!("window too small (needs {MIN_W}×{MIN_H})");
            let msg = ui::clip(&msg, self.w as usize);
            let x = (self.w as usize).saturating_sub(crate::width::str_width(&msg)) / 2;
            buf.put(x as u16, self.h / 2, &msg, theme::text2(), self.w);
            return (buf, None);
        }
        self.draw_tabbar(&mut buf);
        let body = Rect::new(0, TOP, self.w, self.h - TOP - 1);
        let mut cursor = self.draw_body(&mut buf, body);
        if let Some(p) = &self.panel {
            p.draw(&mut buf, self.left_rect(body), self.opts.ascii);
            cursor = None;
        }
        self.draw_footer(&mut buf);
        if let Some(d) = &self.dialog {
            cursor = d.draw(&mut buf, self.opts.ascii);
        }
        if self.color == ColorMode::None {
            // No color: the focused tab and focus blocks read as reverse video.
            for cell in buf.cells.iter_mut() {
                if cell.style.bg == theme::FOCUS {
                    cell.style.reverse = true;
                }
            }
        }
        (buf, cursor)
    }

    fn draw_tabbar(&self, buf: &mut Buffer) {
        self.draw_tabbar_with(buf, None);
    }

    /// The tab bar, with an optional note (the split view's `split N/4`).
    /// No fill anywhere: the active tab's word sits in a rounded box in
    /// the focus colour (0 spaces inside), the others are plain text.
    fn draw_tabbar_with(&self, buf: &mut Buffer, note: Option<&str>) {
        let w = buf.w;
        buf.fill(Rect::new(0, 0, w, TOP), theme::base());
        let y = 1;
        let mut x = 1;
        let mut hits = self.tab_hits.borrow_mut();
        hits.clear();
        x += buf.put(x, y, "birdd", Style::new(theme::FOCUS, theme::SURFACE).bold(), 5);
        x += 1;
        x += buf.put(x, y, if self.opts.ascii { "|" } else { "│" }, theme::dim(), 1);
        x += 3;
        let l = theme::lines(self.opts.ascii);
        let edge = Style::new(theme::FOCUS, theme::SURFACE);
        for tab in self.tabs() {
            let mut label = tab.label().to_string();
            let mut badge = String::new();
            if tab == Tab::Inbox && self.inbox.unread() > 0 {
                label = format!("{label} {}", self.inbox.unread());
            }
            if tab == Tab::Agents && self.agents.up {
                label = format!("{label} {}", self.agents.panes.len());
                let waiting = self.agents.waiting_count();
                if waiting > 0 {
                    badge = format!(" {}{waiting}", theme::State::Waiting.glyph(self.opts.ascii));
                }
            }
            let tw = (crate::width::str_width(&label) + crate::width::str_width(&badge)) as u16;
            if x + tw + 2 > w {
                break;
            }
            let start = x - 1;
            if tab == self.tab {
                // The box: borders in the cells right before and after the word.
                let (x0, x1) = (x - 1, x + tw);
                for bx in x0 + 1..x1 {
                    buf.set(bx, 0, l.h, edge);
                    buf.set(bx, 2, l.h, edge);
                }
                buf.set(x0, 0, l.tl, edge);
                buf.set(x1, 0, l.tr, edge);
                buf.set(x0, 1, l.v, edge);
                buf.set(x1, 1, l.v, edge);
                buf.set(x0, 2, l.bl, edge);
                buf.set(x1, 2, l.br, edge);
                buf.put(x, y, &label, theme::base().bold(), tw);
            } else {
                buf.put(x, y, &label, theme::text2(), tw);
            }
            if !badge.is_empty() {
                let lw = crate::width::str_width(&label) as u16;
                buf.put(x + lw, y, &badge, Style::new(theme::WAITING, theme::SURFACE).bold(), tw - lw);
            }
            x += tw;
            hits.push((start, x + 1, tab));
            x += 3;
        }
        drop(hits);
        if let Some(note) = note {
            let nx = (x + 3).max(w * 3 / 5);
            if w > nx + crate::width::str_width(note) as u16 + 22 {
                buf.put(nx, y, note, theme::dim(), w - nx);
            }
        }
        // The daemon's status: one shape at the right end, no words, so it
        // reads without colour too: ● running (green), ✕ stopped (red),
        // ↑ a newer birdd on disk (amber), ○ connecting (dim).
        let color = daemon_color(self.agents.loaded, self.agents.up, self.outdated);
        let dot = daemon_glyph(self.agents.loaded, self.agents.up, self.outdated, self.opts.ascii).to_string();
        if self.w > x + 3 {
            buf.put(self.w - 2, y, &dot, Style::new(color, theme::SURFACE), 1);
        }
    }

    fn draw_body(&mut self, buf: &mut Buffer, body: Rect) -> Option<(u16, u16)> {
        let ascii = self.opts.ascii;
        match self.tab {
            Tab::Agents => {
                let (l, r) = agents::Agents::layout(body);
                self.agents.draw_list(buf, l, ascii);
                self.draw_preview(buf, r);
                None
            }
            Tab::Commands => self.commands.draw(buf, body, ascii),
            Tab::Config => {
                let rows = settings::rows(&self.settings, &self.harnesses);
                if matches!(rows.get(self.config.sel).map(|r| &r.kind), Some(settings::RowKind::Header) | None) {
                    self.config.sel = settings::Settings::first_row(&rows);
                }
                self.config.draw(buf, body, &rows, self.settings["enabled"] == true || self.settings.is_null(), ascii);
                None
            }
            Tab::Inbox => {
                let r = if self.panel.is_some() { agents::Agents::layout(body).1 } else { body };
                self.inbox.draw(buf, r, ascii);
                None
            }
        }
    }

    /// The left pane of the current tab: where the keys panel docks.
    fn left_rect(&self, body: Rect) -> Rect {
        match self.tab {
            Tab::Agents | Tab::Inbox => agents::Agents::layout(body).0,
            Tab::Commands => cmds::Commands::layout(body).0,
            Tab::Config => settings::Settings::layout(body).0,
        }
    }

    fn draw_preview(&self, buf: &mut Buffer, r: Rect) {
        let focused = self.agents.focus_preview;
        let Some(p) = self.agents.selected() else {
            ui::draw_box(buf, r, "PREVIEW", focused, self.opts.ascii);
            return;
        };
        let st = agents::state_of(p);
        // As a split pane: amber while the agent waits, teal when focused;
        // the title is the state's shape and the name.
        let color = if st == theme::State::Waiting {
            theme::WAITING
        } else if focused {
            theme::FOCUS
        } else {
            theme::BORDER
        };
        ui::draw_border(buf, r, color, self.opts.ascii);
        if r.w > 8 {
            let name_style = if focused { theme::base().bold() } else { theme::text2() };
            let mut x = r.x + 2;
            x += buf.put(x, r.y, " ", theme::base(), 1);
            x += buf.put(x, r.y, &st.glyph(self.opts.ascii).to_string(), Style::new(st.color(), theme::SURFACE), 1);
            x += buf.put(x, r.y, " ", theme::base(), 1);
            let room = r.right().saturating_sub(x + 3);
            x += buf.put(x, r.y, &ui::clip(agents::name_of(p), room as usize), name_style, room);
            buf.put(x, r.y, " ", theme::base(), 1);
        }
        let inner = Rect::new(r.x + 1, r.y + 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
        let id = p["id"].as_str().unwrap_or("");
        match &self.preview {
            Some(pv) if pv.id == id => {
                if let Some(err) = &pv.error {
                    buf.put(inner.x + 1, inner.y, &ui::clip(err, inner.w as usize - 2), theme::dim(), inner.w - 1);
                } else if pv.exited && pv.frozen.is_none() {
                    let code = p["exit_code"].as_i64().map(|c| format!("exited {c}")).unwrap_or_else(|| "exited".into());
                    buf.put(inner.x + 1, inner.y, &format!("{code} · r resume · R restart"), theme::dim(), inner.w - 1);
                } else {
                    pv.draw(buf, inner, self.opts.ascii);
                }
            }
            _ => {
                buf.put(inner.x + 1, inner.y, "…", theme::dim(), 1);
            }
        }
    }

    /// The bottom bar stays minimal: `? keys` (the keys panel has the rest),
    /// except while a search field or a command is live.
    fn footer_items(&self) -> Vec<(&'static str, &'static str)> {
        if self.panel.is_some() {
            return vec![("Enter", "run"), ("?", "close")];
        }
        match self.tab {
            Tab::Agents if self.agents.typing() => self.agents.footer(),
            Tab::Commands if self.commands.typing() || self.commands.running.is_some() => self.commands.footer(),
            _ => vec![("?", "keys")],
        }
    }

    fn draw_footer(&self, buf: &mut Buffer) {
        let y = self.h - 1;
        if let Some(t) = &self.toast {
            buf.fill(Rect::new(0, y, self.w, 1), theme::bar());
            let style = if t.error { Style::new(theme::ERROR, theme::BAR).bold() } else { theme::bar() };
            buf.put(1, y, &ui::clip(&t.text, self.w as usize - 2), style, self.w - 2);
            return;
        }
        ui::footer(buf, y, &self.footer_items(), &[("q", "quit")]);
    }

    /// Milliseconds until something on screen changes by itself.
    fn next_tick(&self) -> i32 {
        if self.commands.running.is_some() || (self.opts.motion && self.agents.panes.iter().any(|p| agents::state_of(p) == theme::State::Working)) {
            return 1000;
        }
        match &self.toast {
            Some(t) => t.until.saturating_duration_since(Instant::now()).as_millis().min(60_000) as i32 + 1,
            None => 60_000,
        }
    }

    /// Time passed: expire the toast. True when that changed the screen.
    fn tick(&mut self) -> bool {
        if self.opts.motion {
            let odd = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() % 2 == 1).unwrap_or(false);
            if odd != self.agents.pulse {
                self.agents.pulse = odd;
                return true;
            }
        } else if self.agents.pulse {
            self.agents.pulse = false;
            return true;
        }
        if self.commands.running.is_some() && self.tab == Tab::Commands {
            return true;
        }
        if self.toast.as_ref().is_some_and(|t| Instant::now() >= t.until) {
            self.toast = None;
            return true;
        }
        false
    }
}

/// Run the app on this terminal until the person quits. Returns the exit code.
pub fn run_main() -> i32 {
    if !term::interactive() {
        eprintln!("birdd: the app needs a terminal on stdin and stdout (birdd --daemon starts the daemon)");
        return 2;
    }
    let wake = match term::setup() {
        Ok(fd) => fd,
        Err(err) => {
            eprintln!("birdd: {err}");
            return 1;
        }
    };
    let (w, h) = term::size();
    let mut app = App::new(w, h);
    app.color = ColorMode::detect();
    let settings = crate::config::settings_json();
    app.opts.mouse = settings.pointer("/tui/mouse") == Some(&Value::Bool(true));
    if let Err(err) = term::enter(app.opts.mouse) {
        eprintln!("birdd: could not set up the terminal: {err}");
        return 1;
    }
    let rx = app.connect();
    let code = event_loop(&mut app, wake, &rx);
    term::leave();
    code
}

fn event_loop(app: &mut App, wake: i32, rx: &Receiver<data::Msg>) -> i32 {
    let mut dec = Decoder::default();
    let mut renderer = Renderer::new(ColorMode::detect());
    let mut cursor_was = None;
    let mut dirty = true;
    let mut key_dirty = true;
    let mut last_frame = Instant::now() - Duration::from_secs(1);
    let mut frame_wait: Option<i32>;
    let mut buf = vec![0u8; 16 * 1024];
    let mut restored = false;
    loop {
        if term::QUIT.load(std::sync::atomic::Ordering::SeqCst) || app.quit {
            return 0;
        }
        // The real size, every pass: a SIGWINCH the attach screen consumed,
        // or one that never came, must not leave the app drawn at an old
        // size in the corner.
        let winch = term::WINCH.swap(false, std::sync::atomic::Ordering::SeqCst);
        if app.refit(term::size()) || winch {
            renderer.invalidate();
            cursor_was = None;
            dirty = true;
        }
        while let Ok(msg) = rx.try_recv() {
            app.on_msg(msg);
            dirty = true;
        }
        // The split view that was open at the last quit comes back.
        if !restored && app.agents.loaded {
            restored = true;
            if let Some((layout, true)) = split::load() {
                if app.agents.up && layout.leaves().iter().any(|n| app.agents.panes.iter().any(|p| agents::name_of(p) == n)) {
                    app.split_want = Some((String::new(), false));
                }
            }
        }
        if let Some((name, menu)) = app.split_want.take() {
            run_split(app, rx, wake, name, menu);
            term::WINCH.store(false, std::sync::atomic::Ordering::SeqCst);
            app.refit(term::size());
            renderer.invalidate();
            cursor_was = None;
            dirty = true;
            continue;
        }
        if let Some((name, observe)) = app.attach.take() {
            run_attach(app, name, observe, wake);
            // Back from the attach: whatever size the window has now, a full
            // clear and redraw.
            term::WINCH.store(false, std::sync::atomic::Ordering::SeqCst);
            app.refit(term::size());
            renderer.invalidate();
            cursor_was = None;
            dirty = true;
            continue;
        }
        if app.open_preview() {
            dirty = true;
        }
        app.fit_preview();
        // At most 30 frames a second: a burst of agent output is one frame.
        let since_frame = last_frame.elapsed();
        if dirty && since_frame < Duration::from_millis(33) && !key_dirty {
            frame_wait = Some((Duration::from_millis(33) - since_frame).as_millis() as i32 + 1);
        } else {
            frame_wait = None;
        }
        if dirty && frame_wait.is_none() {
            let (frame, cursor) = app.draw();
            let bytes = renderer.frame(&frame, cursor, &mut cursor_was);
            if !bytes.is_empty() && term::write_all(&bytes).is_err() {
                return 1;
            }
            dirty = false;
            key_dirty = false;
            last_frame = Instant::now();
        }
        // At most a second idle, so a resize without a SIGWINCH is caught.
        let mut timeout = if dec.pending() { 25 } else { app.next_tick().min(1000) };
        if let Some(w) = frame_wait {
            timeout = timeout.min(w);
        }
        if let Some((_, since)) = &app.preview_want {
            timeout = timeout.min(150i32.saturating_sub(since.elapsed().as_millis() as i32).max(1));
        }
        let pfd = app.preview.as_ref().and_then(|p| p.fd()).unwrap_or(-1);
        let mut fds = [
            libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: pfd, events: libc::POLLIN, revents: 0 },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return 1;
        }
        if rc == 0 {
            if dec.pending() {
                if let Some(key) = dec.flush() {
                    dirty |= handle_key(app, key, &mut renderer, &mut cursor_was);
                }
            }
            dirty |= app.tick();
            continue;
        }
        if fds[1].revents != 0 {
            term::drain(wake);
        }
        if pfd >= 0 && fds[2].revents != 0 {
            if let Some(p) = app.preview.as_mut() {
                if !p.pump() {
                    app.poke();
                }
            }
            if app.tab == Tab::Agents {
                dirty = true;
            }
        }
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 && fds[0].revents & libc::POLLIN == 0 {
            return 0;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            match term::read_stdin(&mut buf) {
                Ok(0) => return 0,
                Ok(n) => {
                    dec.push(&buf[..n]);
                    while let Some(key) = dec.next() {
                        if handle_key(app, key, &mut renderer, &mut cursor_was) {
                            dirty = true;
                            key_dirty = true;
                        }
                    }
                }
                Err(err) if err.raw_os_error() == Some(libc::EINTR) || err.raw_os_error() == Some(libc::EAGAIN) => {}
                Err(_) => return 1,
            }
        }
        dirty |= app.tick();
    }
}

/// Attach until detach; follow Ctrl-] n / p to the neighbors.
fn run_attach(app: &mut App, mut name: String, observe: bool, wake: i32) {
    let Some(rt) = app.rt.clone() else {
        app.toast("not connected", true);
        return;
    };
    // The preview's observe connection is not needed meanwhile.
    app.preview = None;
    loop {
        let result = if app.opts.rendered {
            attach::rendered(&rt, &name, observe, app.opts.leader, wake, ColorMode::detect(), app.opts.ascii)
        } else {
            attach::passthrough(&rt, &name, observe, app.opts.leader, wake)
        };
        match result {
            Ok(attach::End::Switch(d)) => {
                term::reenter();
                match app.agents.neighbor(&name, d) {
                    Some(next) if next != name => name = next,
                    _ => break,
                }
            }
            Ok(attach::End::Detached) => {
                term::reenter();
                break;
            }
            Ok(attach::End::Ended) => {
                term::reenter();
                app.toast(format!("{name}: the attach ended (the agent exited, or Bird was disabled)"), false);
                break;
            }
            Ok(attach::End::Quit) => {
                term::reenter();
                app.quit = true;
                break;
            }
            Ok(attach::End::Split) => {
                term::reenter();
                app.split_want = Some((name.clone(), true));
                break;
            }
            Err(e) => {
                let busy = e.starts_with("attach_busy");
                let msg = if busy {
                    format!("{name} already has a writable attach (Neovim or another bird attach); o observes")
                } else {
                    format!("attach {name}: {e}")
                };
                app.toast(msg, true);
                break;
            }
        }
    }
    // The window may have changed meanwhile: reopen the preview at its size.
    app.refit(term::size());
    app.poke();
    app.sync_preview();
}

/// The split view: on `name` (its saved layout when that holds it, else
/// one pane), or the saved layout when `name` is empty.
fn run_split(app: &mut App, rx: &Receiver<data::Msg>, wake: i32, name: String, menu: bool) {
    app.preview = None;
    let saved = split::load().map(|(l, _)| l);
    let layout = if name.is_empty() {
        match saved {
            Some(l) => l,
            None => return,
        }
    } else {
        match saved {
            Some(mut l) if l.leaves().contains(&name) => {
                l.focus = name;
                l
            }
            _ => split::Layout::single(&name),
        }
    };
    if let split::End::Quit = split::run(app, rx, wake, layout, menu) {
        app.quit = true;
    }
    term::reenter();
    app.poke();
    app.sync_preview();
}

fn handle_key(app: &mut App, key: Key, renderer: &mut Renderer, cursor_was: &mut Option<(u16, u16)>) -> bool {
    match key {
        Key::Ctrl('l') => {
            renderer.invalidate();
            *cursor_was = None;
            true
        }
        Key::Ctrl('z') => {
            term::suspend(app.opts.mouse);
            app.refit(term::size());
            renderer.invalidate();
            *cursor_was = None;
            true
        }
        key => app.key(key),
    }
}

/// The tab bar's daemon status shape.
pub fn daemon_glyph(loaded: bool, up: bool, outdated: bool, ascii: bool) -> char {
    match (!loaded, !up, outdated, ascii) {
        (true, _, _, false) => '○',
        (true, _, _, true) => 'o',
        (_, true, _, false) => '✕',
        (_, true, _, true) => 'x',
        (_, _, true, false) => '↑',
        (_, _, true, true) => '^',
        (_, _, _, false) => '●',
        (_, _, _, true) => '*',
    }
}

/// The tab bar's daemon dot colour.
pub fn daemon_color(loaded: bool, up: bool, outdated: bool) -> render::Color {
    if !loaded {
        theme::DIM
    } else if !up {
        theme::ERROR
    } else if outdated {
        theme::WAITING
    } else {
        theme::DONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_status_is_a_dot_green_running_red_stopped() {
        assert_eq!(daemon_color(true, true, false), theme::DONE);
        assert_eq!(daemon_color(true, false, false), theme::ERROR);
        assert_eq!(daemon_color(true, true, true), theme::WAITING);
        assert_eq!(daemon_color(false, false, false), theme::DIM);
        // A shape per state, so it reads without colour.
        assert_eq!(daemon_glyph(true, true, false, false), '●');
        assert_eq!(daemon_glyph(true, false, false, false), '✕');
        assert_eq!(daemon_glyph(true, true, true, false), '↑');
        assert_eq!(daemon_glyph(false, false, false, false), '○');
        assert_eq!(
            [daemon_glyph(true, true, false, true), daemon_glyph(true, false, false, true), daemon_glyph(true, true, true, true), daemon_glyph(false, false, false, true)],
            ['*', 'x', '^', 'o']
        );
    }

    #[test]
    fn tab_cycles_and_jumps() {
        let mut app = App::new(100, 30);
        assert_eq!(app.tab, Tab::Agents);
        app.key(Key::Tab);
        assert_eq!(app.tab, Tab::Commands, "inbox hidden while off");
        app.key(Key::BackTab);
        app.key(Key::BackTab);
        assert_eq!(app.tab, Tab::Config);
        app.inbox_on = true;
        app.key(Key::Char('2'));
        assert_eq!(app.tab, Tab::Inbox);
        app.key(Key::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn focused_tab_is_a_tight_teal_box_and_layout_fits_every_size() {
        for (w, h) in [(60, 16), (80, 24), (120, 40), (240, 70)] {
            let mut app = App::new(w, h);
            let (buf, _) = app.draw();
            assert_eq!(buf.w, w);
            let row = buf.row_text(1);
            // The active tab: its word right between the box's sides (0 spaces).
            assert!(row.contains("birdd") && row.contains("│Agents│"), "{row}");
            let x = row.find("│Agents").map(|b| row[..b].chars().count()).unwrap() as u16;
            let ch = |x: u16, y: u16| buf.get(x, y).unwrap().ch;
            assert_eq!((ch(x, 0), ch(x, 1), ch(x, 2)), ('╭', '│', '╰'), "{row}");
            assert_eq!((ch(x + 7, 0), ch(x + 7, 1), ch(x + 7, 2)), ('╮', '│', '╯'), "{row}");
            for (bx, by) in [(x, 0), (x + 3, 0), (x, 1), (x + 7, 2)] {
                assert_eq!(buf.get(bx, by).unwrap().style.fg, theme::FOCUS, "teal box");
            }
            assert!(buf.get(x + 1, 1).unwrap().style.bold, "the active word is bold");
            // No fill or highlight anywhere in the tab bar.
            for y in 0..TOP {
                for c in 0..w {
                    assert_eq!(buf.get(c, y).unwrap().style.bg, theme::SURFACE, "no fill at {c},{y}");
                }
            }
            // Other tabs are plain; the body starts under the box.
            assert!(row.contains("Commands") && !row.contains("│Commands"), "{row}");
            assert!(buf.row_text(TOP).starts_with("╭─ AGENTS"), "{}", buf.row_text(TOP));
            assert!(buf.row_text(h - 1).contains("quit"));
        }
        let mut app = App::new(50, 10);
        let (buf, _) = app.draw();
        assert!(buf.row_text(5).contains("window too small"));
    }

    #[test]
    fn keys_panel_docks_left_runs_and_closes() {
        let mut app = App::new(100, 30);
        let (buf, _) = app.draw();
        assert!(!buf.row_text(29).contains("attach"), "footer is minimal: {}", buf.row_text(29));
        assert!(buf.row_text(29).contains("? keys"));
        app.key(Key::Char('?'));
        assert!(app.panel.is_some());
        let (buf, _) = app.draw();
        assert!(buf.row_text(TOP).starts_with("╭─ KEYS"), "{}", buf.row_text(TOP));
        assert!(buf.row_text(TOP).contains("PREVIEW"), "the right pane stays: {}", buf.row_text(TOP));
        app.key(Key::Char('?'));
        assert!(app.panel.is_none());
        // Enter runs the selected action: Tab moves to the next tab.
        app.key(Key::Char('?'));
        for c in "next tab".chars() {
            app.key(Key::Char(c));
        }
        app.key(Key::Enter);
        assert!(app.panel.is_none());
        assert_eq!(app.tab, Tab::Commands);
    }

    #[test]
    fn refit_takes_the_new_size_and_the_full_layout_follows() {
        let mut app = App::new(70, 20);
        assert!(!app.refit((70, 20)));
        assert!(app.refit((140, 45)));
        let (buf, _) = app.draw();
        assert_eq!((buf.w, buf.h), (140, 45));
        assert!(buf.row_text(44).contains("quit"), "footer on the new last row");
        assert_eq!(app.preview_size(), (94, 39));
    }

    #[test]
    fn mouse_clicks_tabs_and_rows() {
        let mut app = App::new(100, 30);
        app.agents.set(
            Some(vec![
                serde_json::json!({"name": "a", "id": "1", "lifecycle": "running", "activity": "idle"}),
                serde_json::json!({"name": "b", "id": "2", "lifecycle": "running", "activity": "idle"}),
            ]),
            vec![],
        );
        app.draw();
        let row = app.agents.hit.get().0.y + 1;
        app.key(Key::Mouse(input::Mouse { kind: input::MouseKind::Press(0), x: 5, y: row }));
        assert_eq!(app.agents.sel_id.as_deref(), Some("2"));
        let (buf, _) = app.draw();
        let top = buf.row_text(1);
        let x = top.find("Commands").map(|b| top[..b].chars().count()).unwrap() as u16;
        app.key(Key::Mouse(input::Mouse { kind: input::MouseKind::Press(0), x, y: 1 }));
        assert_eq!(app.tab, Tab::Commands);
        app.draw();
        app.key(Key::Mouse(input::Mouse { kind: input::MouseKind::ScrollDown, x: 5, y: 5 }));
        assert_eq!(app.commands.sel, 3);
    }

    #[test]
    fn no_color_and_ascii_keep_focus_readable() {
        let mut app = App::new(100, 30);
        app.color = ColorMode::None;
        let (buf, _) = app.draw();
        // Without colour the active tab still reads: a box around a bold word.
        let row = buf.row_text(1);
        let x = row.find("│Agents").map(|b| row[..b].chars().count()).unwrap() as u16;
        assert_eq!(buf.get(x, 0).unwrap().ch, '╭');
        assert!(buf.get(x + 1, 1).unwrap().style.bold);
        let mut app = App::new(100, 30);
        app.opts.ascii = true;
        let (buf, _) = app.draw();
        assert!(buf.row_text(1).contains("|Agents|") && buf.row_text(0).contains("+------+"), "{}\n{}", buf.row_text(0), buf.row_text(1));
        // No box drawing, blocks, geometric shapes, or dingbats.
        let odd: String = buf.cells.iter().map(|c| c.ch).filter(|c| matches!(*c as u32, 0x2500..=0x25FF | 0x2700..=0x27BF)).collect();
        assert!(odd.is_empty(), "ASCII mode draws no glyphs: {odd}");
    }

    /// The preview, as a split pane: the state's shape and the name in the
    /// border; amber while the agent waits (focused or not).
    #[test]
    fn preview_title_is_shape_and_name_and_amber_while_waiting() {
        for (activity, focused) in [("blocked", false), ("blocked", true), ("idle", true), ("idle", false)] {
            let mut app = App::new(120, 30);
            app.agents.set(Some(vec![serde_json::json!({"name": "claude-docs", "id": "1", "lifecycle": "running", "activity": activity, "cwd": "/tmp"})]), vec![]);
            app.agents.focus_preview = focused;
            let (buf, _) = app.draw();
            let (_, r) = agents::Agents::layout(Rect::new(0, TOP, 120, 30 - TOP - 1));
            let row = buf.row_text(r.y);
            let glyph = if activity == "blocked" { '◆' } else { '○' };
            assert!(row.contains(&format!("─ {glyph} claude-docs ─")), "{row}");
            assert!(!row.contains("/tmp") && !row.contains("waiting") && !row.contains("idle ·"), "shape and name only: {row}");
            let want = match (activity, focused) {
                ("blocked", _) => theme::WAITING,
                (_, true) => theme::FOCUS,
                _ => theme::BORDER,
            };
            for (x, y) in [(r.x, r.y), (r.right() - 1, r.y + 3), (r.x + 5, r.bottom() - 1)] {
                assert_eq!(buf.get(x, y).unwrap().style.fg, want, "{activity} focused={focused}");
            }
        }
    }

    /// `w` is in the Agents keys panel; the state-labels switch is on Config.
    #[test]
    fn w_is_listed_and_the_labels_switch_is_on_config() {
        assert!(keys::entries(Tab::Agents).iter().any(|e| e.keys == "w" && e.about.contains("next waiting")));
        let s = serde_json::json!({"enabled": true, "tui": {"labels": "shapes"}});
        let rows = settings::rows(&s, &[]);
        let row = rows.iter().find(|r| r.label.contains("state labels")).expect("the switch");
        match &row.kind {
            settings::RowKind::Toggle { on, argv_on, argv_off, .. } => {
                assert!(!on, "shapes: the words switch is off");
                assert_eq!(argv_on.join(" "), "config tui.labels words");
                assert_eq!(argv_off.join(" "), "config tui.labels shapes");
            }
            _ => panic!("a toggle"),
        }
    }
}
