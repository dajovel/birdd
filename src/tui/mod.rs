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
/// The first row of the views: no header (birdd sits in the top border).
pub const TOP: u16 = 0;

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
    /// The row birdd was drawn on (the left box's top border; below a
    /// banner, such as Config's "Bird is off").
    pub lead_y: std::cell::Cell<u16>,
    pub color: ColorMode,
    /// Focus is on the `birdd` header (Tab moves it there and back).
    pub header: bool,
    /// The `birdd` menu is open, with this row selected.
    pub menu: Option<usize>,
    /// Where each menu row was drawn, for mouse clicks.
    pub menu_hits: std::cell::RefCell<Vec<(Rect, Tab)>>,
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
            lead_y: Default::default(),
            color: ColorMode::True,
            header: false,
            menu: None,
            menu_hits: Default::default(),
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
        if self.menu.is_some() && scroll == 0 {
            let hit = self.menu_hits.borrow().iter().find(|(r, _)| r.contains(m.x, m.y)).map(|h| h.1);
            match hit {
                Some(tab) => self.open_view(tab),
                None => self.menu = None,
            }
            return true;
        }
        if m.y == self.lead_y.get() && scroll == 0 {
            // A click on `birdd` (in the top border) opens its menu.
            let hit = self.tab_hits.borrow().iter().any(|(a, b, _)| m.x >= *a && m.x < *b);
            if hit {
                self.header = true;
                self.menu = Some(0);
                return true;
            }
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
        let (_, r) = agents::Agents::layout(self.body());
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
                    leader: t["leader"].as_str().and_then(|l| crate::config::parse_leader(l).ok()).map_or(0x1d, |(_, b)| b),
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
                    // The panel lists the view's actions: run the key there,
                    // not on the birdd header that opened the panel.
                    self.panel = None;
                    self.header = false;
                    self.menu = None;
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
        if self.menu.is_some() {
            return self.menu_key(key);
        }
        if self.header {
            return self.header_key(key);
        }
        if self.tab_typing() {
            return self.tab_key(key);
        }
        match key {
            // Tab moves focus to the `birdd` header (and back from there).
            Key::Tab | Key::BackTab => {
                self.header = true;
                self.agents.focus_preview = false;
            }
            // Commands, Config, and Inbox: Esc goes back to the agents.
            Key::Esc if self.tab != Tab::Agents => {
                self.tab = Tab::Agents;
                self.sync_preview();
            }
            Key::Char('?') => self.panel = Some(keys::Panel::new(self.tab).leader(self.opts.leader)),
            // Ctrl-C stops a running command on Commands; elsewhere it quits.
            Key::Ctrl('c') if self.stops_command() => return self.tab_key(key),
            Key::Char('q') | Key::Ctrl('c') => self.quit = true,
            key => return self.tab_key(key),
        }
        true
    }

    /// Ctrl-C goes to the Commands view: a command runs there.
    fn stops_command(&self) -> bool {
        self.tab == Tab::Commands && self.commands.running.is_some()
    }

    /// The views the `birdd` menu opens, in order: Commands, Config, and
    /// Inbox while the inbox is on.
    pub fn menu_items(&self) -> Vec<Tab> {
        let mut out = vec![Tab::Commands, Tab::Config];
        if self.inbox_on {
            out.push(Tab::Inbox);
        }
        out
    }

    /// Show a view and give it the focus (the menu closes).
    fn open_view(&mut self, tab: Tab) {
        self.tab = tab;
        self.menu = None;
        self.header = false;
        if tab == Tab::Agents {
            self.sync_preview();
        }
    }

    /// Keys while `birdd` has the focus and its menu is closed.
    fn header_key(&mut self, key: Key) -> bool {
        match key {
            Key::Tab | Key::BackTab | Key::Esc => self.header = false,
            Key::Enter | Key::Down | Key::Char(' ') | Key::Char('j') => self.menu = Some(0),
            Key::Char('?') => self.panel = Some(keys::Panel::new(self.tab).leader(self.opts.leader)),
            Key::Ctrl('c') if self.stops_command() => return self.tab_key(key),
            Key::Char('q') | Key::Ctrl('c') => self.quit = true,
            _ => return false,
        }
        true
    }

    /// Keys while the `birdd` menu is open: ↑↓ choose, Enter opens, Esc
    /// closes, and c, g, i jump to Commands, Config, Inbox.
    fn menu_key(&mut self, key: Key) -> bool {
        let items = self.menu_items();
        let sel = self.menu.unwrap_or(0).min(items.len() - 1);
        match key {
            Key::Up | Key::Char('k') => self.menu = Some(sel.saturating_sub(1)),
            Key::Down | Key::Char('j') => self.menu = Some((sel + 1).min(items.len() - 1)),
            Key::Enter => self.open_view(items[sel]),
            Key::Esc => self.menu = None,
            Key::Tab | Key::BackTab => {
                self.menu = None;
                self.header = false;
            }
            Key::Char(c @ ('c' | 'g' | 'i')) => {
                let want = match c {
                    'c' => Tab::Commands,
                    'g' => Tab::Config,
                    _ => Tab::Inbox,
                };
                if !items.contains(&want) {
                    return false;
                }
                self.open_view(want);
            }
            Key::Ctrl('c') if self.stops_command() => {
                self.menu = None;
                self.header = false;
                return self.tab_key(key);
            }
            Key::Ctrl('c') | Key::Char('q') => self.quit = true,
            _ => return false,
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
        let body = self.body();
        let mut cursor = self.draw_body(&mut buf, body);
        if let Some(p) = &self.panel {
            p.draw(&mut buf, self.left_rect(body), self.opts.ascii);
            cursor = None;
        }
        // No header and no footer: birdd and the daemon dot lead the top
        // border of the left box; the hints end the bottom border.
        self.draw_lead(&mut buf);
        self.draw_hints(&mut buf);
        if let Some(sel) = self.menu {
            self.draw_menu(&mut buf, sel);
            cursor = None;
        }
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

    /// The views fill the screen: no header row, no footer row.
    pub fn body(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    /// The daemon's status shape and colour (after birdd in the top border).
    pub fn daemon_dot(&self, ascii: bool) -> (String, render::Color) {
        let color = daemon_color(self.agents.loaded, self.agents.up, self.outdated);
        (daemon_glyph(self.agents.loaded, self.agents.up, self.outdated, ascii).to_string(), color)
    }

    /// `birdd` and the daemon status lead the top border of the left box
    /// (`╭─ birdd ● ─ AGENTS ───╮`), as in the split view; the box's own
    /// title moves right to make room. `birdd` is teal bold, or a tight teal
    /// block while it has the focus (Enter opens its menu under it).
    fn draw_lead(&self, buf: &mut Buffer) {
        let ascii = self.opts.ascii;
        let w = buf.w;
        let l = theme::lines(ascii);
        // The left box's top border: the first row with its corner (a view
        // may put a banner above it), and its top-right corner there.
        let Some(y) = (0..buf.h).find(|&y| buf.get(0, y).is_some_and(|c| c.ch == l.tl)) else { return };
        let Some(right) = (1..w).find(|&x| buf.get(x, y).is_some_and(|c| c.ch == l.tr)) else { return };
        self.lead_y.set(y);
        let (dot, color) = self.daemon_dot(ascii);
        let word = if self.header { theme::focus_block() } else { Style::new(theme::FOCUS, theme::SURFACE).bold() };
        let segs = [(" ".to_string(), theme::base()), ("birdd".to_string(), word), (" ".to_string(), theme::base()), (dot, Style::new(color, theme::SURFACE)), (" ".to_string(), theme::base())];
        let lead_w: u16 = segs.iter().map(|(t, _)| crate::width::str_width(t) as u16).sum();
        let x0 = 2u16;
        if right < x0 + lead_w + 2 {
            return;
        }
        let edge = buf.get(1, y).map(|c| c.style).unwrap_or_else(theme::base);
        // Move the box's title right by the lead and one border cell.
        let shift = lead_w + 1;
        let row: Vec<_> = (x0..right).map(|x| buf.cells[y as usize * w as usize + x as usize]).collect();
        for x in (x0 + shift..right).rev() {
            buf.cells[y as usize * w as usize + x as usize] = row[(x - shift - x0) as usize];
        }
        let mut x = x0;
        for (t, st) in &segs {
            x += buf.put(x, y, t, *st, right - x);
        }
        buf.set(x, y, l.h, edge);
        let mut hits = self.tab_hits.borrow_mut();
        hits.clear();
        hits.push((x0 + 1, x0 + 6, Tab::Agents));
    }

    /// The hints (or a toast) at the right end of the bottom border: the
    /// right box's (the preview's on Agents). A long one runs left along
    /// the bottom row so it reads whole.
    fn draw_hints(&self, buf: &mut Buffer) {
        let (w, y) = (buf.w, buf.h - 1);
        let end = w.saturating_sub(2);
        let room = end.saturating_sub(2);
        let segs: Vec<(String, Style)> = if let Some(t) = &self.toast {
            let st = if t.error { Style::new(theme::ERROR, theme::SURFACE).bold() } else { theme::base() };
            vec![(format!(" {} ", t.text), st)]
        } else {
            let mut items = self.footer_items();
            items.push(("q", "quit"));
            let mut out = Vec::new();
            for (i, (k, v)) in items.iter().enumerate() {
                let lead = if i == 0 { " " } else { "  " };
                out.push((format!("{lead}{k}"), theme::base().bold()));
                out.push((format!(" {v}"), theme::dim()));
            }
            out.push((" ".to_string(), theme::base()));
            out
        };
        let width: u16 = segs.iter().map(|(t, _)| crate::width::str_width(t) as u16).sum();
        let tw = width.min(room);
        let mut x = end - tw;
        for (t, st) in &segs {
            if x >= end {
                break;
            }
            let t = ui::clip(t, (end - x) as usize);
            x += buf.put(x, y, &t, *st, end - x);
        }
    }

    /// The `birdd` menu: a rounded box dropped under the header, over the
    /// view, one row per view with its jump key; Inbox has its unread count.
    fn draw_menu(&self, buf: &mut Buffer, sel: usize) {
        let items = self.menu_items();
        let ascii = self.opts.ascii;
        // Under birdd, which sits in the top border.
        let r = Rect::new(1, self.lead_y.get() + 1, 20.min(self.w.saturating_sub(2)), items.len() as u16 + 2);
        buf.fill(r, theme::base());
        ui::draw_border(buf, r, theme::FOCUS, ascii);
        let mut hits = self.menu_hits.borrow_mut();
        hits.clear();
        let iw = r.w - 2;
        for (i, tab) in items.iter().enumerate() {
            let y = r.y + 1 + i as u16;
            let chosen = i == sel.min(items.len() - 1);
            let style = if chosen { theme::base().bold() } else { theme::text2() };
            buf.put(r.x + 2, y, tab.label(), style, iw - 1);
            if *tab == Tab::Inbox && self.inbox.unread() > 0 {
                let badge = format!("{}{}", theme::State::Waiting.glyph(ascii), self.inbox.unread());
                buf.put(r.x + 8, y, &badge, Style::new(theme::WAITING, theme::SURFACE).bold(), iw.saturating_sub(9));
            }
            let key = match tab {
                Tab::Commands => "c",
                Tab::Config => "g",
                _ => "i",
            };
            buf.put(r.right() - 3, y, key, theme::dim(), 1);
            if chosen {
                ui::select_row(buf, r.x + 1, y, iw, true, ascii);
            }
            hits.push((Rect::new(r.x + 1, y, iw, 1), *tab));
        }
    }

    fn draw_body(&mut self, buf: &mut Buffer, body: Rect) -> Option<(u16, u16)> {
        let ascii = self.opts.ascii;
        match self.tab {
            Tab::Agents => {
                let (l, r) = agents::Agents::layout(body);
                self.agents.blur = self.header || self.menu.is_some();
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
        if self.menu.is_some() {
            let jump = if self.inbox_on { "c g i" } else { "c g" };
            return vec![("↑↓", "choose"), ("Enter", "open"), ("Esc", "close"), (jump, "jump")];
        }
        if self.header {
            let back = if self.tab == Tab::Agents { "agents" } else { "back" };
            return vec![("Enter", "menu"), ("Tab", back), ("?", "keys")];
        }
        match self.tab {
            Tab::Agents if self.agents.typing() => self.agents.footer(),
            Tab::Commands if self.commands.typing() || self.commands.running.is_some() => self.commands.footer(),
            Tab::Agents => vec![("Tab", "birdd menu"), ("?", "keys")],
            _ => vec![("Esc", "agents"), ("Tab", "birdd menu"), ("?", "keys")],
        }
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
    // When the decoder started holding a lone Escape (see the flush below).
    let mut esc_since: Option<Instant> = None;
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
        // A lone Escape is a key once nothing followed it for 25 ms, even
        // when other wake-ups (the data thread) keep poll from timing out.
        if dec.pending() && (rc == 0 || esc_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(25))) {
            esc_since = None;
            if let Some(key) = dec.flush() {
                dirty |= handle_key(app, key, &mut renderer, &mut cursor_was);
                key_dirty = true;
            }
        }
        if rc == 0 {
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
                    esc_since = dec.pending().then(Instant::now);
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

    fn waiting_app(w: u16, h: u16) -> App {
        let mut app = App::new(w, h);
        app.agents.up = true;
        app.agents.loaded = true;
        app.agents.set(
            Some(vec![
                serde_json::json!({"name": "q1", "id": "1", "lifecycle": "running", "activity": "blocked", "cwd": "/tmp"}),
                serde_json::json!({"name": "a2", "id": "2", "lifecycle": "running", "activity": "idle", "cwd": "/tmp"}),
            ]),
            vec![],
        );
        app
    }

    fn click(x: u16, y: u16) -> Key {
        Key::Mouse(input::Mouse { kind: input::MouseKind::Press(0), x, y })
    }

    /// Ctrl-C stops a command running on Commands (also with birdd or its
    /// menu focused) instead of quitting; elsewhere, and with nothing
    /// running, it quits as before.
    #[test]
    fn ctrl_c_stops_a_running_command_instead_of_quitting() {
        for how in ["view", "header", "menu"] {
            let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
            let mut app = App::new(100, 30);
            app.tab = Tab::Commands;
            app.commands.running = Some(("sleep 30".into(), Instant::now(), Some(child.id())));
            match how {
                "header" => app.header = true,
                "menu" => {
                    app.header = true;
                    app.menu = Some(0);
                }
                _ => {}
            }
            app.key(Key::Ctrl('c'));
            assert!(!app.quit, "{how}: Ctrl-C does not quit while a command runs");
            assert_eq!(app.tab, Tab::Commands, "{how}");
            assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("stopping")), "{how}");
            let end = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(st) = child.try_wait().unwrap() {
                    break Some(st);
                }
                if Instant::now() > end {
                    let _ = child.kill();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            assert!(status.is_some_and(|s| !s.success()), "{how}: the command was stopped");
        }
        // Nothing running on Commands: quits, as before.
        let mut app = App::new(100, 30);
        app.tab = Tab::Commands;
        app.key(Key::Ctrl('c'));
        assert!(app.quit);
        // On the agents: quits, as before.
        let mut app = App::new(100, 30);
        app.key(Key::Ctrl('c'));
        assert!(app.quit);
    }

    /// An action picked in the ? panel runs in the view even when the
    /// panel was opened from the birdd header.
    #[test]
    fn panel_actions_run_in_the_view_when_opened_from_birdd() {
        let mut app = waiting_app(100, 30);
        app.key(Key::Tab);
        assert!(app.header);
        app.key(Key::Char('?'));
        assert!(app.panel.is_some());
        for c in "filter by name".chars() {
            app.key(Key::Char(c));
        }
        app.key(Key::Enter);
        assert!(app.panel.is_none());
        assert!(!app.header && app.menu.is_none(), "the focus is back on the view");
        assert!(app.agents.typing(), "/ opened the agent filter");
        app.key(Key::Esc);
        // Commands, from birdd: / opens its search.
        app.tab = Tab::Commands;
        app.header = true;
        app.key(Key::Char('?'));
        for c in "search".chars() {
            app.key(Key::Char(c));
        }
        app.key(Key::Enter);
        assert!(!app.header && app.commands.typing(), "the Commands search opened");
        // The panel's Tab entry still moves focus to birdd.
        app.commands.search = None;
        app.key(Key::Char('?'));
        for c in "focus birdd".chars() {
            app.key(Key::Char(c));
        }
        app.key(Key::Enter);
        assert!(app.header, "Tab from the panel focuses birdd");
    }

    #[test]
    fn tab_moves_focus_between_birdd_and_the_agents_list() {
        let mut app = App::new(100, 30);
        let teal = |app: &mut App, x: u16, y: u16| app.draw().0.get(x, y).unwrap().style.fg == theme::FOCUS;
        assert!(!app.header && teal(&mut app, 0, TOP), "the list has the focus");
        app.key(Key::Tab);
        assert!(app.header);
        assert_eq!(app.tab, Tab::Agents, "Tab no longer switches views");
        assert!(!teal(&mut app, 0, TOP), "the list border goes grey");
        let (buf, _) = app.draw();
        // birdd in the top border, a tight teal block while focused.
        assert!(buf.row_text(0).starts_with("╭─ birdd ○ ─ AGENTS ─"), "{}", buf.row_text(0));
        for x in 3..8 {
            assert_eq!(buf.get(x, 0).unwrap().style, theme::focus_block(), "{x}");
        }
        assert_eq!(buf.get(2, 0).unwrap().style.bg, theme::SURFACE, "tight: no fill around it");
        assert_eq!(buf.get(8, 0).unwrap().style.bg, theme::SURFACE);
        assert!(buf.row_text(29).contains("Enter menu"), "{}", buf.row_text(29));
        app.key(Key::Tab);
        assert!(!app.header && teal(&mut app, 0, TOP));
        assert!(app.draw().0.row_text(29).contains("Tab birdd menu"));
        // From the preview too; Shift-Tab works the same; → still focuses the preview.
        app.key(Key::Right);
        assert!(app.agents.focus_preview);
        app.key(Key::BackTab);
        assert!(app.header && !app.agents.focus_preview);
        app.key(Key::BackTab);
        assert!(!app.header);
        // The 1-4 tab keys are gone.
        app.inbox_on = true;
        for c in ['1', '2', '3', '4'] {
            app.key(Key::Char(c));
            assert_eq!(app.tab, Tab::Agents, "{c}");
        }
        app.key(Key::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn birdd_menu_opens_chooses_and_closes() {
        let mut app = App::new(100, 30);
        app.key(Key::Tab);
        app.key(Key::Enter);
        assert_eq!(app.menu, Some(0));
        let (buf, _) = app.draw();
        // The menu drops right under birdd, which sits in the top border.
        assert!(buf.row_text(0).starts_with("╭─ birdd "), "{}", buf.row_text(0));
        let rows: Vec<String> = (1..6).map(|y| buf.row_text(y)).collect();
        let at = |r: &String| r.chars().nth(1);
        assert!(at(&rows[0]) == Some('╭') && rows[1].contains("│ Commands") && rows[2].contains("│ Config"), "{rows:?}");
        assert_eq!(at(&rows[3]), Some('╰'), "inbox hidden while off: {rows:?}");
        assert!(!rows.iter().any(|r| r.contains("Inbox")), "{rows:?}");
        assert_eq!(buf.get(3, 2).unwrap().style.bg, theme::SELECT, "Commands selected");
        assert_eq!(buf.get(1, 1).unwrap().style.fg, theme::FOCUS, "teal border");
        assert!(buf.row_text(29).contains("Esc close") && buf.row_text(29).contains("c g jump"), "{}", buf.row_text(29));
        // Esc closes the menu; birdd keeps the focus.
        app.key(Key::Esc);
        assert!(app.menu.is_none() && app.header && app.tab == Tab::Agents);
        // ↓ Enter opens Config; Esc goes back to the agents.
        app.key(Key::Enter);
        app.key(Key::Down);
        app.key(Key::Down);
        assert_eq!(app.menu, Some(1), "stops at the last row");
        app.key(Key::Enter);
        assert!(app.menu.is_none() && !app.header);
        assert_eq!(app.tab, Tab::Config);
        assert!(app.draw().0.row_text(29).contains("Esc agents"));
        app.key(Key::Esc);
        assert_eq!(app.tab, Tab::Agents);
        // From another view the menu opens there too.
        app.key(Key::Tab);
        app.key(Key::Enter);
        app.key(Key::Enter);
        assert_eq!(app.tab, Tab::Commands);
        app.key(Key::Esc);
        assert_eq!(app.tab, Tab::Agents);
    }

    #[test]
    fn c_g_i_jump_only_while_the_menu_is_open() {
        let mut app = App::new(100, 30);
        for c in ['c', 'g', 'i'] {
            app.key(Key::Char(c));
            assert_eq!(app.tab, Tab::Agents, "{c} on the list is not a jump");
        }
        app.key(Key::Tab);
        app.key(Key::Char('c'));
        assert_eq!(app.tab, Tab::Agents, "birdd focused, menu closed: no jump");
        for (c, want) in [('c', Tab::Commands), ('g', Tab::Config)] {
            app.tab = Tab::Agents;
            app.header = true;
            app.key(Key::Enter);
            app.key(Key::Char(c));
            assert_eq!(app.tab, want);
            assert!(app.menu.is_none() && !app.header);
        }
        // i: only while the inbox is on.
        app.tab = Tab::Agents;
        app.header = true;
        app.key(Key::Enter);
        assert!(!app.key(Key::Char('i')));
        assert_eq!((app.tab, app.menu), (Tab::Agents, Some(0)));
        app.key(Key::Esc);
        app.inbox_on = true;
        app.inbox.entries = vec![serde_json::json!({"seq": 1}), serde_json::json!({"seq": 2}), serde_json::json!({"seq": 3})];
        app.toast = None; // c on the list above said "no agent selected"
        app.key(Key::Enter);
        let (buf, _) = app.draw();
        let row = buf.row_text(4);
        assert!(row.contains("Inbox ◆3") && row.contains(" i"), "{row}");
        let x = row.find('◆').map(|b| row[..b].chars().count()).unwrap() as u16;
        assert_eq!(buf.get(x, 4).unwrap().style.fg, theme::WAITING, "amber unread badge");
        assert!(buf.row_text(29).contains("c g i jump"), "{}", buf.row_text(29));
        app.key(Key::Char('i'));
        assert_eq!(app.tab, Tab::Inbox);
        app.key(Key::Esc);
        assert_eq!(app.tab, Tab::Agents);
    }

    #[test]
    fn first_esc_cancels_a_search_or_form_the_next_goes_back() {
        let mut app = App::new(100, 30);
        app.key(Key::Tab);
        app.key(Key::Enter);
        app.key(Key::Char('c'));
        app.key(Key::Char('/'));
        app.key(Key::Char('s'));
        assert!(app.commands.typing());
        app.key(Key::Esc);
        assert!(!app.commands.typing());
        assert_eq!(app.tab, Tab::Commands, "the first Esc cancels the search");
        app.key(Key::Esc);
        assert_eq!(app.tab, Tab::Agents);
        // A form (dialog) closes first too.
        app.tab = Tab::Config;
        app.dialog = Some(Dialog::Confirm(dialog::Confirm::new("T", vec!["x".into()], vec!["status".into()], "ok", "t")));
        app.key(Key::Esc);
        assert!(app.dialog.is_none());
        assert_eq!(app.tab, Tab::Config);
        app.key(Key::Esc);
        assert_eq!(app.tab, Tab::Agents);
        // On the agents, Esc closes a filter and stays.
        app.key(Key::Char('/'));
        assert!(app.agents.typing());
        app.key(Key::Esc);
        assert_eq!(app.tab, Tab::Agents);
        assert!(!app.agents.typing());
    }

    /// No header row and no footer row: birdd and the daemon dot lead the
    /// top border of the left box (no waiting count, no tabs), the hints end
    /// the bottom border of the right box, and the boxes fill every row, on
    /// every view and size.
    #[test]
    fn birdd_and_hints_sit_in_the_borders_on_every_view() {
        for focused in [false, true] {
            let mut app = waiting_app(120, 40);
            assert_eq!(app.agents.waiting_count(), 1);
            app.header = focused;
            let (buf, _) = app.draw();
            let top = buf.row_text(0);
            assert!(top.starts_with("╭─ birdd ● ─ AGENTS ─"), "{top}");
            let left: String = top.chars().take_while(|c| *c != '╮').collect();
            assert!(!left.contains('◆') && !left.contains("Inbox") && !left.contains("Commands"), "no waiting count, no tabs: {top}");
            let b = buf.get(3, 0).unwrap().style;
            assert!(b.bold);
            assert_eq!(b == theme::focus_block(), focused, "teal word unfocused, a teal block when focused");
            assert_eq!(b.fg == theme::FOCUS, !focused);
            assert_eq!((buf.get(9, 0).unwrap().ch.to_string(), buf.get(9, 0).unwrap().style.fg), app.daemon_dot(false), "the daemon dot");
            let bottom = buf.row_text(39);
            assert!(bottom.starts_with("╰") && bottom.ends_with(" ? keys  q quit ─╯"), "{bottom}");
            // The hints sit in the right (preview) box's border.
            let (l, r) = agents::Agents::layout(app.body());
            let qx = bottom.find("Tab").map(|i| bottom[..i].chars().count()).unwrap() as u16;
            assert!(qx > r.x && qx > l.right(), "in the preview's border: {bottom}");
            assert_eq!((l.y, l.bottom(), r.y, r.bottom()), (0, 40, 0, 40), "the boxes fill every row");
            // The waiting box at the bottom of the list still says it.
            assert!((3..39).any(|y| buf.row_text(y).contains("waiting")));
        }
        // Commands, Config, Inbox: the same.
        for (tab, title) in [(Tab::Commands, "COMMANDS"), (Tab::Config, "SETTINGS"), (Tab::Inbox, "INBOX")] {
            let mut app = waiting_app(120, 40);
            app.tab = tab;
            let (buf, _) = app.draw();
            assert!(buf.row_text(0).starts_with(&format!("╭─ birdd ● ─ {title}")), "{}", buf.row_text(0));
            assert!(buf.row_text(39).ends_with("Esc agents  Tab birdd menu  ? keys  q quit ─╯"), "{}", buf.row_text(39));
        }
        // Narrow and wide windows; a toast takes the hints' place.
        for (w, h) in [(60, 16), (80, 24), (240, 70)] {
            let mut app = App::new(w, h);
            app.header = true;
            let (buf, _) = app.draw();
            assert_eq!(buf.w, w);
            assert!(buf.row_text(0).starts_with("╭─ birdd ○ ─ AGENTS"), "{}", buf.row_text(0));
            assert!(buf.row_text(h - 1).ends_with("q quit ─╯"), "{}", buf.row_text(h - 1));
            app.toast("no agent selected", false);
            let (buf, _) = app.draw();
            assert!(buf.row_text(h - 1).ends_with(" no agent selected ─╯") && !buf.row_text(h - 1).contains("quit"), "{}", buf.row_text(h - 1));
        }
        let mut app = App::new(50, 10);
        let (buf, _) = app.draw();
        assert!(buf.row_text(5).contains("window too small"));
    }

    /// Config with Bird off has a banner on the top row: birdd moves to
    /// the box's top border under it, and the menu and clicks follow.
    #[test]
    fn birdd_follows_the_box_below_a_banner() {
        let mut app = App::new(120, 30);
        app.settings = serde_json::json!({"enabled": false});
        app.tab = Tab::Config;
        let (buf, _) = app.draw();
        assert!(buf.row_text(0).contains("Bird is off"), "{}", buf.row_text(0));
        assert!(buf.row_text(1).starts_with("╭─ birdd ○ ─ SETTINGS"), "{}", buf.row_text(1));
        app.key(click(4, 1));
        assert_eq!(app.menu, Some(0));
        let (buf, _) = app.draw();
        assert!(buf.row_text(2).chars().nth(1) == Some('╭') && buf.row_text(3).contains("│ Commands"), "{}\n{}", buf.row_text(2), buf.row_text(3));
    }

    #[test]
    fn a_click_on_birdd_opens_the_menu_and_a_row_opens_its_view() {
        let mut app = App::new(100, 30);
        app.draw();
        app.key(click(10, 1));
        assert_eq!(app.menu, None, "only birdd opens it");
        app.key(click(4, 0));
        assert_eq!(app.menu, Some(0), "birdd, in the top border");
        app.draw();
        app.key(click(5, 3));
        assert_eq!(app.tab, Tab::Config);
        assert!(app.menu.is_none());
        app.key(Key::Tab);
        app.key(Key::Enter);
        app.draw();
        app.key(click(60, 20));
        assert!(app.menu.is_none(), "a click elsewhere closes it");
        assert_eq!(app.tab, Tab::Config);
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
        assert!(buf.row_text(0).starts_with("╭─ birdd ○ ─ KEYS"), "{}", buf.row_text(0));
        assert!(buf.row_text(0).contains("PREVIEW"), "the right pane stays: {}", buf.row_text(0));
        app.key(Key::Char('?'));
        assert!(app.panel.is_none());
        // Enter runs the selected action: Tab focuses birdd.
        app.key(Key::Char('?'));
        for c in "focus birdd".chars() {
            app.key(Key::Char(c));
        }
        app.key(Key::Enter);
        assert!(app.panel.is_none());
        assert!(app.header);
        assert_eq!(app.tab, Tab::Agents);
        assert!(keys::entries(Tab::Agents).iter().any(|e| e.keys == "c g i"));
        assert!(!keys::entries(Tab::Agents).iter().any(|e| e.keys == "Esc"));
        assert!(keys::entries(Tab::Config).iter().any(|e| e.keys == "Esc" && e.about.contains("agents")));
        assert!(!keys::entries(Tab::Agents).iter().any(|e| e.about.contains("next tab")));
    }

    #[test]
    fn refit_takes_the_new_size_and_the_full_layout_follows() {
        let mut app = App::new(70, 20);
        assert!(!app.refit((70, 20)));
        assert!(app.refit((140, 45)));
        let (buf, _) = app.draw();
        assert_eq!((buf.w, buf.h), (140, 45));
        assert!(buf.row_text(44).contains("quit"), "hints on the new last row");
        assert_eq!(app.preview_size(), (94, 43), "every row: no header, no footer");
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
        // birdd opens the menu; its first row is Commands.
        app.draw();
        app.key(click(5, 0));
        app.draw();
        app.key(click(4, 2));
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
        assert!(buf.get(3, 0).unwrap().style.bold, "birdd stays bold");
        assert!(!buf.get(3, 0).unwrap().style.reverse);
        // Without colour a focused birdd still reads: reverse video, bold.
        app.header = true;
        let (buf, _) = app.draw();
        assert!(buf.row_text(0).starts_with("╭─ birdd "), "{}", buf.row_text(0));
        for x in 3..8 {
            assert!(buf.get(x, 0).unwrap().style.reverse && buf.get(x, 0).unwrap().style.bold, "{x}");
        }
        let mut app = App::new(100, 30);
        app.opts.ascii = true;
        app.header = true;
        app.menu = Some(0);
        let (buf, _) = app.draw();
        assert!(buf.row_text(0).starts_with("+- birdd o - AGENTS"), "{}", buf.row_text(0));
        assert!(buf.row_text(29).ends_with("q quit -+"), "{}", buf.row_text(29));
        assert!(buf.row_text(2).contains(">Commands") || buf.row_text(2).contains("> Commands") || buf.row_text(2).contains("| Commands"), "{}", buf.row_text(2));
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
            let (_, r) = agents::Agents::layout(app.body());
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
