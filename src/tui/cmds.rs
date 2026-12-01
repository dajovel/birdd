//! The Commands tab: every `bird` command from the same table `bird help
//! --json` prints, with search, a detail view, and a form to run it.

use super::data::Done;
use super::dialog::Dialog;
use super::form::Form;
use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme;
use super::ui::{self, Field};
use super::Action;
use serde_json::Value;
use std::time::Instant;

/// Commands the form does not run, and why.
pub fn not_runnable(name: &str) -> Option<&'static str> {
    match name {
        "attach" | "reattach" => Some("takes over the terminal: use Enter (attach) or o (observe) on the Agents tab"),
        "hook" => Some("reads a hook payload from stdin; agents' hooks run it"),
        "tui" => Some("this app"),
        _ => None,
    }
}

pub struct Commands {
    pub list: Vec<Value>,
    pub sel: usize,
    pub search: Option<Field>,
    pub query: String,
    pub focus_detail: bool,
    pub result: Option<Done>,
    pub show_result: bool,
    /// (shown command, started, pid)
    pub running: Option<(String, Instant, Option<u32>)>,
    pub scroll: usize,
    pub hit: std::cell::Cell<(Rect, usize)>,
}

impl Default for Commands {
    fn default() -> Self {
        let list = crate::cli::help_json()["commands"].as_array().cloned().unwrap_or_default();
        Self { list, sel: 0, search: None, query: String::new(), focus_detail: false, result: None, show_result: false, running: None, scroll: 0, hit: Default::default() }
    }
}

