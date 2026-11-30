//! Forms built from a command's usage lines.
//!
//! A small grammar: `<x>` or `NAME` is a required text field, `[--flag]` a
//! toggle, `[--flag VALUE]` an optional text field, `a|b|c` a choice,
//! `X...` takes several words, a lowercase word is a fixed subcommand, and
//! `--json` is left to the app. Anything the grammar does not cover goes in
//! the "extra arguments" field.

use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme;
use super::ui::{self, Field};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Literal(String),
    Text { flag: Option<String>, required: bool, multi: bool, repeat: bool },
    Toggle { flag: String },
    Choice { flag: Option<String>, options: Vec<String>, required: bool },
}

#[derive(Clone, Debug)]
pub struct FormField {
    pub label: String,
    pub kind: Kind,
    pub value: Field,
    pub on: bool,
    pub choice: usize,
    pub hint: String,
}

impl FormField {
    fn new(label: &str, kind: Kind, hint: &str) -> Self {
        Self { label: label.into(), kind, value: Field::default(), on: false, choice: 0, hint: hint.into() }
    }
    pub fn editable(&self) -> bool {
        !matches!(self.kind, Kind::Literal(_))
    }
    /// Takes a pane name or id (offered the selected agent).
    pub fn wants_pane(&self) -> bool {
        matches!(self.label.as_str(), "<name>" | "<id|name>" | "<old>" | "<agent>")
            || (self.label == "--agent NAME")
    }
}

/// Split a usage line into tokens, keeping `[ ... ]` groups whole.
fn tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0;
    for ch in line.chars() {
        match ch {
            '[' => {
                depth += 1;
                cur.push(ch);
            }
            ']' => {
                depth -= 1;
                cur.push(ch);
            }
            ' ' if depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn is_placeholder(t: &str) -> bool {
    let t = t.trim_end_matches("...");
    (t.starts_with('<') && t.ends_with('>')) || (t.chars().any(|c| c.is_ascii_uppercase()) && t.chars().all(|c| c.is_ascii_uppercase() || "_=|".contains(c) || c.is_ascii_digit()))
}

/// Parse one usage line (without the leading `bird`) into fields.
pub fn parse(line: &str) -> Vec<FormField> {
    let line = line.strip_prefix("bird ").unwrap_or(line);
    let toks = tokens(line);
    let mut out: Vec<FormField> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i].as_str();
        i += 1;
        if t == "--json" || t == "[--json]" {
            continue;
        }
        if let Some(inner) = t.strip_prefix('[') {
            let repeat = inner.ends_with("]...");
            let inner = inner.trim_end_matches("...").trim_end_matches(']');
            for alt in inner.split(" | ") {
                let parts: Vec<&str> = alt.split_whitespace().collect();
                let mut j = 0;
                while j < parts.len() {
                    let p = parts[j];
                    if p == "--json" {
                        j += 1;
                        continue;
                    }
                    if p.starts_with("--") {
                        match parts.get(j + 1) {
                            Some(v) if !v.starts_with("--") => {
                                let v = *v;
                                let label = format!("{p} {v}");
                                if v.contains('|') && !is_placeholder(v) {
                                    let mut options = vec![String::new()];
                                    options.extend(v.split('|').map(String::from));
                                    out.push(FormField::new(&label, Kind::Choice { flag: Some(p.into()), options, required: false }, ""));
                                } else {
                                    let multi = v.ends_with("...");
                                    let hint = if is_placeholder(v) { String::new() } else { format!("e.g. {v}") };
                                    out.push(FormField::new(&label, Kind::Text { flag: Some(p.into()), required: false, multi: multi || repeat, repeat }, &hint));
                                }
                                j += 2;
                            }
                            _ => {
                                out.push(FormField::new(p, Kind::Toggle { flag: p.into() }, ""));
                                j += 1;
                            }
                        }
                    } else {
                        let multi = p.ends_with("...");
                        out.push(FormField::new(p, Kind::Text { flag: None, required: false, multi: multi || after_dd && multi, repeat: false }, ""));
                        j += 1;
                    }
                }
            }
            continue;
        }
        if t == "--" {
            out.push(FormField::new("--", Kind::Literal("--".into()), ""));
            after_dd = true;
            continue;
        }
        if t.starts_with("--") {
            match toks.get(i) {
                Some(v) if !v.starts_with("--") && !v.starts_with('[') && (is_placeholder(v) || v.contains('|')) => {
                    let v = v.clone();
                    i += 1;
                    let label = format!("{t} {v}");
                    if v.contains('|') && !v.starts_with('<') {
                        let options = v.split('|').map(String::from).collect();
                        out.push(FormField::new(&label, Kind::Choice { flag: Some(t.into()), options, required: true }, ""));
                    } else {
                        out.push(FormField::new(&label, Kind::Text { flag: Some(t.into()), required: true, multi: false, repeat: false }, ""));
                    }
                }
                _ => out.push(FormField::new(t, Kind::Literal(t.into()), "")),
            }
            continue;
        }
        let multi = t.ends_with("...");
        let bare = t.trim_end_matches("...");
        if bare.contains('|') && !is_placeholder(bare) {
            let inner = bare.trim_start_matches('<').trim_end_matches('>');
            if inner.split('|').all(|o| !is_placeholder(o)) {
                out.push(FormField::new(t, Kind::Choice { flag: None, options: inner.split('|').map(String::from).collect(), required: true }, ""));
                continue;
            }
        }
        if is_placeholder(bare) || bare.contains('|') {
            let hint = if bare.contains('|') { bare.trim_matches(|c| c == '<' || c == '>').replace('|', " or ") } else { String::new() };
            let mut f = FormField::new(t, Kind::Text { flag: None, required: true, multi, repeat: false }, &hint);
            if after_dd && !multi {
                f.hint = "taken as is".into();
            }
            out.push(f);
            continue;
        }
        if bare.contains(',') {
            let mut f = FormField::new("value", Kind::Text { flag: None, required: true, multi: false, repeat: false }, "");
            f.value = Field::new(bare);
            out.push(f);
            continue;
        }
        out.push(FormField::new(t, Kind::Literal(t.into()), ""));
    }
    out
}

