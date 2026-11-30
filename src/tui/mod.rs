//! The birdd terminal app: bare `birdd` in a terminal, or `bird tui`.
//!
//! A client of the same socket as `bird`; every change runs the `bird`
//! binary. See docs/TUI-DESIGN.md.

pub mod input;
pub mod render;
pub mod term;
pub mod theme;
pub mod ui;

use input::{Decoder, Key};
use render::{Buffer, ColorMode, Rect, Renderer, Style};
use std::time::{Duration, Instant};

pub const MIN_W: u16 = 60;
pub const MIN_H: u16 = 16;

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
}

impl Default for Opts {
    fn default() -> Self {
        Self { mouse: false, ascii: false, motion: false, leader: 0x1d }
    }
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    pub until: Instant,
}

pub struct App {
    pub tab: Tab,
    pub w: u16,
    pub h: u16,
    pub opts: Opts,
    pub inbox_on: bool,
    pub help: bool,
    pub quit: bool,
    pub toast: Option<Toast>,
}

impl App {
    pub fn new(w: u16, h: u16) -> Self {
        Self { tab: Tab::Agents, w, h, opts: Opts::default(), inbox_on: false, help: false, quit: false, toast: None }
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
        if self.help {
            self.help = false;
            return true;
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
            Key::Char('?') => self.help = true,
            Key::Char('q') | Key::Ctrl('c') => self.quit = true,
            _ => return false,
        }
        true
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
        let body = Rect::new(0, 1, self.w, self.h - 2);
        let cursor = self.draw_body(&mut buf, body);
        self.draw_footer(&mut buf);
        if self.help {
            self.draw_help(&mut buf);
        }
        (buf, cursor)
    }

    fn draw_tabbar(&self, buf: &mut Buffer) {
        buf.fill(Rect::new(0, 0, self.w, 1), theme::bar());
        let mut x = 1;
        x += buf.put(x, 0, "birdd", Style::new(theme::FOCUS, theme::BAR).bold(), 5);
        x += 1;
        x += buf.put(x, 0, if self.opts.ascii { "|" } else { "│" }, theme::bar_dim(), 1);
        x += 1;
        for tab in self.tabs() {
            let label = tab.label();
            if tab == self.tab {
                let text = format!(" {} {} ", if self.opts.ascii { '>' } else { '▸' }, label);
                x += buf.put(x, 0, &text, theme::focus_block(), self.w - x);
            } else {
                x += buf.put(x, 0, &format!(" {label} "), theme::bar(), self.w - x);
            }
            x += 1;
        }
    }

    fn draw_body(&mut self, buf: &mut Buffer, body: Rect) -> Option<(u16, u16)> {
        ui::draw_box(buf, body, &self.tab.label().to_uppercase(), true, self.opts.ascii);
        buf.put(body.x + 2, body.y + 1, "nothing here yet", theme::dim(), body.w.saturating_sub(4));
        None
    }

    fn footer_items(&self) -> Vec<(&'static str, &'static str)> {
        vec![("Tab", "next tab"), ("?", "keys")]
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

    fn help_lines(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("Tab / Shift-Tab", "next / previous tab"),
            ("1 2 3 4", "jump to a tab"),
            ("← → / h l", "focus the pane left / right"),
            ("↑ ↓ / k j", "move the selection"),
            ("PgUp PgDn g G", "page, first, last"),
            ("/", "search the focused list"),
            ("Enter", "the main action"),
            ("Esc / Ctrl-C", "close a dialog"),
            ("Ctrl-L", "redraw"),
            ("Ctrl-Z", "suspend (fg to return)"),
            ("q", "quit; agents keep running"),
        ]
    }

