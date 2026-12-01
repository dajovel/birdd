//! Dialogs over a tab: confirm, one-line input, answer a question, and
//! start a new agent. Every dialog shows the exact `bird` command it runs.
//! Cancel is focused first in every confirm.

use super::input::Key;
use super::render::{Buffer, Style};
use super::theme;
use super::ui::{self, Field};
use serde_json::Value;

pub enum Outcome {
    /// Keep the dialog open.
    Stay,
    Close,
    /// Close and run `bird ARGV`; `tag` names it in the result toast.
    Run { tag: String, argv: Vec<String> },
    /// Replace this dialog with another.
    Next(Box<Dialog>),
}

pub enum Dialog {
    Confirm(Confirm),
    Input(Input),
    Answer(Answer),
    NewAgent(NewAgent),
    Form(Box<super::form::Form>),
}

pub struct Confirm {
    pub title: String,
    pub body: Vec<String>,
    pub argv: Vec<String>,
    pub ok_label: String,
    pub focus_ok: bool,
    /// Shown after OK instead of running (a second, explicit confirm).
    pub next: Option<Box<Dialog>>,
    pub tag: String,
}

impl Confirm {
    pub fn new(title: &str, body: Vec<String>, argv: Vec<String>, ok_label: &str, tag: &str) -> Self {
        Self { title: title.into(), body, argv, ok_label: ok_label.into(), focus_ok: false, next: None, tag: tag.into() }
    }
}

pub struct Input {
    pub title: String,
    pub label: String,
    pub field: Field,
    pub make: Box<dyn Fn(&str) -> Option<Vec<String>>>,
    pub tag: String,
    pub hint: String,
}

pub struct Answer {
    pub name: String,
    pub text: String,
    pub options: Vec<(String, String)>,
    pub sel: usize,
}

pub struct NewAgent {
    /// `bird harness list --enabled --json` entries.
    pub harnesses: Vec<Value>,
    pub sel: usize,
    pub name: Field,
    pub cwd: Field,
    /// 0 harness list, 1 name, 2 folder, 3 Start, 4 Cancel.
    pub focus: usize,
}

/// `bird ARGV` as the person could type it.
pub fn shown(argv: &[String]) -> String {
    let mut out = String::from("bird");
    for a in argv {
        out.push(' ');
        if a.is_empty() || a.chars().any(|c| c.is_whitespace() || "'\"\\$`;&|<>(){}*?!#~".contains(c)) {
            out.push('\'');
            out.push_str(&a.replace('\'', "'\\''"));
            out.push('\'');
        } else {
            out.push_str(a);
        }
    }
    out
}

fn wrap(text: &str, w: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            let need = crate::width::str_width(&line) + 1 + crate::width::str_width(word);
            if !line.is_empty() && need > w {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(line);
    }
    lines
}

fn dstyle() -> Style {
    Style::new(theme::TEXT, theme::DIALOG)
}
fn ddim() -> Style {
    Style::new(theme::DIM, theme::DIALOG)
}

impl NewAgent {
    pub fn harness(&self) -> Option<&Value> {
        self.harnesses.get(self.sel)
    }

    fn default_name(&self) -> String {
        let h = self.harness().and_then(|h| h["name"].as_str()).unwrap_or("agent");
        let dir = std::path::Path::new(self.cwd.text.trim_end_matches('/'))
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let clean: String = dir.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
        if clean.is_empty() { h.to_string() } else { format!("{h}-{clean}") }
    }

    pub fn follow(&mut self) {
        if !self.name.touched {
            let d = self.default_name();
            self.name.set(&d);
        }
    }

    pub fn argv(&self) -> Option<Vec<String>> {
        let h = self.harness()?;
        if h["available"] == false {
            return None;
        }
        let mut argv = vec!["new".to_string(), h["name"].as_str()?.to_string()];
        if self.name.touched && !self.name.text.trim().is_empty() {
            argv.push("--name".into());
            argv.push(self.name.text.trim().to_string());
        }
        let cwd = expand_home(self.cwd.text.trim());
        if !cwd.is_empty() {
            argv.push("--cwd".into());
            argv.push(cwd);
        }
        Some(argv)
    }
}

pub fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~') {
        if rest.is_empty() || rest.starts_with('/') {
            if let Some(home) = std::env::var_os("HOME") {
                return format!("{}{rest}", home.to_string_lossy());
            }
        }
    }
    path.to_string()
}

pub fn tilde(path: &str) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy().to_string();
        if !home.is_empty() && (path == home || path.starts_with(&format!("{home}/"))) {
            return format!("~{}", &path[home.len()..]);
        }
    }
    path.to_string()
}