/// Split on spaces, honoring simple single and double quotes.
pub fn split_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for ch in text.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                any = true;
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() || any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    out
}

/// The argv the fields make (without `bird`), or the first missing field.
pub fn argv(name_words: &[&str], fields: &[FormField], extra: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let _ = name_words;
    for f in fields {
        match &f.kind {
            Kind::Literal(l) => out.push(l.clone()),
            Kind::Toggle { flag } => {
                if f.on {
                    out.push(flag.clone());
                }
            }
            Kind::Choice { flag, options, required } => {
                let v = options.get(f.choice).cloned().unwrap_or_default();
                if v.is_empty() {
                    if *required {
                        return Err(format!("pick {}", f.label));
                    }
                    continue;
                }
                if let Some(flag) = flag {
                    out.push(flag.clone());
                }
                out.push(v);
            }
            Kind::Text { flag, required, multi, repeat } => {
                let text = f.value.text.trim();
                if text.is_empty() {
                    if *required {
                        return Err(format!("fill in {}", f.label));
                    }
                    continue;
                }
                let words = if *multi { split_words(text) } else { vec![f.value.text.clone()] };
                match flag {
                    Some(flag) if *repeat => {
                        for w in words {
                            out.push(flag.clone());
                            out.push(w);
                        }
                    }
                    Some(flag) => {
                        out.push(flag.clone());
                        out.extend(words);
                    }
                    None => out.extend(words),
                }
            }
        }
    }
    let extra = split_words(extra);
    if !extra.is_empty() {
        // Extra words go before a `--`, so they stay flags.
        match out.iter().position(|a| a == "--") {
            Some(i) => {
                for (k, w) in extra.into_iter().enumerate() {
                    out.insert(i + k, w);
                }
            }
            None => out.extend(extra),
        }
    }
    Ok(out)
}

pub struct Form {
    pub command: String,
    pub usages: Vec<String>,
    pub variant: usize,
    pub fields: Vec<FormField>,
    pub extra: Field,
    pub json: bool,
    /// Index into the focus list: variant chooser (when several), fields,
    /// extra, JSON toggle, Run, Cancel.
    pub focus: usize,
    pub ask_first: bool,
    pub pane: Option<String>,
    pub harness: Option<String>,
}

