//! Decode what a terminal sends into keys.
//!
//! UTF-8 text, C0 controls, CSI and SS3 sequences (arrows in both cursor
//! modes, Home/End, PgUp/PgDn, Delete, Shift-Tab as `CSI Z`, F1-F12),
//! bracketed paste, and SGR mouse reports. A lone ESC is Escape only when
//! nothing follows it within the caller's timeout (`flush`). Unknown
//! sequences are dropped whole, never typed.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// Ctrl plus a letter (lowercase) or one of `] \ ^ _ @`.
    Ctrl(char),
    Alt(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
    Paste(String),
    Mouse(Mouse),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub kind: MouseKind,
    /// 0-based cell.
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Press(u8),
    Release,
    Drag,
    ScrollUp,
    ScrollDown,
}

#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    paste: Option<Vec<u8>>,
}

const PASTE_END: &[u8] = b"\x1b[201~";

enum Step {
    Key(Key, usize),
    Skip(usize),
    Need,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// True when a lone ESC (or an unfinished sequence) waits for more bytes.
    pub fn pending(&self) -> bool {
        !self.buf.is_empty() && self.paste.is_none()
    }

    /// The next complete key, if any.
    pub fn next(&mut self) -> Option<Key> {
        loop {
            if let Some(paste) = self.paste.as_mut() {
                if let Some(pos) = find(&self.buf, PASTE_END) {
                    paste.extend_from_slice(&self.buf[..pos]);
                    self.buf.drain(..pos + PASTE_END.len());
                    let bytes = self.paste.take().unwrap();
                    return Some(Key::Paste(String::from_utf8_lossy(&bytes).into_owned()));
                }
                // Keep a possible partial end marker in the buffer.
                let keep = partial_suffix(&self.buf, PASTE_END);
                let take = self.buf.len() - keep;
                paste.extend_from_slice(&self.buf[..take]);
                self.buf.drain(..take);
                return None;
            }
            if self.buf.is_empty() {
                return None;
            }
            match decode(&self.buf) {
                Step::Key(Key::Paste(_), n) => {
                    self.buf.drain(..n);
                    self.paste = Some(Vec::new());
                }
                Step::Key(key, n) => {
                    self.buf.drain(..n);
                    return Some(key);
                }
                Step::Skip(n) => {
                    self.buf.drain(..n);
                }
                Step::Need => return None,
            }
        }
    }

