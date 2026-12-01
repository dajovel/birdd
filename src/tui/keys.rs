//! The keys panel: `?` swaps the left pane for the current tab's actions.
//! Move with ↑ ↓ (or j k), Enter runs the action, typing filters, and `?`
//! or `q` puts the left pane back. The right pane stays as it was.

use super::input::Key;
use super::render::{Buffer, Rect, Style};
use super::theme;
use super::ui;
use super::Tab;

/// One action: the key shown, what it does, and the key Enter sends (None:
/// only works elsewhere, like the attach leader).
#[derive(Clone, Debug)]
pub struct Entry {
    pub keys: &'static str,
    pub about: &'static str,
    pub send: Option<Key>,
}

const fn e(keys: &'static str, about: &'static str, send: Option<Key>) -> Entry {
    Entry { keys, about, send }
}

pub fn entries(tab: Tab) -> Vec<Entry> {
    use Key::{Char, Ctrl, Enter, Right};
    let mut v = match tab {
        Tab::Agents => vec![
            e("Enter", "attach and type", Some(Enter)),
            e("o", "observe (no input)", Some(Char('o'))),
            e("p", "one-line prompt", Some(Char('p'))),
            e("a", "answer the question", Some(Char('a'))),
            e("w", "next waiting agent", Some(Char('w'))),
            e("m", "mark done as seen", Some(Char('m'))),
            e("n", "new agent", Some(Char('n'))),
            e("e", "rename", Some(Char('e'))),
            e("s", "stop (asks)", Some(Char('s'))),
            e("r", "resume (asks)", Some(Char('r'))),
            e("R", "restart (asks)", Some(Char('R'))),
            e("x", "remove (asks)", Some(Char('x'))),
            e("S", "priority / name order", Some(Char('S'))),
            e("/", "filter by name", Some(Char('/'))),
            e("→", "focus the preview", Some(Right)),
            e("v", "split view: up to 4 agents", Some(Char('v'))),
            e("Ctrl-] s", "split menu (while attached)", None),
            e("Ctrl-] a", "split view: jump to the next waiting pane", None),
            e("Ctrl-] d", "detach (while attached)", None),
        ],
        Tab::Commands => vec![
            e("Enter", "open the form and run", Some(Enter)),
            e("/", "search", Some(Char('/'))),
            e("y", "copy the example", Some(Char('y'))),
            e("o", "last output", Some(Char('o'))),
            e("→", "focus the detail", Some(Right)),
            e("Ctrl-C", "stop a running command", Some(Ctrl('c'))),
        ],
        Tab::Config => vec![e("Space", "flip a switch", Some(Char(' '))), e("Enter", "flip or edit a value", Some(Enter))],
        Tab::Inbox => vec![
            e("Enter", "go to the agent", Some(Enter)),
            e("a", "answer, while waiting", Some(Char('a'))),
            e("k", "ack to here", Some(Char('k'))),
            e("K", "ack all", Some(Char('K'))),
            e("c", "clear this agent (asks)", Some(Char('c'))),
            e("C", "clear all (asks)", Some(Char('C'))),
        ],
    };
    v.push(e("Tab", "focus birdd (and back)", Some(Key::Tab)));
    v.push(e("Enter on birdd", "menu: Commands, Config, Inbox", None));
    v.push(e("c g i", "in the menu: Commands, Config, Inbox", None));
    if tab != Tab::Agents {
        v.push(e("Esc", "back to the agents", Some(Key::Esc)));
    }
    v.push(e("q", "quit; agents keep running", Some(Char('q'))));
    v
}

/// What a key in the panel asks for.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Stay,
    Close,
    /// Close, then handle this key as if pressed on the tab.
    Send(Key),
    /// This action has no key to send from here.
    Info(&'static str),
}

pub struct Panel {
    pub tab: Tab,
    pub filter: String,
    pub sel: usize,
}

impl Panel {
    pub fn new(tab: Tab) -> Self {
        Self { tab, filter: String::new(), sel: 0 }
    }

    pub fn visible(&self) -> Vec<Entry> {
        let q = self.filter.to_lowercase();
        entries(self.tab).into_iter().filter(|x| q.is_empty() || x.keys.to_lowercase().contains(&q) || x.about.to_lowercase().contains(&q)).collect()
    }