fn matches(c: &Value, q: &str) -> bool {
    if q.is_empty() {
        return true;
    }
    let name = c["name"].as_str().unwrap_or("");
    let aliases: Vec<&str> = c["aliases"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    name.contains(q) || aliases.iter().any(|a| a.contains(q)) || c["purpose"].as_str().unwrap_or("").to_lowercase().contains(q)
}

impl Commands {
    fn query(&self) -> String {
        match &self.search {
            Some(f) => f.text.to_lowercase(),
            None => self.query.clone(),
        }
    }

    pub fn visible(&self) -> Vec<&Value> {
        let q = self.query();
        self.list.iter().filter(|c| matches(c, &q)).collect()
    }

    pub fn selected(&self) -> Option<&Value> {
        self.visible().get(self.sel).copied()
    }

    pub fn typing(&self) -> bool {
        self.search.is_some()
    }

    pub fn footer(&self) -> Vec<(&'static str, &'static str)> {
        if self.search.is_some() {
            return vec![("Enter", "keep"), ("Esc", "clear")];
        }
        if self.running.is_some() {
            return vec![("Ctrl-C", "stop the running command"), ("Tab", "birdd menu")];
        }
        vec![("/", "search"), ("Enter", "run…"), ("y", "copy example"), ("o", "last output"), ("Tab", "birdd menu"), ("?", "keys")]
    }

    pub fn help() -> Vec<(&'static str, &'static str)> {
        vec![
            ("/", "search names, aliases, purpose"),
            ("↑ ↓ / k j", "move"),
            ("Enter", "open the form and run"),
            ("y", "copy the example (OSC 52)"),
            ("o", "show the last output again"),
            ("→ / l", "focus the detail (scroll with ↑ ↓)"),
            ("Ctrl-C", "stop a running command"),
        ]
    }

    pub fn on_done(&mut self, done: Done) {
        self.running = None;
        self.result = Some(done);
        self.show_result = true;
        self.scroll = 0;
    }

    pub fn key(&mut self, key: &Key, page: usize, pane: Option<String>, harness: Option<String>) -> Action {
        if let Some(f) = self.search.as_mut() {
            match key {
                Key::Esc | Key::Ctrl('c') => {
                    self.search = None;
                    self.query.clear();
                }
                Key::Enter => {
                    self.query = f.text.to_lowercase();
                    self.search = None;
                }
                k => {
                    f.edit(k);
                    self.sel = 0;
                }
            }
            return Action::Redraw;
        }
        if let (Key::Ctrl('c'), Some((_, _, Some(pid)))) = (key, &self.running) {
            unsafe { libc::kill(*pid as i32, libc::SIGTERM) };
            return Action::Toast("stopping the running command".into(), false);
        }
        let n = self.visible().len();
        if self.focus_detail {
            match key {
                Key::Left | Key::Char('h') => self.focus_detail = false,
                Key::Up | Key::Char('k') => self.scroll = self.scroll.saturating_sub(1),
                Key::Down | Key::Char('j') => self.scroll += 1,
                Key::PageUp => self.scroll = self.scroll.saturating_sub(page),
                Key::PageDown => self.scroll += page,
                Key::Char('g') => self.scroll = 0,
                _ => return self.common(key, pane, harness),
            }
            return Action::Redraw;
        }
        match key {
            Key::Up | Key::Char('k') => self.sel = self.sel.saturating_sub(1),
            Key::Down | Key::Char('j') => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            Key::PageUp => self.sel = self.sel.saturating_sub(page),
            Key::PageDown => self.sel = (self.sel + page).min(n.saturating_sub(1)),
            Key::Char('g') | Key::Home => self.sel = 0,
            Key::Char('G') | Key::End => self.sel = n.saturating_sub(1),
            Key::Right | Key::Char('l') => {
                self.focus_detail = true;
                return Action::Redraw;
            }
            Key::Char('/') => {
                self.search = Some(Field::new(&self.query.clone()));
                return Action::Redraw;
            }
            _ => return self.common(key, pane, harness),
        }
        self.show_result = false;
        self.scroll = 0;
        Action::Redraw
    }

    fn common(&mut self, key: &Key, pane: Option<String>, harness: Option<String>) -> Action {
        let Some(c) = self.selected().cloned() else {
            return Action::None;
        };
        let name = c["name"].as_str().unwrap_or("").to_string();
        match key {
            Key::Enter => {
                if let Some(why) = not_runnable(&name) {
                    return Action::Toast(format!("{name}: {why}"), false);
                }
                if self.running.is_some() {
                    return Action::Toast("a command is still running (Ctrl-C stops it)".into(), false);
                }
                let usages: Vec<String> = c["usage"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(String::from)).collect()).unwrap_or_default();
                let form = Form::new(&name, usages, c["ask_first"] == true, pane, harness);
                Action::Dialog(Dialog::Form(Box::new(form)))
            }
            Key::Char('y') => {
                let ex = c["example"].as_str().unwrap_or("");
                Action::Copy(ex.to_string())
            }
            Key::Char('o') => {
                if self.result.is_some() {
                    self.show_result = true;
                    Action::Redraw
                } else {
                    Action::Toast("nothing has run yet".into(), false)
                }
            }
            _ => Action::None,
        }
    }

    pub fn layout(body: Rect) -> (Rect, Rect) {
        let lw = (body.w * 30 / 100).clamp(24, 34).min(body.w.saturating_sub(20));
        (Rect::new(body.x, body.y, lw, body.h), Rect::new(body.x + lw, body.y, body.w - lw, body.h))
    }

    pub fn draw(&self, buf: &mut Buffer, body: Rect, ascii: bool) -> Option<(u16, u16)> {
        let (l, r) = Self::layout(body);
        let list_focus = !self.focus_detail;
        ui::draw_box(buf, l, "COMMANDS", list_focus, ascii);
        let mut cursor = None;
        let q = self.query();
        if let Some(f) = &self.search {
            let x = l.x + 2 + 10 + 1;
            buf.put(x - 1, l.y, " /", theme::base().bold(), 2);
            let w = l.w.saturating_sub(x - l.x + 2);
            buf.put(x + 1, l.y, &f.text, theme::base().bold(), w);
            cursor = Some((x + 1 + crate::width::str_width(&f.text).min(w as usize) as u16, l.y));
        } else if !q.is_empty() {
            buf.put(l.x + 13, l.y, &ui::clip(&format!(" /{q} "), l.w.saturating_sub(15) as usize), theme::text2(), l.w.saturating_sub(15));
        }
        let vis = self.visible();
        let h = l.h.saturating_sub(3) as usize;
        let top = if self.sel >= h { self.sel + 1 - h } else { 0 };
        let iw = l.w.saturating_sub(2);
        self.hit.set((Rect::new(l.x + 1, l.y + 1, iw, h as u16), top));
        for (i, c) in vis.iter().enumerate().skip(top).take(h) {
            let y = l.y + 1 + (i - top) as u16;
            let name = c["name"].as_str().unwrap_or("");
            let x = l.x + 2;
            match (!q.is_empty()).then(|| name.find(&q)).flatten() {
                Some(at) => {
                    let mut used = buf.put(x, y, &name[..at], theme::base(), iw);
                    used += buf.put(x + used, y, &name[at..at + q.len()], Style::new(theme::MATCH, theme::SURFACE).bold(), iw);
                    buf.put(x + used, y, &name[at + q.len()..], theme::base(), iw);
                }
                None => {
                    buf.put(x, y, name, theme::base(), iw);
                }
            }
            if c["ask_first"] == true {
                buf.put(l.right().saturating_sub(6), y, "ask", theme::dim(), 3);
            }
            if i == self.sel {
                ui::select_row(buf, l.x + 1, y, iw, list_focus, ascii);
            }
        }
        buf.put(l.x + 2, l.bottom() - 2, &format!("{} of {} commands", vis.len(), self.list.len()), theme::dim(), iw);
        self.draw_detail(buf, r, ascii);
        cursor
    }

    fn draw_detail(&self, buf: &mut Buffer, r: Rect, ascii: bool) {
        let focused = self.focus_detail;
        let inner = Rect::new(r.x + 2, r.y + 1, r.w.saturating_sub(4), r.h.saturating_sub(2));
        if let Some((shown, since, _)) = &self.running {
            ui::draw_box(buf, r, "RUNNING", focused, ascii);
            buf.put(inner.x, inner.y, &format!("running… {}s", since.elapsed().as_secs()), Style::new(theme::WORKING, theme::SURFACE), inner.w);
            buf.put(inner.x, inner.y + 1, &ui::clip(shown, inner.w as usize), theme::text2(), inner.w);
            buf.put(inner.x, inner.y + 3, "Ctrl-C stops it", theme::dim(), inner.w);
            return;
        }
        if self.show_result {
            if let Some(d) = &self.result {
                self.draw_result(buf, r, inner, d, focused, ascii);
                return;
            }
        }
        let Some(c) = self.selected() else {
            ui::draw_box(buf, r, "", focused, ascii);
            return;
        };
        let name = c["name"].as_str().unwrap_or("");
        ui::draw_box(buf, r, name, focused, ascii);
        let mut lines: Vec<(String, Style)> = Vec::new();
        for u in c["usage"].as_array().into_iter().flatten() {
            lines.push((u.as_str().unwrap_or("").to_string(), theme::base().bold()));
        }
        if let Some(a) = c["aliases"].as_array().filter(|a| !a.is_empty()) {
            let names: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
            lines.push((format!("aliases: {}", names.join(", ")), theme::text2()));
        }
        lines.push((String::new(), theme::base()));
        for l in wrap(c["purpose"].as_str().unwrap_or(""), inner.w as usize) {
            lines.push((l, theme::base()));
        }
        let args = c["args"].as_array().cloned().unwrap_or_default();
        if !args.is_empty() {
            lines.push((String::new(), theme::base()));
            lines.push(("Arguments".into(), theme::text2().bold()));
            for a in args {
                let n = a["name"].as_str().unwrap_or("");
                let about = a["about"].as_str().unwrap_or("");
                let lead = format!("  {n:<22} ");
                let indent = crate::width::str_width(&lead);
                for (k, l) in wrap(about, (inner.w as usize).saturating_sub(indent).max(8)).into_iter().enumerate() {
                    lines.push((if k == 0 { format!("{lead}{l}") } else { format!("{:indent$}{l}", "") }, theme::base()));
                }
            }
        }
        lines.push((String::new(), theme::base()));
        // Wrap inside the indent, so continuation lines fit the box.
        for (k, l) in wrap(c["output"].as_str().unwrap_or(""), (inner.w as usize).saturating_sub(9)).into_iter().enumerate() {
            lines.push((format!("{}{l}", if k == 0 { "Output   " } else { "         " }), Style::new(theme::DONE, theme::SURFACE)));
        }
        lines.push((format!("Example  {}", c["example"].as_str().unwrap_or("")), theme::base()));
        lines.push((format!("Ask first {}", if c["ask_first"] == true { "yes: it changes or ends something" } else { "no" }), theme::text2()));
        if let Some(why) = not_runnable(name) {
            lines.push((String::new(), theme::base()));
            lines.push((format!("Not run from here: {why}"), theme::dim()));
        }
        for (i, (l, st)) in lines.iter().skip(self.scroll).take(inner.h as usize).enumerate() {
            buf.put(inner.x, inner.y + i as u16, l, *st, inner.w);
        }
        if not_runnable(name).is_none() && inner.h > 2 {
            let y = r.bottom() - 2;
            let x = r.right().saturating_sub(20);
            let n = buf.put(x, y, "[ Run… ]", theme::text2(), 8);
            buf.put(x + n + 1, y, "Enter", theme::dim(), 5);
        }
    }

    fn draw_result(&self, buf: &mut Buffer, r: Rect, inner: Rect, d: &Done, focused: bool, ascii: bool) {
        ui::draw_box(buf, r, "OUTPUT", focused, ascii);
        let st = if d.ok { Style::new(theme::DONE, theme::SURFACE) } else { Style::new(theme::ERROR, theme::SURFACE).bold() };
        buf.put(inner.x, inner.y, &format!("exit {} · {} ms", d.code, d.elapsed.as_millis()), st, inner.w);
        buf.put(inner.x, inner.y + 1, &ui::clip(&super::dialog::shown(&d.argv), inner.w as usize), theme::text2(), inner.w);
        let body = if d.value.is_null() {
            d.text.clone()
        } else {
            serde_json::to_string_pretty(&d.value).unwrap_or_default()
        };
        let mut lines = Vec::new();
        for l in body.lines() {
            lines.extend(wrap(l, inner.w as usize));
        }
        for (i, l) in lines.iter().skip(self.scroll).take(inner.h.saturating_sub(3) as usize).enumerate() {
            buf.put(inner.x, inner.y + 3 + i as u16, l, theme::base(), inner.w);
        }
    }
}