impl Form {
    pub fn new(command: &str, usages: Vec<String>, ask_first: bool, pane: Option<String>, harness: Option<String>) -> Self {
        let mut f = Self {
            command: command.into(),
            usages,
            variant: 0,
            fields: Vec::new(),
            extra: Field::default(),
            json: true,
            focus: 0,
            ask_first,
            pane,
            harness,
        };
        f.load();
        f.focus = f.first_editable();
        f
    }

    fn load(&mut self) {
        let line = self.usages.get(self.variant).cloned().unwrap_or_default();
        self.fields = parse(&line);
        for fld in &mut self.fields {
            if fld.wants_pane() {
                if let Some(p) = &self.pane {
                    fld.value = Field::new(p);
                }
            }
            if fld.label == "<harness>" {
                if let Some(h) = &self.harness {
                    fld.value = Field::new(h);
                }
            }
        }
    }

    fn chooser(&self) -> usize {
        usize::from(self.usages.len() > 1)
    }

    /// Focus slots: [variant?] fields... extra json run cancel.
    fn slots(&self) -> usize {
        self.chooser() + self.fields.len() + 4
    }

    fn first_editable(&self) -> usize {
        self.fields.iter().position(|f| f.editable()).map(|i| i + self.chooser()).unwrap_or(self.chooser() + self.fields.len())
    }

    fn field_at(&self, focus: usize) -> Option<usize> {
        let c = self.chooser();
        (focus >= c && focus < c + self.fields.len()).then(|| focus - c)
    }

    pub fn build(&self) -> Result<Vec<String>, String> {
        let mut argv: Vec<String> = Vec::new();
        let body = argv_of(&self.fields, &self.extra.text)?;
        argv.extend(body);
        Ok(argv)
    }

    fn step(&mut self, d: isize) {
        let n = self.slots() as isize;
        let mut at = self.focus as isize;
        for _ in 0..n {
            at = (at + d + n) % n;
            match self.field_at(at as usize) {
                Some(i) if !self.fields[i].editable() => continue,
                _ => break,
            }
        }
        self.focus = at as usize;
    }

    pub fn run_slot(&self) -> usize {
        self.chooser() + self.fields.len() + 2
    }

    /// Returns Some(true) to run, Some(false) to close, None to stay.
    pub fn key(&mut self, key: &Key) -> Option<bool> {
        let c = self.chooser();
        let extra_slot = c + self.fields.len();
        let json_slot = extra_slot + 1;
        let run = extra_slot + 2;
        let cancel = extra_slot + 3;
        match key {
            Key::Tab | Key::Down => {
                self.step(1);
                return None;
            }
            Key::BackTab | Key::Up => {
                self.step(-1);
                return None;
            }
            _ => {}
        }
        if c == 1 && self.focus == 0 {
            match key {
                Key::Left | Key::Char('h') => {
                    self.variant = (self.variant + self.usages.len() - 1) % self.usages.len();
                    self.load();
                }
                Key::Right | Key::Char('l') | Key::Char(' ') => {
                    self.variant = (self.variant + 1) % self.usages.len();
                    self.load();
                }
                Key::Enter => self.step(1),
                _ => {}
            }
            return None;
        }
        if let Some(i) = self.field_at(self.focus) {
            let f = &mut self.fields[i];
            match (&f.kind, key) {
                (Kind::Toggle { .. }, Key::Char(' ')) | (Kind::Toggle { .. }, Key::Enter) => f.on = !f.on,
                (Kind::Choice { options, .. }, Key::Left) | (Kind::Choice { options, .. }, Key::Char('h')) => {
                    f.choice = (f.choice + options.len() - 1) % options.len();
                }
                (Kind::Choice { options, .. }, Key::Right) | (Kind::Choice { options, .. }, Key::Char('l')) | (Kind::Choice { options, .. }, Key::Char(' ')) => {
                    f.choice = (f.choice + 1) % options.len();
                }
                (Kind::Text { .. }, Key::Enter) => self.focus = run,
                (Kind::Text { .. }, k) => {
                    f.value.edit(k);
                }
                (_, Key::Enter) => self.step(1),
                _ => {}
            }
            return None;
        }
        match self.focus {
            f if f == extra_slot => match key {
                Key::Enter => self.focus = run,
                k => {
                    self.extra.edit(k);
                }
            },
            f if f == json_slot => {
                if matches!(key, Key::Char(' ') | Key::Enter) {
                    self.json = !self.json;
                }
            }
            f if f == run => match key {
                Key::Enter => return Some(true),
                Key::Right => self.focus = cancel,
                _ => {}
            },
            _ => match key {
                Key::Enter => return Some(false),
                Key::Left => self.focus = run,
                _ => {}
            },
        }
        None
    }

