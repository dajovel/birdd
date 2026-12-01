//! The Config tab: every setting as an on/off switch or a value, each row
//! naming the exact `bird` command it runs. The rows show what the files
//! say after each change, not what was pressed.

use super::dialog::{Confirm, Dialog, Input};
use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme;
use super::ui::{self, Field};
use super::Action;
use serde_json::Value;

#[derive(Clone, Debug)]
pub enum RowKind {
    Header,
    Toggle { on: bool, muted: bool, argv_on: Vec<String>, argv_off: Vec<String>, ask: bool },
    Value { shown: String, key: String, prefill: String, hint: String },
}

#[derive(Clone, Debug)]
pub struct Row {
    pub label: String,
    pub kind: RowKind,
    pub about: Vec<String>,
}

fn v(words: &[&str]) -> Vec<String> {
    words.iter().map(|s| s.to_string()).collect()
}

fn toggle(label: &str, on: bool, muted: bool, on_argv: &[&str], off_argv: &[&str], about: &[&str]) -> Row {
    Row {
        label: label.into(),
        kind: RowKind::Toggle { on, muted, argv_on: v(on_argv), argv_off: v(off_argv), ask: false },
        about: about.iter().map(|s| s.to_string()).collect(),
    }
}

fn header(label: &str) -> Row {
    Row { label: label.into(), kind: RowKind::Header, about: vec![] }
}

fn value(label: &str, shown: String, key: &str, prefill: String, hint: &str, about: &[&str]) -> Row {
    Row {
        label: label.into(),
        kind: RowKind::Value { shown, key: key.into(), prefill, hint: hint.into() },
        about: about.iter().map(|s| s.to_string()).collect(),
    }
}

/// A config number as typed: `2.0` shows as `2`, `1.5` as `1.5`.
fn number(v: &Value) -> Option<String> {
    if let Some(u) = v.as_u64() {
        return Some(u.to_string());
    }
    let f = v.as_f64()?;
    Some(if f.fract() == 0.0 && f.abs() < 1e15 { format!("{}", f as i64) } else { f.to_string() })
}