pub fn wrap(text: &str, w: usize) -> Vec<String> {
    if w == 0 {
        return vec![];
    }
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let need = crate::width::str_width(&line) + usize::from(!line.is_empty()) + crate::width::str_width(word);
        if !line.is_empty() && need > w {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        while crate::width::str_width(&line) > w {
            let mut head = crate::width::truncate(&line, w).to_string();
            // A long unspaced run (JSON) breaks after a comma, not mid-word.
            if let Some(i) = head.rfind(',').filter(|i| *i + 1 >= head.len() / 3) {
                head.truncate(i + 1);
            }
            let rest = line[head.len()..].to_string();
            out.push(head);
            line = rest;
        }
    }
    out.push(line);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_json_after_commas_and_fits() {
        let out = wrap(r#"[{"name","agent","state","cwd"}] one entry per pane"#, 16);
        assert!(out.iter().all(|l| crate::width::str_width(l) <= 16), "{out:?}");
        assert!(out[0].ends_with(','), "{out:?}");
    }

    #[test]
    fn the_list_is_the_command_table() {
        let c = Commands::default();
        let help = crate::cli::help_json();
        assert_eq!(c.list.len(), help["commands"].as_array().unwrap().len());
        assert!(c.list.iter().any(|x| x["name"] == "tui"));
    }

    #[test]
    fn search_filters_by_name_alias_and_purpose() {
        let mut c = Commands::default();
        c.key(&Key::Char('/'), 10, None, None);
        for ch in "re".chars() {
            c.key(&Key::Char(ch), 10, None, None);
        }
        let names: Vec<&str> = c.visible().iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"rename") && names.contains(&"remove") && names.contains(&"read"));
        c.key(&Key::Enter, 10, None, None);
        assert!(!c.typing());
        assert!(c.visible().len() < c.list.len());
        c.key(&Key::Char('/'), 10, None, None);
        c.key(&Key::Esc, 10, None, None);
        assert_eq!(c.visible().len(), c.list.len());
    }

    #[test]
    fn enter_opens_a_form_except_for_terminal_commands() {
        let mut c = Commands::default();
        c.query = "rename".into();
        assert!(matches!(c.key(&Key::Enter, 10, Some("w1".into()), None), Action::Dialog(Dialog::Form(_))));
        c.query = "attach".into();
        c.sel = c.visible().iter().position(|v| v["name"] == "attach").unwrap();
        assert!(matches!(c.key(&Key::Enter, 10, None, None), Action::Toast(..)));
    }
}
