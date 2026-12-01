//! The Inbox tab (shown while the inbox is on): newest first, unread bold,
//! with ack, clear, answer, and a jump to the agent.

use super::dialog::{Answer, Confirm, Dialog};
use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme::{self, State};
use super::ui;
use super::Action;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub struct Inbox {
    /// Newest first.
    pub entries: Vec<Value>,
    pub acked: u64,
    pub latest: u64,
    pub kept: usize,
    pub sel: usize,
    pub hit: std::cell::Cell<(Rect, usize)>,
}

/// Read the inbox files directly, like `bird inbox` (works with birdd
/// stopped). Returns (newest-first entries, acked, latest, kept).
pub fn load(limit: usize) -> (Vec<Value>, u64, u64, usize) {
    let Ok(dir) = crate::inbox::dir() else {
        return (vec![], 0, 0, 0);
    };
    let all = crate::inbox::read_entries(&dir);
    let kept = all.len();
    let st = crate::inbox::status(&dir, &crate::inbox::Settings::load());
    let acked = st["acked"].as_u64().unwrap_or(0);
    let latest = st["latest"].as_u64().unwrap_or(0);
    let entries: Vec<Value> = all.into_iter().rev().take(limit).collect();
    (entries, acked, latest, kept)
}

pub fn clock(ms: u64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return "--:--".into();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

fn glyph(kind: &str, ascii: bool) -> (String, Style) {
    let (st, notify) = match kind {
        "waiting" => (Some(State::Waiting), false),
        "done" => (Some(State::Done), false),
        "exited" => (Some(State::Exited), false),
        _ => (None, true),
    };
    match st {
        Some(s) => (s.glyph(ascii).to_string(), Style::new(s.color(), theme::SURFACE).bold()),
        None if notify => ((if ascii { "@" } else { "✉" }).to_string(), Style::new(theme::MATCH, theme::SURFACE)),
        None => (" ".into(), theme::dim()),
    }
}

impl Inbox {
    pub fn set(&mut self, entries: Vec<Value>, acked: u64, latest: u64, kept: usize) {
        let sel_seq = self.entries.get(self.sel).and_then(|e| e["seq"].as_u64());
        self.entries = entries;
        self.acked = acked;
        self.latest = latest;
        self.kept = kept;
        if let Some(seq) = sel_seq {
            if let Some(i) = self.entries.iter().position(|e| e["seq"].as_u64() == Some(seq)) {
                self.sel = i;
            }
        }
        self.sel = self.sel.min(self.entries.len().saturating_sub(1));
    }

    pub fn unread(&self) -> usize {
        self.entries.iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > self.acked).count()
    }

    pub fn footer() -> Vec<(&'static str, &'static str)> {
        vec![("Enter", "go to agent"), ("a", "answer"), ("k", "ack to here"), ("K", "ack all"), ("c", "clear…"), ("?", "keys")]
    }

    pub fn help() -> Vec<(&'static str, &'static str)> {
        vec![
            ("↑ ↓ / j", "move (k acks; use the arrows)"),
            ("Enter", "go to the agent on the Agents tab"),
            ("a", "answer, when it is still waiting"),
            ("k", "ack up to this entry"),
            ("K", "ack everything"),
            ("c", "clear this agent's entries (asks)"),
            ("C", "clear every entry (asks)"),
        ]
    }

    pub fn key(&mut self, key: &Key, page: usize, pending: &HashMap<String, Value>) -> Action {
        let n = self.entries.len();
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        match key {
            Key::Up => self.sel = self.sel.saturating_sub(1),
            Key::Down | Key::Char('j') => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            Key::PageUp => self.sel = self.sel.saturating_sub(page),
            Key::PageDown => self.sel = (self.sel + page).min(n.saturating_sub(1)),
            Key::Char('g') | Key::Home => self.sel = 0,
            Key::Char('G') | Key::End => self.sel = n.saturating_sub(1),
            Key::Char('K') => {
                return Action::Run { tag: "inbox".into(), argv: s(&["inbox", "ack", &self.latest.to_string()]) };
            }
            Key::Char('C') => {
                return Action::Dialog(Dialog::Confirm(Confirm::new(
                    "Clear the inbox",
                    vec!["Delete every inbox entry? Numbers keep rising afterwards.".into()],
                    s(&["inbox", "clear"]),
                    "Clear all",
                    "inbox",
                )))
            }
            _ => {
                let Some(e) = self.entries.get(self.sel) else {
                    return Action::None;
                };
                let seq = e["seq"].as_u64().unwrap_or(0).to_string();
                let name = e["name"].as_str().unwrap_or("").to_string();
                match key {
                    Key::Char('k') => return Action::Run { tag: "inbox".into(), argv: s(&["inbox", "ack", &seq]) },
                    Key::Enter => return Action::Goto(name),
                    Key::Char('c') if !name.is_empty() => {
                        return Action::Dialog(Dialog::Confirm(Confirm::new(
                            &format!("Clear {name}"),
                            vec![format!("Delete {name}'s inbox entries?")],
                            s(&["inbox", "clear", &name]),
                            "Clear",
                            "inbox",
                        )))
                    }
                    Key::Char('a') => {
                        if e["kind"] != "waiting" {
                            return Action::Toast("only a waiting entry has a question".into(), false);
                        }
                        // Answer only while the agent still waits.
                        return match pending.get(&name).and_then(|p| p.get("question")).filter(|q| !q.is_null()) {
                            Some(q) => Action::Dialog(Dialog::Answer(Answer {
                                name: name.clone(),
                                text: q["text"].as_str().unwrap_or("").into(),
                                options: q["options"]
                                    .as_array()
                                    .map(|o| o.iter().filter_map(|x| Some((x.get(0)?.to_string().trim_matches('"').to_string(), x.get(1)?.as_str()?.to_string()))).collect())
                                    .unwrap_or_default(),
                                sel: 0,
                            })),
                            None => Action::Toast(format!("{name} is no longer waiting: the question is gone"), false),
                        };
                    }
                    _ => return Action::None,
                }
            }
        }
        Action::Redraw
    }

    pub fn draw(&self, buf: &mut Buffer, r: Rect, ascii: bool) {
        let title = format!("INBOX  {} unread · {} kept", self.unread(), self.kept);
        ui::draw_box(buf, r, &title, true, ascii);
        let iw = r.w.saturating_sub(2);
        if self.entries.is_empty() {
            buf.put(r.x + 2, r.y + 1, "nothing yet: entries appear when an agent waits, finishes, or exits", theme::dim(), iw);
            return;
        }
        let h = r.h.saturating_sub(2) as usize;
        let top = if self.sel >= h { self.sel + 1 - h } else { 0 };
        self.hit.set((Rect::new(r.x + 1, r.y + 1, iw, h as u16), top));
        for (i, e) in self.entries.iter().enumerate().skip(top).take(h) {
            let y = r.y + 1 + (i - top) as u16;
            let seq = e["seq"].as_u64().unwrap_or(0);
            let unread = seq > self.acked;
            let base = if unread { theme::base().bold() } else { theme::text2() };
            let kind = e["kind"].as_str().unwrap_or("");
            let (g, gs) = glyph(kind, ascii);
            let x = r.x + 2;
            buf.put(x, y, &g, gs, 1);
            buf.put(x + 2, y, &format!("{seq:>5}"), base, 5);
            buf.put(x + 8, y, &clock(e["ts"].as_u64().unwrap_or(0)), theme::text2(), 5);
            let name = e["name"].as_str().unwrap_or("");
            buf.put(x + 15, y, &ui::clip(name, 20), base, 20);
            buf.put(x + 36, y, kind, base, 8);
            let text = e["text"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string();
            let tx = x + 45;
            if r.right() > tx + 2 {
                buf.put(tx, y, &ui::clip(&text, (r.right() - tx - 2) as usize), base, r.right() - tx - 2);
            }
            if i == self.sel {
                ui::select_row(buf, r.x + 1, y, iw, true, ascii);
            }
        }
    }
}