/// The rows for `settings` (`bird config --json`) and the harness list.
pub fn rows(s: &Value, harnesses: &[Value]) -> Vec<Row> {
    let b = |p: &str| s.pointer(p) == Some(&Value::Bool(true));
    let ev = |p: &str| s.pointer(p) != Some(&Value::Bool(false));
    let mut out = vec![header("Bird")];
    let mut enabled = toggle(
        "Bird enabled",
        b("/enabled"),
        false,
        &["enable"],
        &["disable"],
        &["Off: nothing new starts (run, new, prompt, attach are refused).", "Agents already running keep running."],
    );
    if let RowKind::Toggle { ask, .. } = &mut enabled.kind {
        *ask = true;
    }
    out.push(enabled);
    out.push(toggle(
        "Show last screen of exited",
        s["show_last_screen"] != false,
        false,
        &["config", "show_last_screen", "on"],
        &["config", "show_last_screen", "off"],
        &["Previews of exited agents show their last screen."],
    ));
    out.push(header("Alerts"));
    let sounds = b("/sounds");
    let notes = b("/notifications");
    out.push(toggle("Sounds", sounds, false, &["config", "sounds", "on"], &["config", "sounds", "off"], &["A system sound when an agent is done (Glass) or waiting (Sosumi)."]));
    out.push(toggle("  on done", ev("/event_switches/sound_events/done"), !sounds, &["config", "sound_events.done", "on"], &["config", "sound_events.done", "off"], &["Play the done sound."]));
    out.push(toggle("  on waiting", ev("/event_switches/sound_events/blocked"), !sounds, &["config", "sound_events.blocked", "on"], &["config", "sound_events.blocked", "off"], &["Play the waiting sound."]));
    out.push(toggle("Notifications", notes, false, &["config", "notifications", "on"], &["config", "notifications", "off"], &["A macOS notification: the agent's name and state, nothing else."]));
    out.push(toggle("  on done", ev("/event_switches/notification_events/done"), !notes, &["config", "notification_events.done", "on"], &["config", "notification_events.done", "off"], &["Notify when an agent is done."]));
    out.push(toggle("  on waiting", ev("/event_switches/notification_events/blocked"), !notes, &["config", "notification_events.blocked", "on"], &["config", "notification_events.blocked", "off"], &["Notify when an agent waits for an answer."]));
    out.push(header("Bot channels"));
    let n = &s["notify"];
    let notify_on = n["enabled"] == true;
    out.push(toggle(
        "Notify (webhook)",
        notify_on,
        false,
        &["notify", "on"],
        &["notify", "off"],
        &["POST to the webhook when an agent waits, finishes, or exits.", "\"on\" is refused until the url is set and the secret file is ok."],
    ));
    let url = if n["url"].is_string() { "set" } else { "unset" };
    out.push(value("  url", url.into(), "notify.url", String::new(), "https://… or off", &["The webhook URL. Never shown here; only set or unset."]));
    let secret = format!("{} ({})", super::dialog::tilde(n["secret_file"].as_str().unwrap_or("")), n["secret"].as_str().unwrap_or("?"));
    out.push(value("  secret file", secret, "notify.secret_file", n["secret_file"].as_str().unwrap_or("").into(), "a 0600 file you own", &["The file that holds the bearer secret (never shown)."]));
    let events = n["events"].as_array().map(|e| e.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default();
    out.push(value("  events", events.clone(), "notify.events", events, "waiting,done,exited,notify", &["Which events are posted."]));
    for (label, key, default, about) in [
        ("  hold (s)", "hold_s", 2, "A state must last this long before it is sent."),
        ("  gap per agent (s)", "agent_gap_s", 10, "At most one POST per agent per this many seconds."),
        ("  per hour", "max_per_hour", 30, "At most this many POSTs an hour in all."),
    ] {
        let cur = number(&n[key]).unwrap_or_else(|| default.to_string());
        out.push(value(label, cur.clone(), &format!("notify.{key}"), cur, "a number", &[about]));
    }
    let g = &s["guard"];
    out.push(toggle(
        "Block Esc from bots",
        g["block_esc"] != false,
        false,
        &["config", "guard.block_esc", "on"],
        &["config", "guard.block_esc", "off"],
        &["On: bird keys Esc and a lone Escape in bird send are refused (blocked).", "Attach (you at the keyboard) is never affected."],
    ));
    out.push(toggle(
        "Refuse raw input mid-turn",
        g["refuse_mid_turn"] != false,
        false,
        &["config", "guard.refuse_mid_turn", "on"],
        &["config", "guard.refuse_mid_turn", "off"],
        &["On: bird send and bird keys to an agent that is working are refused (busy).", "A question can still be navigated; prompts were already gated."],
    ));
    let inbox_on = b("/inbox/enabled");
    out.push(toggle("Inbox", inbox_on, false, &["inbox", "on"], &["inbox", "off"], &["Keep a numbered local record of what happened.", "Off keeps the entries already there."]));
    let max = s.pointer("/inbox/max_entries").and_then(Value::as_u64).map(|x| x.to_string()).unwrap_or_default();
    out.push(value("  max entries", max.clone(), "inbox.max_entries", max, "10 to 100000", &["Keep the newest N entries."]));
    out.push(header("Harnesses"));
    for h in harnesses {
        let name = h["name"].as_str().unwrap_or("");
        let label = h["label"].as_str().unwrap_or(name);
        let mut row = toggle(
            &format!("  {name:<8} {label}"),
            h["enabled"] != false,
            false,
            &["harness", "enable", name],
            &["harness", "disable", name],
            &["Offered by n (new agent). Off hides it; running agents keep running."],
        );
        if h["available"] == false {
            row.about.push("Not found on PATH right now.".into());
        }
        out.push(row);
    }
    out.push(header("Agent hooks"));
    for (kind, label) in [("claude", "Claude"), ("codex", "Codex"), ("grok", "Grok")] {
        let st = &s["hooks_status"][kind];
        let file = super::dialog::tilde(st["file"].as_str().unwrap_or(""));
        let mut row = toggle(
            &format!("  {kind:<8} {label} hooks"),
            st["on"] == true,
            false,
            &["hooks", "on", kind],
            &["hooks", "off", kind],
            &[
                "Off by default. On adds Bird's hook entries to the agent's own config (a backup is kept); off removes only Bird's entries.",
                "With hooks, a finished turn is confirmed (done_by hook) instead of guessed from the screen.",
            ],
        );
        if !file.is_empty() {
            row.about.push(format!("File: {file}"));
        }
        if st["missing"].as_array().is_some_and(|m| !m.is_empty()) && st["on"] == true {
            row.about.push("Some events are missing: turn it off and on again.".into());
        }
        if let RowKind::Toggle { ask, .. } = &mut row.kind {
            *ask = true;
        }
        out.push(row);
    }
    out.push(header("This app"));
    let t = &s["tui"];
    out.push(toggle("  Mouse", t["mouse"] == true, false, &["config", "tui.mouse", "on"], &["config", "tui.mouse", "off"], &["Click tabs and rows, scroll lists.", "Off keeps the terminal's own text selection."]));
    out.push(toggle("  ASCII glyphs", t["ascii"] == true, false, &["config", "tui.ascii", "on"], &["config", "tui.ascii", "off"], &["* ! + o x instead of ● ◆ ✓ ○ ✕, and ASCII boxes."]));
    out.push(toggle("  Motion", t["motion"] == true, false, &["config", "tui.motion", "on"], &["config", "tui.motion", "off"], &["Off: nothing moves by itself. On: the working dot dims and brightens once a second."]));
    let rendered = t["attach"] != "passthrough";
    out.push(toggle(
        "  Attach inside the app",
        rendered,
        false,
        &["config", "tui.attach", "rendered"],
        &["config", "tui.attach", "passthrough"],
        &["On: the attached agent is drawn under a top bar that names it.", "Off: the whole terminal goes to the agent, exactly like bird attach."],
    ));
    out.push(toggle(
        "  Agents › state labels as words",
        t["labels"] != "shapes",
        false,
        &["config", "tui.labels", "words"],
        &["config", "tui.labels", "shapes"],
        &["On: waiting, idle, done… beside each agent.", "Off: only the coloured shapes (◆ ● ○ ✓ ✕)."],
    ));
    let leader = t["leader"].as_str().unwrap_or("C-]").to_string();
    out.push(value("  attach leader", leader.clone(), "tui.leader", leader, "a Ctrl key: C-] (default), C-b, C-a, ...", &["The key that starts leader commands while attached and in the split view: leader d detaches, leader ? lists the rest. Not Ctrl-C, Ctrl-D, Enter, Esc, Tab, or a plain key."]));
    out
}

#[derive(Default)]
pub struct Settings {
    pub sel: usize,
    pub banner: bool,
    pub hit: std::cell::Cell<(Rect, usize)>,
}

impl Settings {
    pub fn first_row(rows: &[Row]) -> usize {
        rows.iter().position(|r| !matches!(r.kind, RowKind::Header)).unwrap_or(0)
    }

    fn step(&mut self, rows: &[Row], d: isize) {
        let n = rows.len() as isize;
        let mut at = self.sel as isize;
        loop {
            at += d;
            if at < 0 || at >= n {
                return;
            }
            if !matches!(rows[at as usize].kind, RowKind::Header) {
                self.sel = at as usize;
                return;
            }
        }
    }

    pub fn footer() -> Vec<(&'static str, &'static str)> {
        vec![("Space", "toggle"), ("Enter", "edit"), ("Tab", "birdd menu"), ("?", "keys")]
    }

    pub fn help() -> Vec<(&'static str, &'static str)> {
        vec![
            ("↑ ↓ / k j", "move"),
            ("Space / Enter", "flip a switch"),
            ("Enter", "edit a value"),
        ]
    }

    pub fn key(&mut self, key: &Key, rows: &[Row]) -> Action {
        if matches!(rows.get(self.sel).map(|r| &r.kind), Some(RowKind::Header) | None) {
            self.sel = Self::first_row(rows);
        }
        match key {
            Key::Up | Key::Char('k') => self.step(rows, -1),
            Key::Down | Key::Char('j') => self.step(rows, 1),
            Key::Char('g') | Key::Home => self.sel = Self::first_row(rows),
            Key::Char('G') | Key::End => {
                self.sel = rows.len().saturating_sub(1);
            }
            Key::Char(' ') | Key::Enter => {
                let Some(row) = rows.get(self.sel) else {
                    return Action::None;
                };
                match &row.kind {
                    RowKind::Toggle { on, argv_on, argv_off, ask, .. } => {
                        let argv = if *on { argv_off.clone() } else { argv_on.clone() };
                        if *ask {
                            let word = if *on { "Disable" } else { "Enable" };
                            let what = if row.label == "Bird enabled" { "Bird".to_string() } else { row.label.split_whitespace().skip(1).collect::<Vec<_>>().join(" ") };
                            let body = vec![format!("{word} {what}?"), row.about.join(" ")];
                            return Action::Dialog(Dialog::Confirm(Confirm::new(&format!("{word} {what}"), body, argv, word, "config")));
                        }
                        return Action::Run { tag: "config".into(), argv };
                    }
                    RowKind::Value { key: k, prefill, hint, .. } => {
                        let k = k.clone();
                        return Action::Dialog(Dialog::Input(Input {
                            title: format!("Set {}", row.label.trim()),
                            label: "Value".into(),
                            field: Field::new(prefill),
                            make: Box::new(move |t: &str| {
                                let t = t.trim();
                                (!t.is_empty()).then(|| vec!["config".into(), k.clone(), t.to_string()])
                            }),
                            tag: "config".into(),
                            hint: hint.clone(),
                        }));
                    }
                    RowKind::Header => {}
                }
            }
            _ => return Action::None,
        }
        Action::Redraw
    }

    /// The settings list on the left, the selected row's detail on the right.
    pub fn layout(body: Rect) -> (Rect, Rect) {
        let lw = (body.w * 52 / 100).clamp(40, 60).min(body.w.saturating_sub(24));
        (Rect::new(body.x, body.y, lw, body.h), Rect::new(body.x + lw, body.y, body.w - lw, body.h))
    }

    pub fn draw(&self, buf: &mut Buffer, body: Rect, rows: &[Row], enabled: bool, ascii: bool) {
        let mut body = body;
        if !enabled {
            let line = "Bird is off: Agents and Commands are read-only. Turn \"Bird enabled\" on to start agents.";
            buf.put(body.x + 1, body.y, &ui::clip(line, body.w as usize - 2), Style::new(theme::WAITING, theme::SURFACE).bold(), body.w - 2);
            body = Rect::new(body.x, body.y + 1, body.w, body.h - 1);
        }
        let (l, r) = Self::layout(body);
        ui::draw_box(buf, l, "SETTINGS", true, ascii);
        let h = l.h.saturating_sub(2) as usize;
        let top = if self.sel >= h { self.sel + 1 - h } else { 0 };
        let iw = l.w.saturating_sub(2);
        self.hit.set((Rect::new(l.x + 1, l.y + 1, iw, h as u16), top));
        let tx = l.right().saturating_sub(10);
        for (i, row) in rows.iter().enumerate().skip(top).take(h) {
            let y = l.y + 1 + (i - top) as u16;
            match &row.kind {
                RowKind::Header => {
                    buf.put(l.x + 2, y, &row.label, theme::text2().bold(), iw);
                }
                RowKind::Toggle { on, muted, .. } => {
                    let st = if *muted { theme::dim() } else { theme::base() };
                    let mut label = row.label.clone();
                    if *muted {
                        label = format!("{label}  (off above)");
                    }
                    buf.put(l.x + 2, y, &ui::clip(&label, (tx - l.x - 3) as usize), st, tx - l.x - 3);
                    ui::toggle(buf, tx, y, *on, *muted, ascii, theme::base());
                }
                RowKind::Value { shown, .. } => {
                    buf.put(l.x + 2, y, &row.label, theme::base(), iw);
                    let vx = l.x + 24;
                    buf.put(vx, y, &ui::clip(shown, (l.right() - vx - 2) as usize), theme::text2(), l.right() - vx - 2);
                }
            }
            if i == self.sel {
                ui::select_row(buf, l.x + 1, y, iw, true, ascii);
            }
        }
        // The detail of the selected row.
        let title = rows.get(self.sel).map(|r| r.label.trim().to_string()).unwrap_or_default();
        ui::draw_box(buf, r, &title, false, ascii);
        let Some(row) = rows.get(self.sel) else {
            return;
        };
        let x = r.x + 2;
        let w = r.w.saturating_sub(4);
        let mut y = r.y + 1;
        for a in &row.about {
            for line in super::cmds_wrap(a, w as usize) {
                buf.put(x, y, &line, theme::base(), w);
                y += 1;
            }
        }
        y += 1;
        let runs = match &row.kind {
            RowKind::Toggle { on, argv_on, argv_off, .. } => {
                buf.put(x, y, if *on { "now: on" } else { "now: off" }, theme::text2(), w);
                y += 1;
                Some(super::dialog::shown(if *on { argv_off } else { argv_on }))
            }
            RowKind::Value { shown, key, .. } => {
                buf.put(x, y, &format!("now: {shown}"), theme::text2(), w);
                y += 1;
                Some(format!("bird config {key} VALUE"))
            }
            RowKind::Header => None,
        };
        if let Some(cmd) = runs {
            let line = format!("runs: {cmd}");
            for l in super::cmds_wrap(&line, w as usize) {
                buf.put(x, y, &l, Style::new(theme::MATCH, theme::SURFACE), w);
                y += 1;
            }
        }
        let hint = match &row.kind {
            RowKind::Toggle { .. } => "Space toggles.",
            RowKind::Value { .. } => "Enter edits.",
            RowKind::Header => "",
        };
        buf.put(x, r.bottom() - 2, hint, theme::dim(), w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hook_rows_are_off_by_default_and_ask_first() {
        let s = serde_json::json!({"enabled": true, "hooks_status": {"claude": {"on": true, "missing": [], "file": "/x/settings.json"}}});
        let rows = rows(&s, &[]);
        let find = |k: &str| rows.iter().find(|r| r.label.trim_start().starts_with(k)).unwrap().clone();
        for kind in ["claude", "codex", "grok"] {
            let row = find(kind);
            match &row.kind {
                RowKind::Toggle { on, ask, argv_on, argv_off, .. } => {
                    assert_eq!(*on, kind == "claude", "{kind}");
                    assert!(*ask, "{kind} asks first");
                    assert_eq!(argv_on, &vec!["hooks".to_string(), "on".into(), kind.into()]);
                    assert_eq!(argv_off, &vec!["hooks".to_string(), "off".into(), kind.into()]);
                }
                _ => panic!("{kind} is a switch"),
            }
        }
    }

    #[test]
    fn notify_numbers_show_floats_and_defaults_and_home_as_tilde() {
        let home = std::env::var("HOME").unwrap_or_default();
        let s = serde_json::json!({"notify": {"hold_s": 2.0, "secret_file": format!("{home}/.config/birdd/webhook-secret"), "secret": "ok"}});
        let rows = rows(&s, &[]);
        let shown = |label: &str| match &rows.iter().find(|r| r.label == label).unwrap().kind {
            RowKind::Value { shown, .. } => shown.clone(),
            _ => panic!(),
        };
        assert_eq!(shown("  hold (s)"), "2");
        assert_eq!(shown("  gap per agent (s)"), "10");
        assert_eq!(shown("  per hour"), "30");
        if !home.is_empty() {
            assert_eq!(shown("  secret file"), "~/.config/birdd/webhook-secret (ok)");
        }
    }

    #[test]
    fn rows_cover_every_setting_and_name_their_commands() {
        let s = json!({"enabled": true, "sounds": false, "notifications": true, "show_last_screen": true,
            "notify": {"enabled": false, "url": null, "secret_file": "/x", "secret": "missing", "events": ["waiting"], "hold_s": 2, "agent_gap_s": 10, "max_per_hour": 30},
            "inbox": {"enabled": true, "max_entries": 1000}, "tui": {"mouse": false, "ascii": false, "motion": false, "leader": "C-]"}});
        let h = vec![json!({"name": "claude", "label": "Claude Code", "enabled": true}), json!({"name": "codex", "enabled": false})];
        let rows = rows(&s, &h);
        let labels: Vec<String> = rows.iter().map(|r| r.label.trim().to_string()).collect();
        for want in ["Bird enabled", "Show last screen of exited", "Sounds", "Notifications", "Notify (webhook)", "Inbox", "Mouse", "ASCII glyphs", "Motion", "url", "max entries", "attach leader"] {
            assert!(labels.iter().any(|l| l == want), "{want}");
        }
        let codex = rows.iter().find(|r| r.label.contains("codex")).unwrap();
        match &codex.kind {
            RowKind::Toggle { on, argv_on, .. } => {
                assert!(!on);
                assert_eq!(argv_on, &v(&["harness", "enable", "codex"]));
            }
            _ => panic!(),
        }
        // Sounds off: its per-event switches are muted.
        let sub = rows.iter().filter(|r| r.label == "  on done").next().unwrap();
        assert!(matches!(sub.kind, RowKind::Toggle { muted: true, .. }));
        let url = rows.iter().find(|r| r.label.trim() == "url").unwrap();
        assert!(matches!(&url.kind, RowKind::Value { shown, .. } if shown == "unset"));
    }

    #[test]
    fn space_runs_the_flip_and_enable_asks_first() {
        let s = json!({"enabled": true, "tui": {}});
        let rows = rows(&s, &[]);
        let mut st = Settings::default();
        st.sel = Settings::first_row(&rows);
        assert!(matches!(st.key(&Key::Char(' '), &rows), Action::Dialog(Dialog::Confirm(_))));
        st.key(&Key::Down, &rows);
        match st.key(&Key::Char(' '), &rows) {
            Action::Run { argv, .. } => assert_eq!(argv, v(&["config", "show_last_screen", "off"])),
            _ => panic!(),
        }
    }
}