impl Dialog {
    pub fn key(&mut self, key: &Key) -> Outcome {
        if matches!(key, Key::Esc | Key::Ctrl('c')) {
            return Outcome::Close;
        }
        match self {
            Dialog::Form(f) => match f.key(key) {
                None => Outcome::Stay,
                Some(false) => Outcome::Close,
                Some(true) => match f.build() {
                    Err(_) => Outcome::Stay,
                    Ok(body) => {
                        // Every usage line starts with the command word.
                        let mut argv = body;
                        if f.json && !argv.iter().any(|a| a == "--json") {
                            match argv.iter().position(|a| a == "--") {
                                Some(i) => argv.insert(i, "--json".into()),
                                None => argv.push("--json".into()),
                            }
                        }
                        let tag = format!("cmd:{}", f.command);
                        if f.ask_first {
                            let c = Confirm::new(
                                &format!("Run {}", f.command),
                                vec![format!("bird {} changes or ends something. Run it?", f.command)],
                                argv,
                                "Run",
                                &tag,
                            );
                            Outcome::Next(Box::new(Dialog::Confirm(c)))
                        } else {
                            Outcome::Run { tag, argv }
                        }
                    }
                },
            },
            Dialog::Confirm(c) => match key {
                Key::Left | Key::Right | Key::Tab | Key::BackTab | Key::Char('h') | Key::Char('l') => {
                    c.focus_ok = !c.focus_ok;
                    Outcome::Stay
                }
                Key::Char('n') => Outcome::Close,
                Key::Enter if c.focus_ok => match c.next.take() {
                    Some(next) => Outcome::Next(next),
                    None => Outcome::Run { tag: c.tag.clone(), argv: c.argv.clone() },
                },
                Key::Enter => Outcome::Close,
                _ => Outcome::Stay,
            },
            Dialog::Input(i) => match key {
                Key::Enter => match (i.make)(&i.field.text) {
                    Some(argv) => Outcome::Run { tag: i.tag.clone(), argv },
                    None => Outcome::Stay,
                },
                k => {
                    i.field.edit(k);
                    Outcome::Stay
                }
            },
            Dialog::Answer(a) => match key {
                Key::Up | Key::Char('k') => {
                    a.sel = a.sel.saturating_sub(1);
                    Outcome::Stay
                }
                Key::Down | Key::Char('j') => {
                    if a.sel + 1 < a.options.len() {
                        a.sel += 1;
                    }
                    Outcome::Stay
                }
                Key::Char(c) if c.is_ascii_digit() => match a.options.iter().position(|(n, _)| n == &c.to_string()) {
                    Some(i) => {
                        a.sel = i;
                        Outcome::Stay
                    }
                    None => Outcome::Stay,
                },
                Key::Enter => match a.options.get(a.sel) {
                    Some((n, _)) => Outcome::Run { tag: format!("answer {}", a.name), argv: vec!["answer".into(), a.name.clone(), n.clone()] },
                    None => Outcome::Close,
                },
                _ => Outcome::Stay,
            },
            Dialog::NewAgent(n) => {
                match key {
                    Key::Tab | Key::Down if n.focus != 0 || matches!(key, Key::Tab) => {
                        n.focus = (n.focus + 1) % 5;
                        return Outcome::Stay;
                    }
                    Key::BackTab => {
                        n.focus = (n.focus + 4) % 5;
                        return Outcome::Stay;
                    }
                    _ => {}
                }
                match n.focus {
                    0 => match key {
                        Key::Up | Key::Char('k') => {
                            n.sel = n.sel.saturating_sub(1);
                            n.follow();
                        }
                        Key::Down | Key::Char('j') => {
                            if n.sel + 1 < n.harnesses.len() {
                                n.sel += 1;
                            }
                            n.follow();
                        }
                        Key::Enter => n.focus = 3,
                        _ => {}
                    },
                    1 | 2 => match key {
                        Key::Enter => n.focus = 3,
                        Key::Up => n.focus -= 1,
                        k => {
                            let f = if n.focus == 1 { &mut n.name } else { &mut n.cwd };
                            f.edit(k);
                            if n.focus == 2 {
                                n.follow();
                            }
                        }
                    },
                    3 => match key {
                        Key::Enter => {
                            if let Some(argv) = n.argv() {
                                return Outcome::Run { tag: "new".into(), argv };
                            }
                        }
                        Key::Right => n.focus = 4,
                        Key::Up => n.focus = 2,
                        _ => {}
                    },
                    _ => match key {
                        Key::Enter => return Outcome::Close,
                        Key::Left => n.focus = 3,
                        Key::Up => n.focus = 2,
                        _ => {}
                    },
                }
                Outcome::Stay
            }
        }
    }

