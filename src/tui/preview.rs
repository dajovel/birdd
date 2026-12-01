//! The live preview: an observe-mode `pane.attach` fed into a local `Vt`
//! (the emulator birdd itself uses), drawn into the preview rect. The
//! preview asks for its own size, so the agent fills it; birdd applies an
//! observer's size only while nobody has the pane attached for writing.

use super::render::{Buffer, Color, Rect, Style};
use super::theme;
use crate::protocol;
use crate::runtime;
use crate::vt::{self, Vt};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// Connect and do the attach handshake. Returns the stream (with any bytes
/// that came after the reply) and the reply.
pub fn handshake(rt: &Path, params: Value) -> Result<(UnixStream, Vec<u8>, Value), String> {
    let mut stream = UnixStream::connect(runtime::socket_path(rt)).map_err(|_| "birdd is not running".to_string())?;
    let mut uid = 0u32;
    let mut gid = 0u32;
    let cred = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0;
    if !protocol::authorize_peer(cred, uid, unsafe { libc::geteuid() }) {
        return Err("daemon peer uid rejected".into());
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut req = serde_json::to_vec(&json!({"id": 1, "method": "pane.attach", "params": params})).unwrap_or_default();
    req.push(b'\n');
    stream.write_all(&req).map_err(|_| "could not write to birdd".to_string())?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let line_end = loop {
        if let Some(i) = buf.iter().position(|b| *b == b'\n') {
            break i;
        }
        if buf.len() > protocol::MAX_RESPONSE_BYTES {
            return Err("reply too large".into());
        }
        match stream.read(&mut tmp) {
            Ok(0) => return Err("birdd closed the socket".into()),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err("no reply from birdd".into()),
        }
    };
    let reply: Value = serde_json::from_slice(&buf[..line_end]).map_err(|_| "malformed reply".to_string())?;
    if let Some(err) = reply.get("error") {
        let code = err["code"].as_str().unwrap_or("");
        let msg = err["message"].as_str().unwrap_or("attach failed");
        return Err(if code.is_empty() { msg.to_string() } else { format!("{code}: {msg}") });
    }
    let rest = buf[line_end + 1..].to_vec();
    Ok((stream, rest, reply["result"].clone()))
}

pub struct Preview {
    pub name: String,
    pub id: String,
    pub stream: Option<UnixStream>,
    pub vt: Vt,
    /// The last screen of an exited pane (plain text), when shown.
    pub frozen: Option<Vec<String>>,
    pub error: Option<String>,
    /// Opened for an exited pane (shows its last screen, or nothing).
    pub exited: bool,
    /// The last size this preview asked birdd for.
    pub asked: (u16, u16),
}

impl Preview {
    pub fn open(rt: &Path, name: &str, id: &str, size: (u16, u16)) -> Self {
        let mut params = json!({"name": name, "mode": "observe"});
        if size.0 > 0 && size.1 > 0 {
            params["cols"] = json!(size.0);
            params["rows"] = json!(size.1);
        }
        match handshake(rt, params) {
            Ok((stream, rest, reply)) => {
                let cols = reply["cols"].as_u64().unwrap_or(120) as usize;
                let rows = reply["rows"].as_u64().unwrap_or(40) as usize;
                let mut vt = Vt::new(cols.max(1), rows.max(1));
                vt.feed(&rest);
                let _ = stream.set_nonblocking(true);
                Self { name: name.into(), id: id.into(), stream: Some(stream), vt, frozen: None, error: None, exited: false, asked: size }
            }
            Err(e) => Self { name: name.into(), id: id.into(), stream: None, vt: Vt::new(1, 1), frozen: None, error: Some(e), exited: false, asked: size },
        }
    }

    /// An exited pane: its last screen, read once.
    pub fn frozen(rt: &Path, name: &str, id: &str, show: bool) -> Self {
        let lines = if show {
            crate::client::call(rt, "pane.read", json!({"name": name}), Duration::from_secs(2))
                .ok()
                .and_then(|v| v["lines"].as_array().cloned())
                .map(|a| a.iter().map(|l| l.as_str().unwrap_or("").to_string()).collect())
        } else {
            None
        };
        Self { name: name.into(), id: id.into(), stream: None, vt: Vt::new(1, 1), frozen: lines, error: None, exited: true, asked: (0, 0) }
    }

    pub fn fd(&self) -> Option<i32> {
        self.stream.as_ref().map(|s| s.as_raw_fd())
    }

    /// Read what arrived. Returns false when the stream ended.
    pub fn pump(&mut self) -> bool {
        let Some(stream) = self.stream.as_mut() else {
            return false;
        };
        let mut tmp = [0u8; 32 * 1024];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    self.stream = None;
                    return false;
                }
                Ok(n) => self.vt.feed(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.stream = None;
                    return false;
                }
            }
        }
    }

    /// Ask birdd to size the pane to `size` (once per new size). The local
    /// screen follows at once; if birdd kept the old size (someone is
    /// attached for writing), the next snapshot shows it and the preview
    /// reopens at the pane's real size.
    pub fn fit(&mut self, size: (u16, u16)) {
        if size == self.asked || size.0 == 0 || size.1 == 0 {
            return;
        }
        self.asked = size;
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let frame = crate::attach::resize_frame(size.0, size.1);
        let _ = stream.set_nonblocking(false);
        let ok = stream.write_all(&frame).is_ok();
        let _ = stream.set_nonblocking(true);
        if ok {
            self.vt.resize(size.0 as usize, size.1 as usize);
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.vt.cols(), self.vt.rows())
    }

    pub fn draw(&self, buf: &mut Buffer, r: Rect, ascii: bool) {
        if r.w == 0 || r.h == 0 {
            return;
        }
        if let Some(lines) = &self.frozen {
            let last = lines.iter().rposition(|l| !l.trim().is_empty()).map(|i| i + 1).unwrap_or(0);
            let start = last.saturating_sub(r.h as usize);
            for (i, line) in lines[start..last].iter().enumerate() {
                buf.put(r.x, r.y + i as u16, line, theme::text2(), r.w);
            }
            return;
        }
        if self.stream.is_none() && self.error.is_some() {
            return;
        }
        draw_vt(&self.vt, buf, r, ascii, true);
    }
}