    pub fn draw(&self, buf: &mut Buffer, ascii: bool) -> Option<(u16, u16)> {
        let h = (self.fields.iter().filter(|f| f.editable()).count() + self.chooser() * 2 + 10) as u16;
        let r = ui::dialog(buf, 78, h, &format!("RUN {}", self.command.to_uppercase()), ascii);
        let ds = Style::new(theme::TEXT, theme::DIALOG);
        let dd = Style::new(theme::DIM, theme::DIALOG);
        let mut y = r.y;
        let mut cursor = None;
        let lw = 22u16;
        let c = self.chooser();
        if c == 1 {
            let focused = self.focus == 0;
            buf.put(r.x, y, "Form", ds, lw);
            let text = format!("{} {} {}", if ascii { "<" } else { "◂" }, self.usages[self.variant].trim_start_matches("bird "), if ascii { ">" } else { "▸" });
            let st = if focused { Style::new(theme::FOCUS, theme::DIALOG).bold() } else { ds };
            buf.put(r.x + lw, y, &ui::clip(&text, (r.w - lw) as usize), st, r.w - lw);
            y += 2;
        }
        for (i, f) in self.fields.iter().enumerate() {
            if !f.editable() {
                continue;
            }
            let focused = self.focus == i + c;
            let label_st = if focused { ds.bold() } else { ds };
            buf.put(r.x, y, &ui::clip(&f.label, lw as usize - 1), label_st, lw - 1);
            let vx = r.x + lw;
            let vw = r.w.saturating_sub(lw);
            match &f.kind {
                Kind::Toggle { .. } => {
                    ui::toggle(buf, vx, y, f.on, false, ascii, Style::new(theme::TEXT, theme::DIALOG));
                    if focused {
                        buf.put(vx + 8, y, "Space toggles", dd, 14);
                    }
                }
                Kind::Choice { options, .. } => {
                    let mut x = vx;
                    for (k, o) in options.iter().enumerate() {
                        let shown = if o.is_empty() { "(none)" } else { o.as_str() };
                        let st = if k == f.choice {
                            if focused { theme::focus_block() } else { Style::new(theme::TEXT, theme::SELECT).bold() }
                        } else {
                            dd
                        };
                        x += buf.put(x, y, &format!(" {shown} "), st, r.right().saturating_sub(x));
                        x += 1;
                    }
                }
                Kind::Text { .. } => {
                    let fw = vw.min(44);
                    if let Some(cur) = f.value.draw(buf, vx, y, fw, focused) {
                        cursor = Some(cur);
                    }
                    if !f.hint.is_empty() && vw > fw + 2 {
                        buf.put(vx + fw + 1, y, &ui::clip(&f.hint, (vw - fw - 1) as usize), dd, vw - fw - 1);
                    }
                }
                Kind::Literal(_) => {}
            }
            y += 1;
        }
        let extra_slot = c + self.fields.len();
        buf.put(r.x, y, "extra arguments", if self.focus == extra_slot { ds.bold() } else { ds }, lw);
        if let Some(cur) = self.extra.draw(buf, r.x + lw, y, r.w.saturating_sub(lw).min(44), self.focus == extra_slot) {
            cursor = Some(cur);
        }
        y += 1;
        buf.put(r.x, y, "JSON output", if self.focus == extra_slot + 1 { ds.bold() } else { ds }, lw);
        ui::toggle(buf, r.x + lw, y, self.json, false, ascii, Style::new(theme::TEXT, theme::DIALOG));
        y += 2;
        let line = match self.build() {
            Ok(mut argv) => {
                if self.json && !argv.iter().any(|a| a == "--json") {
                    match argv.iter().position(|a| a == "--") {
                        Some(i) => argv.insert(i, "--json".into()),
                        None => argv.push("--json".into()),
                    }
                }
                format!("runs: {}", super::dialog::shown(&argv))
            }
            Err(e) => e,
        };
        let mut yy = y;
        for chunk in wrap_chars(&line, r.w as usize).into_iter().take(2) {
            buf.put(r.x, yy, &chunk, dd, r.w);
            yy += 1;
        }
        let by = r.bottom() - 1;
        let run_label = if self.ask_first { "Run… (asks)" } else { "Run" };
        let x = r.right().saturating_sub(30);
        let n = ui::button(buf, x, by, run_label, self.focus == extra_slot + 2);
        ui::button(buf, x + n + 2, by, "Cancel", self.focus == extra_slot + 3);
        buf.put(r.x, by, "Tab next field", dd, 16);
        let _ = Rect::default();
        cursor
    }
}

