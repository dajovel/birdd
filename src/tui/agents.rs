//! The Agents tab: the priority list with state glyphs, the question box,
//! and the live preview; every action is a `bird` command.

use super::dialog::{self, Answer, Confirm, Dialog, Input, NewAgent};
use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme::{self, State};
use super::ui::{self, Field};
use super::Action;
use serde_json::Value;
use std::collections::HashMap;
use std::time::Instant;

pub fn state_of(p: &Value) -> State {
    if p["lifecycle"] == "exited" {
        return State::Exited;
    }
    match p["activity"].as_str().unwrap_or("") {
        "blocked" => State::Waiting,
        "done" => State::Done,
        "working" => State::Working,
        "idle" => State::Idle,
        _ if p["lifecycle"] == "starting" => State::Starting,
        _ => State::Unknown,
    }
}

pub fn name_of(p: &Value) -> &str {
    p["name"].as_str().unwrap_or("")
}

#[derive(Default)]
pub struct Agents {
    pub panes: Vec<Value>,
    pub pending: HashMap<String, Value>,
    /// Selected pane id (follows renames).
    pub sel_id: Option<String>,
    pub focus_preview: bool,
    pub by_name: bool,
    /// When each pane entered its current state, as seen by this app.
    pub since: HashMap<String, (State, Instant)>,
    pub up: bool,
    pub loaded: bool,
    pub search: Option<Field>,
    pub scroll: usize,
    /// Where the list rows were drawn, and the first row shown (for mouse).
    pub hit: std::cell::Cell<(Rect, usize)>,
    /// Dim the working dot this frame (tui.motion).
    pub pulse: bool,
    /// State labels as shapes only (`tui.labels shapes`); words by default.
    pub shapes: bool,
    /// Another part of the app has the focus (the `birdd` header or menu).
    pub blur: bool,
}

/// Most options the detail section lists, one per row.
const MAX_OPTIONS: usize = 6;

/// A question's text as (the question line, a command line): the question
/// is the last line ending in `?` (else the last line); the command is the
/// line right before it (else the one right after).
pub fn question_parts(text: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let Some(at) = lines.iter().rposition(|l| l.ends_with('?')).or(lines.len().checked_sub(1)) else {
        return (String::new(), None);
    };
    let other = if at > 0 { lines.get(at - 1) } else { lines.get(at + 1) };
    (lines[at].to_string(), other.map(|s| s.to_string()))
}