/// The 16 ANSI colors, from the Neovim theme's terminal palette.
pub const ANSI: [u32; 16] = [
    0x0e0e0e, 0xff5370, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x0db9d7, 0xc8c8c8, 0x51597d, 0xf7768e, 0x73daca, 0xff9e64,
    0x7dcfff, 0x9d7cd8, 0x7dcfff, 0xe0e0e8,
];

pub fn map_color(c: vt::Color, fg: bool) -> Color {
    match c {
        vt::Color::Default => {
            if fg {
                theme::TEXT
            } else {
                theme::SURFACE
            }
        }
        vt::Color::Indexed(i) if i < 16 => {
            let hex = ANSI[i as usize];
            Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
        }
        vt::Color::Indexed(i) => Color::Idx(i),
        vt::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

pub fn cell_style(c: &vt::Cell) -> Style {
    let mut fg = map_color(c.fg, true);
    let mut bg = map_color(c.bg, false);
    if c.inverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    Style { bold: c.bold, underline: c.underline, ..Style::new(fg, bg) }
}

/// Draw a `Vt` into `r`. `crop` keeps the left columns and the bottom rows
/// that have content (where agents draw their input box) and marks a clipped
/// right edge with `⋯`; without it the top-left corner is drawn 1:1.
pub fn draw_vt(vt: &Vt, buf: &mut Buffer, r: Rect, ascii: bool, crop: bool) {
    let (cols, rows) = (vt.cols() as usize, vt.rows() as usize);
    let mut last = rows;
    if crop {
        let lines = vt.screen_lines();
        last = lines.iter().rposition(|l| !l.trim().is_empty()).map(|i| i + 1).unwrap_or(0);
        let (cr, _) = vt.cursor();
        if vt.cursor_visible() {
            last = last.max(cr as usize + 1);
        }
        last = last.max((r.h as usize).min(rows));
    }
    let start = last.saturating_sub(r.h as usize);
    for (i, row) in (start..last.min(rows)).enumerate() {
        let y = r.y + i as u16;
        let mut x = 0usize;
        while x < cols && x < r.w as usize {
            let c = vt.cell(row, x);
            let w = crate::width::char_width(c.ch);
            if w == 0 && c.ch != '\0' {
                x += 1;
                continue;
            }
            let ch = if c.ch == '\0' { ' ' } else { c.ch };
            buf.set(r.x + x as u16, y, ch, cell_style(&c));
            x += w.max(1);
        }
        if crop && cols > r.w as usize {
            let clipped = (r.w as usize..cols).any(|cx| {
                let c = vt.cell(row, cx);
                c.ch != ' ' && c.ch != '\0'
            });
            if clipped {
                buf.set(r.right() - 1, y, if ascii { '>' } else { '⋯' }, theme::dim());
            }
        }
    }
}