    fn draw_help(&self, buf: &mut Buffer) {
        let lines = self.help_lines();
        let inner = ui::dialog(buf, 64, lines.len() as u16 + 4, "KEYS", self.opts.ascii);
        for (i, (k, v)) in lines.iter().enumerate() {
            let y = inner.y + 1 + i as u16;
            buf.put(inner.x, y, k, Style::new(theme::TEXT, theme::DIALOG).bold(), 18);
            buf.put(inner.x + 19, y, v, Style::new(theme::TEXT2, theme::DIALOG), inner.w.saturating_sub(19));
        }
    }

    /// Milliseconds until something on screen changes by itself.
    fn next_tick(&self) -> i32 {
        match &self.toast {
            Some(t) => t.until.saturating_duration_since(Instant::now()).as_millis().min(60_000) as i32 + 1,
            None => 60_000,
        }
    }

    /// Time passed: expire the toast. True when that changed the screen.
    fn tick(&mut self) -> bool {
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
    if let Err(err) = term::enter(app.opts.mouse) {
        eprintln!("birdd: could not set up the terminal: {err}");
        return 1;
    }
    let code = event_loop(&mut app, wake);
    term::leave();
    code
}

fn event_loop(app: &mut App, wake: i32) -> i32 {
    let mut dec = Decoder::default();
    let mut renderer = Renderer::new(ColorMode::detect());
    let mut cursor_was = None;
    let mut dirty = true;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if term::QUIT.load(std::sync::atomic::Ordering::SeqCst) || app.quit {
            return 0;
        }
        if term::WINCH.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let (w, h) = term::size();
            app.w = w;
            app.h = h;
            renderer.invalidate();
            dirty = true;
        }
        if dirty {
            let (frame, cursor) = app.draw();
            let bytes = renderer.frame(&frame, cursor, &mut cursor_was);
            if !bytes.is_empty() && term::write_all(&bytes).is_err() {
                return 1;
            }
            dirty = false;
        }
        let timeout = if dec.pending() { 25 } else { app.next_tick() };
        let mut fds = [
            libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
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
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 && fds[0].revents & libc::POLLIN == 0 {
            return 0;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            match term::read_stdin(&mut buf) {
                Ok(0) => return 0,
                Ok(n) => {
                    dec.push(&buf[..n]);
                    while let Some(key) = dec.next() {
                        dirty |= handle_key(app, key, &mut renderer, &mut cursor_was);
                    }
                }
                Err(err) if err.raw_os_error() == Some(libc::EINTR) || err.raw_os_error() == Some(libc::EAGAIN) => {}
                Err(_) => return 1,
            }
        }
        dirty |= app.tick();
    }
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
            let (w, h) = term::size();
            app.w = w;
            app.h = h;
            renderer.invalidate();
            *cursor_was = None;
            true
        }
        key => app.key(key),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn focused_tab_is_a_filled_block_and_layout_fits_every_size() {
        for (w, h) in [(60, 16), (80, 24), (120, 40), (240, 70)] {
            let mut app = App::new(w, h);
            let (buf, _) = app.draw();
            assert_eq!(buf.w, w);
            let row = buf.row_text(0);
            assert!(row.contains("birdd") && row.contains("▸ Agents"), "{row}");
            let x = row.find("▸").map(|b| row[..b].chars().count()).unwrap() as u16;
            assert_eq!(buf.get(x, 0).unwrap().style.bg, theme::FOCUS);
            assert_eq!(buf.get(x + 4, 0).unwrap().style.bg, theme::FOCUS);
            assert!(buf.row_text(h - 1).contains("quit"));
        }
        let mut app = App::new(50, 10);
        let (buf, _) = app.draw();
        assert!(buf.row_text(5).contains("window too small"));
    }

    #[test]
    fn help_overlay_opens_and_any_key_closes_it() {
        let mut app = App::new(100, 30);
        app.key(Key::Char('?'));
        assert!(app.help);
        let (buf, _) = app.draw();
        assert!((0..30).any(|y| buf.row_text(y).contains("KEYS")));
        app.key(Key::Char('x'));
        assert!(!app.help);
    }
}