    pub fn key(&mut self, key: &Key) -> Outcome {
        let n = self.visible().len();
        let typing = !self.filter.is_empty();
        match key {
            Key::Char('?') | Key::Esc | Key::Ctrl('c') => return Outcome::Close,
            Key::Char('q') if !typing => return Outcome::Close,
            Key::Up => self.sel = self.sel.saturating_sub(1),
            Key::Down => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            Key::Char('k') if !typing => self.sel = self.sel.saturating_sub(1),
            Key::Char('j') if !typing => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            Key::Home => self.sel = 0,
            Key::End => self.sel = n.saturating_sub(1),
            Key::Backspace => {
                self.filter.pop();
                self.sel = 0;
            }
            Key::Ctrl('u') => {
                self.filter.clear();
                self.sel = 0;
            }
            Key::Enter => {
                let Some(x) = self.visible().into_iter().nth(self.sel) else {
                    return Outcome::Stay;
                };
                return match x.send {
                    Some(k) => Outcome::Send(k),
                    None => Outcome::Info("press it while attached to an agent"),
                };
            }
            Key::Char(c) if !c.is_control() => {
                self.filter.push(*c);
                self.sel = 0;
            }
            _ => {}
        }
        Outcome::Stay
    }

    pub fn draw(&self, buf: &mut Buffer, r: Rect, ascii: bool) -> Option<(u16, u16)> {
        buf.fill(r, theme::base());
        let title = if self.filter.is_empty() { "KEYS".to_string() } else { format!("KEYS /{}", self.filter) };
        ui::draw_box(buf, r, &ui::clip(&title, r.w.saturating_sub(6) as usize), true, ascii);
        let iw = r.w.saturating_sub(2);
        let vis = self.visible();
        let hint_h: u16 = 2;
        let h = r.h.saturating_sub(2 + hint_h) as usize;
        let sel = self.sel.min(vis.len().saturating_sub(1));
        let top = if sel >= h { sel + 1 - h } else { 0 };
        let kw: u16 = vis.iter().map(|x| crate::width::str_width(x.keys) as u16).max().unwrap_or(5).clamp(5, 10);
        if vis.is_empty() {
            buf.put(r.x + 2, r.y + 1, "no action matches", theme::dim(), iw.saturating_sub(1));
        }
        for (i, x) in vis.iter().enumerate().skip(top).take(h) {
            let y = r.y + 1 + (i - top) as u16;
            let kx = r.x + 2;
            let about_style = if x.send.is_some() { theme::text2() } else { theme::dim() };
            buf.put(kx, y, x.keys, theme::base().bold(), kw);
            let ax = kx + kw + 2;
            if r.right() > ax + 1 {
                let aw = r.right() - ax - 1;
                buf.put(ax, y, &ui::clip(x.about, aw as usize), about_style, aw);
            }
            if i == sel {
                ui::select_row(buf, r.x + 1, y, iw, true, ascii);
            }
        }
        let hy = r.y + r.h.saturating_sub(2);
        let hint = if self.filter.is_empty() { "↑↓ Enter · type to filter · ? close" } else { "↑↓ Enter · ⌫ edit · ? close" };
        let hint = if ascii { hint.replace("↑↓", "up/down").replace('·', "|").replace('⌫', "bksp") } else { hint.to_string() };
        buf.put(r.x + 2, hy, &ui::clip(&hint, iw.saturating_sub(2) as usize), Style::new(theme::DIM, theme::SURFACE), iw.saturating_sub(2));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tab_lists_quit_and_tab() {
        for t in [Tab::Agents, Tab::Commands, Tab::Config, Tab::Inbox] {
            let v = entries(t);
            assert!(v.iter().any(|x| x.send == Some(Key::Char('q'))));
            assert!(v.iter().any(|x| x.send == Some(Key::Tab)));
        }
    }

    #[test]
    fn move_filter_run_and_close() {
        let mut p = Panel::new(Tab::Agents);
        assert_eq!(p.key(&Key::Char('j')), Outcome::Stay);
        assert_eq!(p.sel, 1);
        assert_eq!(p.key(&Key::Enter), Outcome::Send(Key::Char('o')));
        // Typing filters; j and q are then text, not keys.
        for c in "rena".chars() {
            p.key(&Key::Char(c));
        }
        assert_eq!(p.visible().len(), 1);
        assert_eq!(p.key(&Key::Enter), Outcome::Send(Key::Char('e')));
        p.key(&Key::Char('q'));
        assert_eq!(p.filter, "renaq");
        p.key(&Key::Ctrl('u'));
        assert_eq!(p.key(&Key::Char('q')), Outcome::Close);
        assert_eq!(p.key(&Key::Char('?')), Outcome::Close);
    }

    #[test]
    fn leader_entry_has_no_key_to_send() {
        let mut p = Panel::new(Tab::Agents);
        for c in "detach".chars() {
            p.key(&Key::Char(c));
        }
        assert!(matches!(p.key(&Key::Enter), Outcome::Info(_)));
    }
}