    /// The timeout passed with bytes still pending: a lone ESC is Escape,
    /// ESC plus one char is Alt, anything else unfinished is dropped.
    pub fn flush(&mut self) -> Option<Key> {
        if self.paste.is_some() || self.buf.is_empty() {
            return None;
        }
        let key = match self.buf.as_slice() {
            [0x1b] => Some(Key::Esc),
            _ => None,
        };
        self.buf.clear();
        key
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn partial_suffix(hay: &[u8], needle: &[u8]) -> usize {
    for n in (1..needle.len()).rev() {
        if hay.len() >= n && hay[hay.len() - n..] == needle[..n] {
            return n;
        }
    }
    0
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 0,
    }
}

fn control(b: u8) -> Key {
    match b {
        0x0d | 0x0a => Key::Enter,
        0x09 => Key::Tab,
        0x7f | 0x08 => Key::Backspace,
        0x00 => Key::Ctrl('@'),
        0x1c => Key::Ctrl('\\'),
        0x1d => Key::Ctrl(']'),
        0x1e => Key::Ctrl('^'),
        0x1f => Key::Ctrl('_'),
        b => Key::Ctrl((b'a' + b - 1) as char),
    }
}

fn decode(buf: &[u8]) -> Step {
    let b = buf[0];
    if b == 0x1b {
        if buf.len() == 1 {
            return Step::Need;
        }
        return match buf[1] {
            b'[' => csi(buf),
            b'O' => {
                if buf.len() < 3 {
                    return Step::Need;
                }
                let key = match buf[2] {
                    b'A' => Key::Up,
                    b'B' => Key::Down,
                    b'C' => Key::Right,
                    b'D' => Key::Left,
                    b'H' => Key::Home,
                    b'F' => Key::End,
                    b'P' => Key::F(1),
                    b'Q' => Key::F(2),
                    b'R' => Key::F(3),
                    b'S' => Key::F(4),
                    b'M' => Key::Enter,
                    _ => return Step::Skip(3),
                };
                Step::Key(key, 3)
            }
            0x1b => Step::Key(Key::Esc, 1),
            c if c >= 0x20 && c < 0x7f => Step::Key(Key::Alt(c as char), 2),
            c if c < 0x20 => Step::Key(Key::Esc, 1),
            _ => Step::Key(Key::Esc, 1),
        };
    }
    if b < 0x20 || b == 0x7f {
        return Step::Key(control(b), 1);
    }
    let n = utf8_len(b);
    if n == 0 {
        return Step::Skip(1);
    }
    if buf.len() < n {
        return Step::Need;
    }
    match std::str::from_utf8(&buf[..n]) {
        Ok(s) => Step::Key(Key::Char(s.chars().next().unwrap()), n),
        Err(_) => Step::Skip(1),
    }
}

fn csi(buf: &[u8]) -> Step {
    // ESC [ params intermediates final
    let mut i = 2;
    while i < buf.len() {
        let c = buf[i];
        if (0x40..=0x7e).contains(&c) {
            break;
        }
        if c < 0x20 || i > 64 {
            return Step::Skip(i);
        }
        i += 1;
    }
    if i >= buf.len() {
        return Step::Need;
    }
    let fin = buf[i];
    let params = &buf[2..i];
    let n = i + 1;
    if params.first() == Some(&b'<') {
        return mouse(&params[1..], fin, n);
    }
    let text = String::from_utf8_lossy(params);
    let nums: Vec<u32> = text.split(';').map(|p| p.parse().unwrap_or(0)).collect();
    let first = nums.first().copied().unwrap_or(0);
    let key = match fin {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        b'Z' => Key::BackTab,
        b'P' => Key::F(1),
        b'Q' => Key::F(2),
        b'S' => Key::F(4),
        b'~' => match first {
            1 | 7 => Key::Home,
            2 => Key::Insert,
            3 => Key::Delete,
            4 | 8 => Key::End,
            5 => Key::PageUp,
            6 => Key::PageDown,
            11..=15 => Key::F((first - 10) as u8),
            17..=21 => Key::F((first - 11) as u8),
            23 | 24 => Key::F((first - 12) as u8),
            200 => Key::Paste(String::new()),
            _ => return Step::Skip(n),
        },
        _ => return Step::Skip(n),
    };
    Step::Key(key, n)
}

fn mouse(params: &[u8], fin: u8, n: usize) -> Step {
    let text = String::from_utf8_lossy(params);
    let nums: Vec<u32> = text.split(';').filter_map(|p| p.parse().ok()).collect();
    let [b, x, y] = nums[..] else {
        return Step::Skip(n);
    };
    let (x, y) = (x.saturating_sub(1) as u16, y.saturating_sub(1) as u16);
    let kind = if b & 64 != 0 {
        if b & 1 == 0 {
            MouseKind::ScrollUp
        } else {
            MouseKind::ScrollDown
        }
    } else if fin == b'm' {
        MouseKind::Release
    } else if b & 32 != 0 {
        MouseKind::Drag
    } else {
        MouseKind::Press((b & 3) as u8)
    };
    Step::Key(Key::Mouse(Mouse { kind, x, y }), n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(chunks: &[&[u8]]) -> Vec<Key> {
        let mut d = Decoder::default();
        let mut out = Vec::new();
        for c in chunks {
            d.push(c);
            while let Some(k) = d.next() {
                out.push(k);
            }
        }
        if let Some(k) = d.flush() {
            out.push(k);
        }
        out
    }

    #[test]
    fn plain_text_and_controls() {
        assert_eq!(keys(&[b"aZ\r\t\x7f"]), vec![Key::Char('a'), Key::Char('Z'), Key::Enter, Key::Tab, Key::Backspace]);
        assert_eq!(keys(&[b"\x03\x1d\x1a\x0c"]), vec![Key::Ctrl('c'), Key::Ctrl(']'), Key::Ctrl('z'), Key::Ctrl('l')]);
    }

    #[test]
    fn utf8_split_across_reads() {
        let bytes = "中é".as_bytes();
        assert_eq!(keys(&[&bytes[..1], &bytes[1..4], &bytes[4..]]), vec![Key::Char('中'), Key::Char('é')]);
    }

    #[test]
    fn arrows_in_both_cursor_modes_and_shift_tab() {
        assert_eq!(
            keys(&[b"\x1b[A\x1bOB\x1b[1;5C\x1b[D\x1b[Z"]),
            vec![Key::Up, Key::Down, Key::Right, Key::Left, Key::BackTab]
        );
        assert_eq!(
            keys(&[b"\x1b[5~\x1b[6~\x1b[3~\x1b[H\x1b[F\x1b[1~\x1b[4~\x1bOP\x1b[15~"]),
            vec![Key::PageUp, Key::PageDown, Key::Delete, Key::Home, Key::End, Key::Home, Key::End, Key::F(1), Key::F(5)]
        );
    }

    #[test]
    fn lone_escape_only_after_timeout() {
        let mut d = Decoder::default();
        d.push(b"\x1b");
        assert_eq!(d.next(), None);
        assert!(d.pending());
        assert_eq!(d.flush(), Some(Key::Esc));
        // ESC then the rest of a sequence in a later read is one key.
        let mut d = Decoder::default();
        d.push(b"\x1b");
        assert_eq!(d.next(), None);
        d.push(b"[A");
        assert_eq!(d.next(), Some(Key::Up));
        assert_eq!(keys(&[b"\x1bx"]), vec![Key::Alt('x')]);
    }

    #[test]
    fn bracketed_paste_split_and_with_controls() {
        let got = keys(&[b"\x1b[200~hel", b"lo\x1b\x1d\r", b"x\x1b[20", b"1~q"]);
        assert_eq!(got, vec![Key::Paste("hello\x1b\x1d\rx".into()), Key::Char('q')]);
    }

    #[test]
    fn sgr_mouse() {
        assert_eq!(
            keys(&[b"\x1b[<0;10;5M\x1b[<0;10;5m\x1b[<64;1;1M\x1b[<65;1;1M"]),
            vec![
                Key::Mouse(Mouse { kind: MouseKind::Press(0), x: 9, y: 4 }),
                Key::Mouse(Mouse { kind: MouseKind::Release, x: 9, y: 4 }),
                Key::Mouse(Mouse { kind: MouseKind::ScrollUp, x: 0, y: 0 }),
                Key::Mouse(Mouse { kind: MouseKind::ScrollDown, x: 0, y: 0 }),
            ]
        );
    }

    #[test]
    fn unknown_sequences_are_dropped_whole() {
        assert_eq!(keys(&[b"\x1b[99Xa\x1b[?1;2cb"]), vec![Key::Char('a'), Key::Char('b')]);
    }
}