    /// Draw over `buf`; returns the cursor when a field has focus.
    pub fn draw(&self, buf: &mut Buffer, ascii: bool) -> Option<(u16, u16)> {
        match self {
            Dialog::Form(f) => f.draw(buf, ascii),
            Dialog::Confirm(c) => {
                let width = 64.min(buf.w.saturating_sub(4));
                let inner_w = width.saturating_sub(4) as usize;
                let mut lines: Vec<String> = Vec::new();
                for b in &c.body {
                    lines.extend(wrap(b, inner_w));
                }
                let cmd = wrap(&format!("runs: {}", shown(&c.argv)), inner_w);
                let h = (lines.len() + cmd.len() + 5) as u16;
                let r = ui::dialog(buf, width, h, &c.title.to_uppercase(), ascii);
                let mut y = r.y;
                for l in &lines {
                    buf.put(r.x, y, l, dstyle(), r.w);
                    y += 1;
                }
                y += 1;
                for l in &cmd {
                    buf.put(r.x, y, l, ddim(), r.w);
                    y += 1;
                }
                let by = r.bottom() - 1;
                let cancel_w = 10;
                let ok_w = crate::width::str_width(&c.ok_label) as u16 + 4;
                let x = r.right().saturating_sub(cancel_w + ok_w + 2);
                ui::button(buf, x, by, &c.ok_label, c.focus_ok);
                ui::button(buf, x + ok_w + 2, by, "Cancel", !c.focus_ok);
                None
            }
            Dialog::Input(i) => {
                let width = 70.min(buf.w.saturating_sub(4));
                let r = ui::dialog(buf, width, 7, &i.title.to_uppercase(), ascii);
                let lw = crate::width::str_width(&i.label) as u16 + 1;
                buf.put(r.x, r.y + 1, &i.label, dstyle(), r.w);
                let cur = i.field.draw(buf, r.x + lw, r.y + 1, r.w.saturating_sub(lw), true);
                let cmd = match (i.make)(&i.field.text) {
                    Some(argv) => format!("runs: {}", shown(&argv)),
                    None => i.hint.clone(),
                };
                buf.put(r.x, r.y + 3, &ui::clip(&cmd, r.w as usize), ddim(), r.w);
                cur
            }
            Dialog::Answer(a) => {
                let width = 64.min(buf.w.saturating_sub(4));
                let inner_w = width.saturating_sub(4) as usize;
                let text = wrap(&a.text, inner_w);
                let h = (text.len() + a.options.len() + 6) as u16;
                let r = ui::dialog(buf, width, h, &format!("ANSWER {}", a.name), ascii);
                let mut y = r.y;
                for l in &text {
                    buf.put(r.x, y, l, dstyle().bold(), r.w);
                    y += 1;
                }
                y += 1;
                for (i, (n, label)) in a.options.iter().enumerate() {
                    let st = if i == a.sel { Style::new(theme::TEXT, theme::SELECT).bold() } else { dstyle() };
                    buf.fill(super::render::Rect::new(r.x, y, r.w, 1), st);
                    if i == a.sel {
                        buf.put(r.x, y, if ascii { ">" } else { "▌" }, Style::new(theme::FOCUS, theme::SELECT), 1);
                    }
                    buf.put(r.x + 2, y, n, Style::new(theme::WAITING, st.bg).bold(), 3);
                    buf.put(r.x + 5, y, label, st, r.w.saturating_sub(5));
                    y += 1;
                }
                if let Some((n, _)) = a.options.get(a.sel) {
                    let argv = vec!["answer".to_string(), a.name.clone(), n.clone()];
                    buf.put(r.x, r.bottom() - 1, &format!("runs: {}", shown(&argv)), ddim(), r.w);
                }
                None
            }
            Dialog::NewAgent(n) => {
                let width = 66.min(buf.w.saturating_sub(4));
                let rows = n.harnesses.len().max(1) as u16;
                let r = ui::dialog(buf, width, rows + 11, "NEW AGENT", ascii);
                let mut cursor = None;
                buf.put(r.x, r.y + 1, "Harness", dstyle(), 10);
                if n.harnesses.is_empty() {
                    buf.put(r.x + 10, r.y + 1, "no enabled harness (Config tab)", ddim(), r.w.saturating_sub(10));
                }
                for (i, h) in n.harnesses.iter().enumerate() {
                    let y = r.y + 1 + i as u16;
                    let avail = h["available"] != false;
                    let sel = i == n.sel;
                    let bg = if sel { if n.focus == 0 { theme::SELECT } else { theme::SELECT_DIM } } else { theme::DIALOG };
                    let st = Style::new(if avail { theme::TEXT } else { theme::DIM }, bg);
                    buf.fill(super::render::Rect::new(r.x + 10, y, r.w.saturating_sub(10), 1), st);
                    if sel && n.focus == 0 {
                        buf.put(r.x + 10, y, if ascii { ">" } else { "▌" }, Style::new(theme::FOCUS, bg), 1);
                    }
                    let name = h["name"].as_str().unwrap_or("");
                    let label = h["label"].as_str().unwrap_or(name);
                    buf.put(r.x + 12, y, name, if sel { st.bold() } else { st }, 12);
                    let extra = if avail { String::new() } else { "  (not on PATH)".into() };
                    buf.put(r.x + 25, y, &format!("{label}{extra}"), Style::new(theme::TEXT2, bg), r.w.saturating_sub(25));
                }
                let y = r.y + rows + 2;
                buf.put(r.x, y, "Name", dstyle(), 10);
                if let Some(c) = n.name.draw(buf, r.x + 10, y, r.w.saturating_sub(10), n.focus == 1) {
                    cursor = Some(c);
                }
                buf.put(r.x, y + 1, "Folder", dstyle(), 10);
                if let Some(c) = n.cwd.draw(buf, r.x + 10, y + 1, r.w.saturating_sub(10), n.focus == 2) {
                    cursor = Some(c);
                }
                let cmd = match n.argv() {
                    Some(argv) => format!("runs: {}", shown(&argv)),
                    None => "pick a harness that is on PATH".into(),
                };
                let mut yy = y + 3;
                for l in wrap(&cmd, r.w as usize).iter().take(2) {
                    buf.put(r.x, yy, l, ddim(), r.w);
                    yy += 1;
                }
                let by = r.bottom() - 1;
                let x = r.right().saturating_sub(22);
                ui::button(buf, x, by, "Start", n.focus == 3);
                ui::button(buf, x + 11, by, "Cancel", n.focus == 4);
                buf.put(r.x, by, "Tab next field", ddim(), 16);
                cursor
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn shown_quotes_what_a_shell_would_split() {
        assert_eq!(shown(&s(&["stop", "a"])), "bird stop a");
        assert_eq!(shown(&s(&["prompt", "a", "--", "hi there"])), "bird prompt a -- 'hi there'");
        assert_eq!(shown(&s(&["x", "it's"])), "bird x 'it'\\''s'");
    }

    #[test]
    fn confirm_starts_on_cancel_and_needs_explicit_ok() {
        let mut d = Dialog::Confirm(Confirm::new("Stop", vec![], s(&["stop", "a"]), "Stop", "stop"));
        assert!(matches!(d.key(&Key::Enter), Outcome::Close), "Enter on the default (Cancel) does nothing");
        let mut d = Dialog::Confirm(Confirm::new("Stop", vec![], s(&["stop", "a"]), "Stop", "stop"));
        d.key(&Key::Left);
        match d.key(&Key::Enter) {
            Outcome::Run { argv, .. } => assert_eq!(argv, s(&["stop", "a"])),
            _ => panic!(),
        }
        let mut c = Confirm::new("Resume", vec![], s(&["resume", "a"]), "Resume", "resume");
        c.next = Some(Box::new(Dialog::Confirm(Confirm::new("Stop first", vec![], s(&["resume", "a", "--stop"]), "Stop and resume", "resume"))));
        let mut d = Dialog::Confirm(c);
        d.key(&Key::Tab);
        assert!(matches!(d.key(&Key::Enter), Outcome::Next(_)));
        assert!(matches!(d.key(&Key::Esc), Outcome::Close));
    }

    #[test]
    fn new_agent_argv_follows_the_fields() {
        let mut n = NewAgent {
            harnesses: vec![json!({"name":"claude","label":"Claude Code","available":true}), json!({"name":"x","available":false})],
            sel: 0,
            name: Field::default(),
            cwd: Field::new("/tmp/proj"),
            focus: 0,
        };
        n.follow();
        assert_eq!(n.name.text, "claude-proj");
        assert_eq!(n.argv().unwrap(), s(&["new", "claude", "--cwd", "/tmp/proj"]));
        n.name.set("mine");
        n.name.touched = true;
        assert_eq!(n.argv().unwrap(), s(&["new", "claude", "--name", "mine", "--cwd", "/tmp/proj"]));
        n.sel = 1;
        assert!(n.argv().is_none(), "unavailable harness cannot start");
    }
}