fn argv_of(fields: &[FormField], extra: &str) -> Result<Vec<String>, String> {
    argv(&[], fields, extra)
}

fn wrap_chars(text: &str, w: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(w.max(1)).map(|c| c.iter().collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str) -> Vec<Kind> {
        parse(line).into_iter().map(|f| f.kind).collect()
    }

    #[test]
    fn every_usage_line_of_the_table_parses_and_builds() {
        let help = crate::cli::help_json();
        for c in help["commands"].as_array().unwrap() {
            for u in c["usage"].as_array().unwrap() {
                let u = u.as_str().unwrap();
                let mut fields = parse(u);
                assert!(!fields.is_empty() || u.split_whitespace().count() <= 2, "{u}");
                // Fill every required field; the argv must then build.
                for f in &mut fields {
                    if let Kind::Text { required: true, .. } = f.kind {
                        if f.value.text.is_empty() {
                            f.value = Field::new("x");
                        }
                    }
                }
                let argv = argv(&[], &fields, "").unwrap_or_else(|e| panic!("{u}: {e}"));
                let words: Vec<&str> = u.split_whitespace().skip(1).collect();
                // The first literal word of the line is the command itself.
                assert_eq!(argv.first().map(String::as_str), words.first().copied().filter(|w| !w.starts_with('<') && !w.starts_with('[') && !w.contains('|') && !w.chars().any(|c| c.is_ascii_uppercase())), "{u}: {argv:?}");
            }
        }
    }

    #[test]
    fn grammar_pieces() {
        let f = parse("bird new <harness> [--name NAME] [--cwd PATH] [--json]");
        assert_eq!(f.len(), 4);
        assert_eq!(f[0].kind, Kind::Literal("new".into()));
        assert!(matches!(f[1].kind, Kind::Text { flag: None, required: true, .. }));
        assert!(matches!(&f[2].kind, Kind::Text { flag: Some(x), required: false, .. } if x == "--name"));
        assert_eq!(
            kinds("bird inbox on|off|status [--json]")[1],
            Kind::Choice { flag: None, options: vec!["on".into(), "off".into(), "status".into()], required: true }
        );
        assert!(matches!(&kinds("bird read <name> [--history]")[2], Kind::Toggle { flag } if flag == "--history"));
        assert!(matches!(&kinds("bird answer <name> <number|label> [--until idle|waiting]")[3], Kind::Choice { required: false, .. }));
        assert!(matches!(&kinds("bird keys <name> <KEY>...")[2], Kind::Text { multi: true, .. }));
        let env = parse("bird harness add <name> --command CMD [--env K=V]...");
        assert!(matches!(&env[3].kind, Kind::Text { flag: Some(x), required: true, .. } if x == "--command"));
        assert!(matches!(&env[4].kind, Kind::Text { repeat: true, .. }));
    }

    #[test]
    fn argv_building() {
        let mut f = parse("bird prompt <name> [--wait] [--until STATE] [--timeout 60s] -- <text>");
        assert_eq!(argv(&[], &f, ""), Err("fill in <name>".into()));
        f[1].value = Field::new("a");
        f[2].on = true;
        f[6].value = Field::new("hello there --json");
        assert_eq!(argv(&[], &f, "--x"), Ok(["prompt", "a", "--wait", "--x", "--", "hello there --json"].iter().map(|s| s.to_string()).collect()));
        let mut e = parse("bird harness edit <name> [--env K=V]...");
        e[2].value = Field::new("pi");
        e[3].value = Field::new("A=1 'B=two words'");
        let got = argv(&[], &e, "").unwrap();
        assert_eq!(got, ["harness", "edit", "pi", "--env", "A=1", "--env", "B=two words"].map(String::from).to_vec());
        assert_eq!(split_words("a 'b c' \"d\" ''"), vec!["a", "b c", "d", ""]);
    }
}