fn age(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    if s < 60 {
        String::new()
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}

impl Agents {
    pub fn set(&mut self, panes: Option<Vec<Value>>, pending: Vec<Value>) {
        self.loaded = true;
        self.up = panes.is_some();
        let Some(mut panes) = panes else {
            return;
        };
        let by_name = self.by_name;
        panes.sort_by(|a, b| {
            let ka = if by_name { 0 } else { state_of(a).rank() };
            let kb = if by_name { 0 } else { state_of(b).rank() };
            ka.cmp(&kb).then_with(|| name_of(a).cmp(name_of(b)))
        });
        let now = Instant::now();
        let mut since = HashMap::new();
        for p in &panes {
            let id = p["id"].as_str().unwrap_or(name_of(p)).to_string();
            let st = state_of(p);
            let entry = match self.since.get(&id) {
                Some((old, t)) if *old == st => (st, *t),
                Some(_) => (st, now),
                // First sight: the age is unknown, so start it "long ago" only
                // for panes that are already settled.
                None => (st, now),
            };
            since.insert(id, entry);
        }
        self.since = since;
        self.pending = pending.into_iter().filter_map(|p| Some((p["name"].as_str()?.to_string(), p))).collect();
        self.panes = panes;
        if self.sel_id.is_none() || self.selected().is_none() {
            self.sel_id = self.visible().first().and_then(|p| p["id"].as_str()).map(String::from);
        }
    }

    pub fn resort(&mut self) {
        let panes = std::mem::take(&mut self.panes);
        let pending: Vec<Value> = self.pending.values().cloned().collect();
        let since = self.since.clone();
        self.set(Some(panes), pending);
        self.since = since;
    }

    pub fn visible(&self) -> Vec<&Value> {
        let q = self.search.as_ref().map(|f| f.text.to_lowercase()).unwrap_or_default();
        self.panes.iter().filter(|p| q.is_empty() || name_of(p).to_lowercase().contains(&q)).collect()
    }

    pub fn selected(&self) -> Option<&Value> {
        let id = self.sel_id.as_deref()?;
        self.panes.iter().find(|p| p["id"].as_str() == Some(id))
    }

    /// A click on list row `row` (0-based among the shown rows).
    pub fn click_row(&mut self, row: usize) {
        let (_, top) = self.hit.get();
        if let Some(id) = self.visible().get(top + row).and_then(|p| p["id"].as_str()).map(String::from) {
            self.sel_id = Some(id);
        }
    }

    pub fn scroll_by(&mut self, d: isize) {
        self.move_sel(d);
    }

    fn sel_index(&self) -> Option<usize> {
        let id = self.sel_id.as_deref()?;
        self.visible().iter().position(|p| p["id"].as_str() == Some(id))
    }

    fn move_sel(&mut self, delta: isize) {
        let vis = self.visible();
        if vis.is_empty() {
            return;
        }
        let at = self.sel_index().unwrap_or(0) as isize;
        let to = (at + delta).clamp(0, vis.len() as isize - 1) as usize;
        self.sel_id = vis[to]["id"].as_str().map(String::from);
    }

    pub fn waiting_count(&self) -> usize {
        self.panes.iter().filter(|p| state_of(p) == State::Waiting).count()
    }

    /// The next or previous agent's name in list order (for Ctrl-] n / p).
    pub fn neighbor(&self, name: &str, delta: isize) -> Option<String> {
        let vis = self.visible();
        let live: Vec<&&Value> = vis.iter().filter(|p| state_of(p) != State::Exited).collect();
        if live.is_empty() {
            return None;
        }
        let at = live.iter().position(|p| name_of(p) == name).unwrap_or(0) as isize;
        let n = live.len() as isize;
        Some(name_of(live[((at + delta) % n + n) as usize % n as usize]).to_string())
    }

    pub fn footer(&self) -> Vec<(&'static str, &'static str)> {
        if self.search.is_some() {
            return vec![("Enter", "keep filter"), ("Esc", "clear")];
        }
        vec![
            ("Enter", "attach"),
            ("a", "answer"),
            ("p", "prompt"),
            ("n", "new"),
            ("s", "stop"),
            ("r", "resume"),
            ("e", "rename"),
            ("?", "keys"),
        ]
    }

    pub fn help() -> Vec<(&'static str, &'static str)> {
        vec![
            ("Enter", "attach and type into the agent"),
            ("o", "observe full screen (no input)"),
            ("p", "one-line prompt (bird prompt)"),
            ("a", "answer the open question"),
            ("m", "mark done as seen"),
            ("n", "new agent"),
            ("e", "rename"),
            ("s", "stop (asks)"),
            ("r / R", "resume / restart (asks)"),
            ("x", "remove (asks)"),
            ("S", "priority / name order"),
            ("/", "filter by name"),
            ("Ctrl-] d", "detach from an attached agent"),
            ("Ctrl-] Ctrl-]", "send a real Ctrl-]"),
        ]
    }

    /// True while a text field here wants plain keys (no global keys).
    pub fn typing(&self) -> bool {
        self.search.is_some()
    }

    pub fn key(&mut self, key: &Key, page: usize) -> Action {
        if let Some(f) = self.search.as_mut() {
            match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.search = None;
                }
                Key::Enter => {
                    if f.text.is_empty() {
                        self.search = None;
                    } else {
                        // Keep the filter, leave the field.
                        let text = f.text.clone();
                        self.search = Some(Field { touched: false, ..Field::new(&text) });
                        return Action::Redraw;
                    }
                }
                k => {
                    f.edit(k);
                    if let Some(first) = self.visible().first().and_then(|p| p["id"].as_str()).map(String::from) {
                        if self.sel_index().is_none() {
                            self.sel_id = Some(first);
                        }
                    }
                }
            }
            return Action::Redraw;
        }
        match key {
            Key::Left | Key::Char('h') => self.focus_preview = false,
            Key::Right | Key::Char('l') => self.focus_preview = true,
            Key::Up | Key::Char('k') => self.move_sel(-1),
            Key::Down | Key::Char('j') => self.move_sel(1),
            Key::PageUp => self.move_sel(-(page as isize)),
            Key::PageDown => self.move_sel(page as isize),
            Key::Char('g') | Key::Home => self.move_sel(-100_000),
            Key::Char('G') | Key::End => self.move_sel(100_000),
            Key::Char('/') => self.search = Some(Field::default()),
            Key::Char('S') => {
                self.by_name = !self.by_name;
                self.resort();
            }
            Key::Char('n') => return Action::NewAgent,
            Key::Char('w') => match self.next_waiting() {
                Some(id) => self.sel_id = Some(id),
                None => return Action::Toast("no agent is waiting".into(), false),
            },
            _ => return self.pane_key(key),
        }
        Action::Redraw
    }

    /// The next waiting agent after the selection, in list order, wrapping;
    /// the selected one itself last. None when none waits.
    pub fn next_waiting(&self) -> Option<String> {
        let vis = self.visible();
        if vis.is_empty() {
            return None;
        }
        let at = self.sel_index().unwrap_or(0);
        (1..=vis.len()).map(|i| vis[(at + i) % vis.len()]).find(|p| state_of(p) == State::Waiting).and_then(|p| p["id"].as_str()).map(String::from)
    }

    /// The waiting agents other than the selected one, in list order.
    fn others_waiting(&self) -> Vec<String> {
        let sel = self.sel_id.as_deref();
        self.visible().into_iter().filter(|p| state_of(p) == State::Waiting && p["id"].as_str() != sel).map(|p| name_of(p).to_string()).collect()
    }

    /// Rows the detail section wants under its divider: enough for the
    /// question, every option (up to `MAX_OPTIONS`), and the others line.
    fn detail_rows(&self) -> u16 {
        let Some(p) = self.selected() else { return 6 };
        let others = u16::from(!self.others_waiting().is_empty());
        let q = self.pending.get(name_of(p)).and_then(|q| q.get("question")).filter(|q| !q.is_null());
        let body = match (state_of(p), q) {
            (State::Waiting, Some(q)) => {
                let n = q["options"].as_array().map(|o| o.len()).unwrap_or(0);
                let shown = n.min(MAX_OPTIONS) as u16 + u16::from(n > MAX_OPTIONS);
                let cmd = u16::from(question_parts(q["text"].as_str().unwrap_or("")).1.is_some());
                1 + 1 + cmd + shown + others + 1 + 1
            }
            _ => 2 + others + 1 + 1,
        };
        body.max(6)
    }

    fn pane_key(&mut self, key: &Key) -> Action {
        let Some(p) = self.selected().cloned() else {
            return match key {
                Key::Enter | Key::Char(_) => Action::Toast("no agent selected (n starts one)".into(), false),
                _ => Action::None,
            };
        };
        let name = name_of(&p).to_string();
        let st = state_of(&p);
        let live = st != State::Exited;
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        match key {
            Key::Enter if live => Action::Attach { name, observe: false },
            Key::Char('v') => Action::Split(name),
            Key::Char('o') if live => Action::Attach { name, observe: true },
            Key::Enter | Key::Char('o') => Action::Toast(format!("{name} has exited: r resumes it, R restarts it"), false),
            Key::Char('p') => {
                let n = name.clone();
                Action::Dialog(Dialog::Input(Input {
                    title: format!("Prompt {name}"),
                    label: "Text".into(),
                    field: Field::default(),
                    make: Box::new(move |t: &str| {
                        if t.trim().is_empty() {
                            None
                        } else {
                            Some(vec!["prompt".into(), n.clone(), "--".into(), t.to_string()])
                        }
                    }),
                    tag: format!("prompt {name}"),
                    hint: "type the prompt; Enter sends it".into(),
                }))
            }
            Key::Char('e') => {
                let n = name.clone();
                Action::Dialog(Dialog::Input(Input {
                    title: format!("Rename {name}"),
                    label: "New name".into(),
                    field: Field::new(&name),
                    make: Box::new(move |t: &str| {
                        let t = t.trim();
                        if crate::name::validate(t) && t != n {
                            Some(vec!["rename".into(), n.clone(), t.to_string()])
                        } else {
                            None
                        }
                    }),
                    tag: "rename".into(),
                    hint: "names use A-Z a-z 0-9 . _ - (1 to 64, not starting with -)".into(),
                }))
            }
            Key::Char('a') => match self.pending.get(&name).and_then(|q| q.get("question")).filter(|q| !q.is_null()) {
                Some(q) => Action::Dialog(Dialog::Answer(Answer {
                    name: name.clone(),
                    text: q["text"].as_str().unwrap_or("").to_string(),
                    options: q["options"]
                        .as_array()
                        .map(|o| {
                            o.iter()
                                .filter_map(|x| Some((x.get(0)?.to_string().trim_matches('"').to_string(), x.get(1)?.as_str()?.to_string())))
                                .collect()
                        })
                        .unwrap_or_default(),
                    sel: 0,
                })),
                None if st == State::Waiting => Action::Toast(format!("{name} is waiting, but no numbered question was found; Enter attaches"), false),
                None => Action::Toast(format!("{name} is not waiting for an answer"), false),
            },
            Key::Char('m') => match p["completion_id"].as_u64() {
                Some(id) if st == State::Done => Action::Run { tag: format!("seen {name}"), argv: vec!["seen".into(), name, "--id".into(), id.to_string()] },
                _ => Action::Toast(format!("{name} has no unseen completion"), false),
            },
            Key::Char('s') if live => Action::Dialog(Dialog::Confirm(Confirm::new(
                &format!("Stop {name}"),
                vec![format!("Stop {name}? The agent ends; the pane, its id, and its last screen stay until you remove it.")],
                s(&["stop", &name]),
                "Stop",
                &format!("stop {name}"),
            ))),
            Key::Char('s') => Action::Toast(format!("{name} has already exited"), false),
            Key::Char('r') | Key::Char('R') => {
                let resume = *key == Key::Char('r');
                let verb = if resume { "resume" } else { "restart" };
                let what = if resume { "reopens its own conversation where a session id is known, else starts it clean" } else { "runs its original command in its original folder" };
                let title = format!("{}{} {name}", verb[..1].to_uppercase(), &verb[1..]);
                let mut c = Confirm::new(&title, vec![format!("{} {name}? It {what}.", title.split(' ').next().unwrap_or(verb))], s(&[verb, &name]), &title.split(' ').next().unwrap_or(verb).to_string(), &format!("{verb} {name}"));
                if live {
                    c.next = Some(Box::new(Dialog::Confirm(Confirm::new(
                        &format!("{name} is running"),
                        vec![format!("{name} is running. {} with --stop ends the current run first. Continue?", title.split(' ').next().unwrap_or(verb))],
                        s(&[verb, &name, "--stop"]),
                        "Stop and continue",
                        &format!("{verb} {name}"),
                    ))));
                }
                Action::Dialog(Dialog::Confirm(c))
            }
            Key::Char('x') => {
                let body = vec![format!("Remove {name} for good? Its inbox entries are deleted too.")];
                let mut c = Confirm::new(&format!("Remove {name}"), body, s(&["remove", &name]), "Remove", &format!("remove {name}"));
                if live {
                    c.next = Some(Box::new(Dialog::Confirm(Confirm::new(
                        &format!("{name} is running"),
                        vec![format!("{name} is running. Remove with --stop ends it first. Continue?")],
                        s(&["remove", &name, "--stop"]),
                        "Stop and remove",
                        &format!("remove {name}"),
                    ))));
                }
                Action::Dialog(Dialog::Confirm(c))
            }
            _ => Action::None,
        }
    }

    pub fn new_agent_dialog(harnesses: Vec<Value>) -> Dialog {
        let cwd = std::env::current_dir().map(|p| dialog::tilde(&p.display().to_string())).unwrap_or_default();
        let sel = harnesses.iter().position(|h| h["available"] != false).unwrap_or(0);
        let mut n = NewAgent { harnesses, sel, name: Field::default(), cwd: Field::new(&cwd), focus: 0 };
        n.follow();
        Dialog::NewAgent(n)
    }

    /// The left pane's rect and the preview's rect inside `body`.
    pub fn layout(body: Rect) -> (Rect, Rect) {
        let lw = (body.w * 36 / 100).clamp(30, 44).min(body.w.saturating_sub(20));
        (Rect::new(body.x, body.y, lw, body.h), Rect::new(body.x + lw, body.y, body.w - lw, body.h))
    }

    pub fn draw_list(&self, buf: &mut Buffer, r: Rect, ascii: bool) {
        let focused = !self.focus_preview && !self.blur;
        let title = match &self.search {
            Some(f) => format!("AGENTS /{}", f.text),
            None => "AGENTS".into(),
        };
        ui::draw_box(buf, r, &title, focused, ascii);
        // The detail section grows to fit (a question's options), keeping at
        // least 5 list rows.
        let detail_h: u16 = if r.h >= 18 { (self.detail_rows() + 1).min(r.h.saturating_sub(2 + 5)) } else { 0 };
        let list_h = r.h.saturating_sub(2 + detail_h) as usize;
        let inner_w = r.w.saturating_sub(2);
        let vis = self.visible();
        if !self.loaded {
            buf.put(r.x + 2, r.y + 1, "connecting…", theme::dim(), inner_w);
        } else if !self.up {
            buf.put(r.x + 2, r.y + 1, "birdd is not running", theme::text2(), inner_w);
            buf.put(r.x + 2, r.y + 2, "(it starts when Bird is enabled)", theme::dim(), inner_w);
        } else if vis.is_empty() {
            let msg = if self.panes.is_empty() { "no agents yet" } else { "no agent matches" };
            buf.put(r.x + 2, r.y + 1, msg, theme::text2(), inner_w);
            buf.put(r.x + 2, r.y + 2, "n  new agent", theme::dim(), inner_w);
        }
        let sel = self.sel_index().unwrap_or(0);
        let top = if sel >= list_h { sel + 1 - list_h } else { 0 };
        self.hit.set((Rect::new(r.x + 1, r.y + 1, inner_w, list_h as u16), top));
        let name_w = if self.shapes { inner_w.saturating_sub(3 + 1 + 4) } else { inner_w.saturating_sub(3 + 1 + 8 + 4) } as usize;
        for (row, p) in vis.iter().enumerate().skip(top).take(list_h) {
            let y = r.y + 1 + (row - top) as u16;
            let st = state_of(p);
            let id = p["id"].as_str().unwrap_or("");
            let x = r.x + 2;
            let dot = if st == State::Working && self.pulse { theme::WORKING_DIM } else { st.color() };
            buf.put(x, y, &st.glyph(ascii).to_string(), Style::new(dot, theme::SURFACE).bold(), 1);
            let name_style = if st == State::Exited { theme::text2() } else { theme::base() };
            buf.put(x + 2, y, &ui::clip(name_of(p), name_w), name_style, name_w as u16);
            let sx = x + 2 + name_w as u16 + 1;
            let mut word = st.word().to_string();
            if st == State::Exited {
                if let Some(code) = p["exit_code"].as_i64() {
                    word = format!("exited {code}");
                }
            }
            let ws = Style { bold: st == State::Waiting, ..Style::new(st.color(), theme::SURFACE) };
            // Shapes only: the coloured shape before the name says it all.
            let used = if self.shapes { 0 } else { buf.put(sx, y, &word, ws, 9) };
            let tail = if st == State::Done {
                Some(("•".to_string(), Style::new(theme::DONE, theme::SURFACE)))
            } else if p["background"] == true {
                Some(("bg".to_string(), theme::dim()))
            } else {
                self.since.get(id).map(|(_, t)| (age(*t), theme::text2()))
            };
            if let Some((t, style)) = tail {
                let tx = if st == State::Done || p["background"] == true { sx + used + 1 } else { r.right().saturating_sub(2 + t.chars().count() as u16) };
                buf.put(tx, y, &t, style, 4);
            }
            if row == sel {
                ui::select_row(buf, r.x + 1, y, inner_w, focused, ascii);
            }
        }
        if detail_h > 0 {
            self.draw_detail(buf, Rect::new(r.x, r.bottom() - 1 - detail_h, r.w, detail_h + 1), focused, ascii);
        }
    }

    fn draw_detail(&self, buf: &mut Buffer, r: Rect, focused: bool, ascii: bool) {
        let Some(p) = self.selected() else {
            return;
        };
        let st = state_of(p);
        let label_style = Style::new(st.color(), theme::SURFACE).bold();
        let label = if self.shapes { st.glyph(ascii).to_string() } else { st.word().to_uppercase() };
        ui::divider(buf, r, r.y, &label, label_style, focused, ascii);
        let w = r.w.saturating_sub(4);
        let x = r.x + 2;
        let last = r.bottom().saturating_sub(2);
        let cmd = p["cmd"].as_str().unwrap_or("");
        let cmd = std::path::Path::new(cmd).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let cwd = dialog::tilde(p["cwd"].as_str().unwrap_or(""));
        let mut used = buf.put(x, r.y + 1, &cmd, theme::text2(), w);
        used += buf.put(x + used, r.y + 1, " · ", theme::dim(), w.saturating_sub(used));
        buf.put(x + used, r.y + 1, &ui::clip(&cwd, w.saturating_sub(used) as usize), theme::dim(), w.saturating_sub(used));
        let mut y = r.y + 2;
        let line = |buf: &mut Buffer, y: &mut u16, text: &str, style: Style| {
            if *y < last {
                buf.put(x, *y, &ui::clip(text, w as usize), style, w);
                *y += 1;
            }
        };
        let q = self.pending.get(name_of(p)).and_then(|q| q.get("question")).filter(|q| !q.is_null());
        let others = self.others_waiting();
        let mut hint = match (st, q) {
            (State::Waiting, Some(q)) => {
                // The real question (the line ending in ?), the command dimmed
                // under it, then every option on its own row.
                let (question, command) = question_parts(q["text"].as_str().unwrap_or(""));
                line(buf, &mut y, &question, theme::base().bold());
                if let Some(c) = command {
                    line(buf, &mut y, &c, theme::dim());
                }
                let opts = q["options"].as_array().cloned().unwrap_or_default();
                for o in opts.iter().take(MAX_OPTIONS) {
                    if y >= last {
                        break;
                    }
                    let n = o.get(0).map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default();
                    let label = o.get(1).and_then(|v| v.as_str()).unwrap_or("");
                    let nw = buf.put(x, y, &n, Style::new(theme::WAITING, theme::SURFACE).bold(), 3);
                    let room = w.saturating_sub(nw + 1);
                    buf.put(x + nw + 1, y, &ui::clip(label, room as usize), theme::base(), room);
                    y += 1;
                }
                if opts.len() > MAX_OPTIONS {
                    line(buf, &mut y, &format!("… +{} more (Enter attach)", opts.len() - MAX_OPTIONS), theme::dim());
                }
                "a answer · Enter attach".to_string()
            }
            (State::Waiting, None) => {
                line(buf, &mut y, "waiting for input", theme::base().bold());
                "Enter attach".to_string()
            }
            (State::Exited, _) => "r resume · R restart · x remove".to_string(),
            (State::Done, _) => {
                line(buf, &mut y, "finished a turn; not seen yet", theme::base());
                "m mark seen · p prompt · Enter attach".to_string()
            }
            _ => "p prompt · Enter attach".to_string(),
        };
        // Other agents waiting: how many and which; w jumps to the next.
        if !others.is_empty() {
            let g = State::Waiting.glyph(ascii);
            let what = if st == State::Waiting { "more" } else { "waiting" };
            line(buf, &mut y, &format!("{g} {} {what}: {}", others.len(), others.join(", ")), Style::new(theme::WAITING, theme::SURFACE));
            // `w` second, so it stays when the line is cut to fit.
            let mut parts: Vec<&str> = hint.split(" · ").collect();
            parts.insert(1.min(parts.len()), "w next waiting");
            while parts.len() > 2 && crate::width::str_width(&parts.join(" · ")) > w as usize {
                parts.pop();
            }
            hint = parts.join(" · ");
        }
        if last > r.y + 1 {
            buf.put(x, last.max(y), &ui::clip(&hint, w as usize), theme::dim(), w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pane(name: &str, id: &str, lifecycle: &str, activity: &str) -> Value {
        json!({"name": name, "id": id, "lifecycle": lifecycle, "activity": activity, "cwd": "/tmp", "cmd": "/bin/sh"})
    }

    #[test]
    fn priority_order_and_selection_follows_the_id() {
        let mut a = Agents::default();
        a.set(
            Some(vec![
                pane("b-idle", "1", "running", "idle"),
                pane("c-wait", "2", "running", "blocked"),
                pane("a-gone", "3", "exited", "unknown"),
                pane("d-work", "4", "running", "working"),
                pane("e-done", "5", "running", "done"),
            ]),
            vec![],
        );
        let names: Vec<&str> = a.panes.iter().map(name_of).collect();
        assert_eq!(names, ["c-wait", "e-done", "d-work", "b-idle", "a-gone"]);
        assert_eq!(a.sel_id.as_deref(), Some("2"));
        assert_eq!(a.waiting_count(), 1);
        a.key(&Key::Down, 10);
        assert_eq!(a.sel_id.as_deref(), Some("5"));
        // Renamed: still selected by id.
        a.set(Some(vec![pane("renamed", "5", "running", "done"), pane("c-wait", "2", "running", "blocked")]), vec![]);
        assert_eq!(a.selected().map(name_of), Some("renamed"));
        a.key(&Key::Char('S'), 10);
        let names: Vec<&str> = a.panes.iter().map(name_of).collect();
        assert_eq!(names, ["c-wait", "renamed"]);
    }

    #[test]
    fn destructive_keys_open_confirms_with_the_exact_command() {
        let mut a = Agents::default();
        a.set(Some(vec![pane("w", "1", "running", "idle")]), vec![]);
        match a.key(&Key::Char('s'), 10) {
            Action::Dialog(Dialog::Confirm(c)) => {
                assert_eq!(c.argv, ["stop", "w"]);
                assert!(!c.focus_ok, "Cancel is focused");
            }
            _ => panic!("stop must confirm"),
        }
        match a.key(&Key::Char('x'), 10) {
            Action::Dialog(Dialog::Confirm(c)) => {
                assert!(c.next.is_some(), "a live pane needs a second confirm");
            }
            _ => panic!(),
        }
        assert!(matches!(a.key(&Key::Enter, 10), Action::Attach { observe: false, .. }));
    }

    #[test]
    fn draws_glyphs_question_and_selection() {
        let mut a = Agents::default();
        a.set(
            Some(vec![pane("codex-fix", "1", "running", "blocked"), pane("idle-one", "2", "running", "idle")]),
            vec![json!({"name": "codex-fix", "question": {"text": "Do you want to proceed?", "options": [[1, "Yes"], [2, "No"]]}})],
        );
        let mut buf = Buffer::new(100, 30, theme::base());
        let (l, _) = Agents::layout(Rect::new(0, 1, 100, 28));
        a.draw_list(&mut buf, l, false);
        let text: Vec<String> = (0..30).map(|y| buf.row_text(y)).collect();
        assert!(text[2].contains("◆ codex-fix") && text[2].contains("waiting"), "{}", text[2]);
        assert!(text[3].contains("○ idle-one"));
        assert!(text.iter().any(|l| l.contains("Do you want to proceed?")));
        // Options one per row; the selection is a full-row background, no half block.
        assert!(text.iter().any(|l| l.contains("1 Yes")) && text.iter().any(|l| l.contains("2 No")));
        assert!(!text.iter().any(|l| l.contains("1 Yes") && l.contains("2 No")), "one option per row");
        assert_eq!(buf.get(1, 2).unwrap().style.bg, theme::SELECT);
        assert_eq!(buf.get(1, 2).unwrap().ch, ' ');
        assert!(!text.iter().any(|l| l.contains('▌')));
    }

    #[test]
    fn question_parts_pick_the_question_and_the_command() {
        assert_eq!(question_parts("Bash command\n  cargo test --test panes\nDo you want to proceed?"), ("Do you want to proceed?".into(), Some("cargo test --test panes".into())));
        assert_eq!(question_parts("Allow this command?\n$ git push origin main"), ("Allow this command?".into(), Some("$ git push origin main".into())));
        assert_eq!(question_parts("Pick a colour"), ("Pick a colour".into(), None));
        assert_eq!(question_parts("first line\nsecond line"), ("second line".into(), Some("first line".into())));
        assert_eq!(question_parts(""), (String::new(), None));
    }

    fn waiting(name: &str, id: &str) -> Value {
        pane(name, id, "running", "blocked")
    }

    fn question(name: &str, options: usize) -> Value {
        let long = "Yes, and don't ask again for cargo test commands in this project";
        let opts: Vec<Value> = (1..=options).map(|i| json!([i, if i == 2 { long.to_string() } else { format!("Option {i}") }])).collect();
        json!({"name": name, "question": {"text": "Bash command\n  cargo test --test panes\nDo you want to proceed?", "options": opts}})
    }

    /// The detail section: the real question, the command dimmed, every
    /// option on its own row cut with …, growing to fit, and the others.
    #[test]
    fn detail_shows_the_question_every_option_and_the_other_waiting_agents() {
        for (n, others) in [(3usize, 0usize), (6, 2), (9, 1)] {
            let mut panes = vec![waiting("claude-docs", "1")];
            let mut pending = vec![question("claude-docs", n)];
            for i in 0..others {
                let name = format!("claude-{i}");
                panes.push(waiting(&name, &format!("o{i}")));
                pending.push(question(&name, 2));
            }
            panes.push(pane("idle-one", "9", "running", "idle"));
            let mut a = Agents::default();
            a.set(Some(panes), pending);
            a.sel_id = Some("1".into());
            let mut buf = Buffer::new(100, 40, theme::base());
            let (l, _) = Agents::layout(Rect::new(0, 3, 100, 36));
            a.draw_list(&mut buf, l, false);
            let text: Vec<String> = (0..40).map(|y| buf.row_text(y)).collect();
            let at = |needle: &str| text.iter().position(|r| r.contains(needle));
            let q = at("Do you want to proceed?").expect("the question line");
            assert!(buf.get(l.x + 2, q as u16).unwrap().style.bold);
            assert_eq!(at("cargo test --test panes"), Some(q + 1), "the command right under it");
            assert_eq!(buf.get(l.x + 2, q as u16 + 1).unwrap().style.fg, theme::DIM, "dimmed");
            assert!(!text.iter().any(|r| r.contains("Bash command") && !r.contains("claude")), "not the header line");
            // Rows q+2.. hold the options, one each, in order.
            for i in 1..=n.min(MAX_OPTIONS) {
                let row: String = text[q + 1 + i].chars().skip(l.x as usize + 2).take(l.w as usize - 4).collect();
                assert!(row.starts_with(&format!("{i} ")), "option {i} on its own row: {row:?}\n{text:#?}");
            }
            let long_row = text.iter().find(|r| r.contains("2 Yes, and don't")).unwrap();
            assert!(long_row.contains('…') && long_row.contains('│'), "cut with …, inside the box: {long_row}");
            if n > MAX_OPTIONS {
                assert!(at(&format!("+{} more", n - MAX_OPTIONS)).is_some(), "{text:?}");
                assert!(at("7 Option 7").is_none());
            }
            if others > 0 {
                let line = &text[at(&format!("◆ {others} more: claude-0")).expect("the others line")];
                assert!(line.contains("claude-0"), "{line}");
                assert!(at("w next waiting").is_some());
            } else {
                assert!(at("more:").is_none() && at("w next waiting").is_none());
            }
            assert!(at("a answer").is_some());
        }
    }

    #[test]
    fn w_jumps_to_the_next_waiting_agent_and_says_when_none() {
        let mut a = Agents::default();
        a.set(Some(vec![waiting("q1", "1"), waiting("q2", "2"), pane("i1", "3", "running", "idle")]), vec![]);
        a.sel_id = Some("3".into());
        a.key(&Key::Char('w'), 10);
        assert_eq!(a.sel_id.as_deref(), Some("1"));
        a.key(&Key::Char('w'), 10);
        assert_eq!(a.sel_id.as_deref(), Some("2"));
        a.key(&Key::Char('w'), 10);
        assert_eq!(a.sel_id.as_deref(), Some("1"), "wraps");
        let mut b = Agents::default();
        b.set(Some(vec![pane("i1", "3", "running", "idle")]), vec![]);
        assert!(matches!(b.key(&Key::Char('w'), 10), Action::Toast(t, false) if t.contains("no agent is waiting")));
        assert_eq!(b.sel_id.as_deref(), Some("3"));
        // An idle agent selected while others wait: the detail says so.
        let mut buf = Buffer::new(100, 30, theme::base());
        let (l, _) = Agents::layout(Rect::new(0, 3, 100, 26));
        a.sel_id = Some("3".into());
        a.draw_list(&mut buf, l, false);
        let text: Vec<String> = (0..30).map(|y| buf.row_text(y)).collect();
        assert!(text.iter().any(|r| r.contains("◆ 2 waiting: q1, q2")), "{text:?}");
    }

    /// `tui.labels shapes`: only the coloured shape before each name.
    #[test]
    fn shapes_mode_drops_the_state_words() {
        let panes = vec![waiting("q1", "1"), pane("w1", "2", "running", "working"), pane("i1", "3", "running", "idle"), pane("d1", "4", "running", "done"), pane("x1", "5", "exited", "idle")];
        for shapes in [false, true] {
            let mut a = Agents::default();
            a.shapes = shapes;
            a.set(Some(panes.clone()), vec![]);
            let mut buf = Buffer::new(100, 30, theme::base());
            let (l, _) = Agents::layout(Rect::new(0, 3, 100, 26));
            a.draw_list(&mut buf, l, false);
            let rows: Vec<String> = (4..9).map(|y| buf.row_text(y).chars().take(l.w as usize).collect()).collect();
            for (glyph, word) in [('◆', "waiting"), ('●', "working"), ('○', "idle"), ('✓', "done"), ('✕', "exited")] {
                let row = rows.iter().find(|r| r.contains(glyph)).unwrap_or_else(|| panic!("{glyph}: {rows:?}"));
                assert_eq!(row.contains(word), !shapes, "shapes={shapes}: {row}");
            }
        }
    }
}
