//! Original VT subset for a headless pane.
//!
//! Visible grid, capped scrollback, and a parser that keeps its state across
//! split reads so a sequence cut between `read` calls is not dropped.

use std::collections::VecDeque;

pub const DEFAULT_COLS: usize = 120;
pub const DEFAULT_ROWS: usize = 40;
pub const SCROLLBACK_ROWS: usize = 2_000;
pub const SCROLLBACK_BYTES: usize = 3 * 1024 * 1024;
/// Most CSI parameters kept for one sequence. Past this the sequence is ignored.
pub const MAX_CSI_PARAMS: usize = 32;

/// Private modes replayed to a new attach so its terminal sends the same
/// keys and mouse reports the program asked for.
const REPLAYED_MODES: &[u16] = &[1, 9, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 2004];
/// Most bytes of an unfinished sequence kept for an attach snapshot.
const PENDING_CAP: usize = 4096;
/// Columns or rows accepted by `resize`.
pub const MAX_DIM: usize = 1000;

const FLAG_BOLD: u8 = 1;
const FLAG_UNDERLINE: u8 = 2;
const FLAG_INVERSE: u8 = 4;
const FLAG_DIM: u8 = 8;
const FLAG_ITALIC: u8 = 16;
const FLAG_STRIKE: u8 = 32;
/// The right half of a wide character: its cell holds this, and text
/// renderings skip it.
pub const WIDE_TAIL: char = '\0';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pen {
    flags: u8,
    fg: Color,
    bg: Color,
}

impl Pen {
    fn reset() -> Self {
        Self {
            flags: 0,
            fg: Color::Default,
            bg: Color::Default,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub bold: bool,
    pub underline: bool,
    pub inverse: bool,
    pub fg: Color,
    pub bg: Color,
    pub dim: bool,
    pub italic: bool,
    pub strike: bool,
}

impl Cell {
    fn blank() -> Self {
        Self::from_pen(' ', Pen::reset())
    }

    fn from_pen(ch: char, pen: Pen) -> Self {
        Self {
            ch,
            bold: pen.flags & FLAG_BOLD != 0,
            underline: pen.flags & FLAG_UNDERLINE != 0,
            inverse: pen.flags & FLAG_INVERSE != 0,
            fg: pen.fg,
            bg: pen.bg,
            dim: pen.flags & FLAG_DIM != 0,
            italic: pen.flags & FLAG_ITALIC != 0,
            strike: pen.flags & FLAG_STRIKE != 0,
        }
    }

    /// A blank in the current background (background color erase).
    fn erased(pen: Pen) -> Self {
        Self { bg: pen.bg, ..Self::blank() }
    }
}

#[derive(Clone, Debug)]
struct Screen {
    cells: Vec<Cell>,
    row: usize,
    col: usize,
    wrap: bool,
    /// Cursor saved by `ESC 7` / `CSI s`, restored by `ESC 8` / `CSI u`.
    saved: Option<(usize, usize)>,
}

impl Screen {
    fn new(cols: usize, rows: usize) -> Self {
        Self {
            cells: vec![Cell::blank(); cols * rows],
            row: 0,
            col: 0,
            wrap: false,
            saved: None,
        }
    }
}

#[derive(Debug)]
enum State {
    Ground,
    Esc,
    /// `ESC` followed by intermediate bytes (0x20-0x2f), as in `ESC ( B`
    /// (select a character set): consumed through the final byte.
    EscIntermediate,
    Csi,
    Osc,
    /// Consume until ST (`ESC \`) or BEL. Used for strings we do not apply.
    SkipString,
    SkipStringEsc,
}

/// In-process terminal screen.
pub struct Vt {
    cols: usize,
    rows: usize,
    primary: Screen,
    alternate: Screen,
    alt: bool,
    pen: Pen,
    scrollback: VecDeque<Vec<Cell>>,
    scroll_bytes: usize,
    alt_scrollback: VecDeque<Vec<Cell>>,
    alt_scroll_bytes: usize,
    /// Rows ever pushed into scrollback (dropped ones included): the line
    /// number of the screen's top row, for `lines_since` cursors.
    pushed: u64,
    row_cap: usize,
    byte_cap: usize,
    title: String,
    cursor_visible: bool,
    bracketed_paste: bool,
    /// Private modes the attach snapshot replays (cursor keys, mouse, focus).
    modes: Vec<u16>,
    app_keypad: bool,
    state: State,
    csi_private: bool,
    csi_ignore: bool,
    csi_params: Vec<Option<u16>>,
    csi_current: Option<u16>,
    osc: Vec<u8>,
    osc_overflow: bool,
    utf8: Vec<u8>,
    /// Raw bytes of a sequence or UTF-8 character not finished yet. An
    /// attach snapshot ends with them, so the live bytes that finish it are
    /// parsed the same way on the client.
    pending: Vec<u8>,
    pending_overflow: bool,
    /// Scroll region, inclusive (DECSTBM).
    top: usize,
    bottom: usize,
    /// DECAWM (on by default), IRM insert mode, DECOM origin mode.
    autowrap: bool,
    insert: bool,
    origin: bool,
    /// The last printed character, for REP.
    last_char: Option<char>,
}

impl Vt {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::with_caps(cols, rows, SCROLLBACK_ROWS, SCROLLBACK_BYTES)
    }

    pub fn with_caps(cols: usize, rows: usize, row_cap: usize, byte_cap: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            primary: Screen::new(cols, rows),
            alternate: Screen::new(cols, rows),
            alt: false,
            pen: Pen::reset(),
            scrollback: VecDeque::new(),
            scroll_bytes: 0,
            alt_scrollback: VecDeque::new(),
            alt_scroll_bytes: 0,
            pushed: 0,
            row_cap,
            byte_cap,
            title: String::new(),
            cursor_visible: true,
            bracketed_paste: false,
            modes: Vec::new(),
            app_keypad: false,
            state: State::Ground,
            csi_private: false,
            csi_ignore: false,
            csi_params: Vec::new(),
            csi_current: None,
            osc: Vec::new(),
            osc_overflow: false,
            utf8: Vec::new(),
            pending: Vec::new(),
            pending_overflow: false,
            top: 0,
            bottom: rows - 1,
            autowrap: true,
            insert: false,
            origin: false,
            last_char: None,
        }
    }

    /// Whether private mode `mode` (as in `CSI ? mode h`) is on, for the
    /// modes a client must follow: 1 (cursor keys), 1000/1002/1003/1006
    /// (mouse), 2004 (bracketed paste).
    pub fn mode(&self, mode: u16) -> bool {
        if mode == 2004 {
            return self.bracketed_paste;
        }
        self.modes.contains(&mode)
    }

    pub fn cols(&self) -> u16 {
        self.cols as u16
    }

    pub fn rows(&self) -> u16 {
        self.rows as u16
    }

    pub fn cursor(&self) -> (u16, u16) {
        let screen = self.active();
        (screen.row as u16, screen.col as u16)
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    pub fn cell(&self, row: usize, col: usize) -> Cell {
        let screen = self.active();
        screen.cells[row * self.cols + col]
    }

    pub fn screen_lines(&self) -> Vec<String> {
        self.render_rows(self.active_rows())
    }

    pub fn history_lines(&self) -> Vec<String> {
        let history = if self.alt { &self.alt_scrollback } else { &self.scrollback };
        let mut rows: Vec<Vec<Cell>> = history.iter().cloned().collect();
        rows.extend(self.active_rows());
        self.render_rows(rows)
    }

    /// A fixed-height text viewport ending `back` rows before the live view.
    /// It is used by the app's embedded attach, which renders into its own
    /// frame instead of relying on the host terminal's scrollback.
    pub fn history_view_lines(&self, back: usize) -> Vec<String> {
        let rows = self.history_lines();
        let end = rows.len().saturating_sub(back.min(rows.len().saturating_sub(self.rows)));
        let start = end.saturating_sub(self.rows);
        rows[start..end].to_vec()
    }

    /// Whether the active screen has rows retained above its visible grid.
    pub fn has_scrollback(&self) -> bool {
        if self.alt { !self.alt_scrollback.is_empty() } else { !self.scrollback.is_empty() }
    }

    /// Draw a fixed-height viewport into retained output. `back` is the
    /// number of rows above the live screen; the returned frame always starts
    /// at row one and occupies exactly the current terminal height.
    pub fn scroll_view_ansi(&self, back: usize) -> Vec<u8> {
        let history_rows = if self.alt { &self.alt_scrollback } else { &self.scrollback };
        let mut history: Vec<Vec<Cell>> = history_rows.iter().cloned().collect();
        history.extend(self.active_rows());
        let end = history.len().saturating_sub(back.min(history.len().saturating_sub(self.rows)));
        let start = end.saturating_sub(self.rows);
        let rows = &history[start..end];
        let mut out = String::from("\x1b[0m\x1b[?1049l\x1b[H\x1b[2J");
        for (i, row) in rows.iter().enumerate() {
            out.push_str(&format!("\x1b[{};1H", i + 1));
            render_row(&mut out, row);
        }
        out.push_str("\x1b[?25h");
        out.into_bytes()
    }

    /// True while the program uses the alternate screen (a full-screen TUI).
    pub fn alt_screen(&self) -> bool {
        self.alt
    }

    /// The line number of the screen's top row.
    pub fn top_line(&self) -> u64 {
        self.pushed
    }

    /// The line number of the cursor's row (see `lines_since`).
    pub fn cursor_line(&self) -> u64 {
        self.pushed + self.active().row as u64
    }

    /// Lines numbered `since` and up: kept scrollback rows, then the screen
    /// rows, trailing blank rows dropped. Line numbers only grow as rows
    /// scroll off the top, so a cursor from an earlier call fetches only what
    /// came after it (rows still on screen may yet change). Returns the
    /// number of the first line given and the lines.
    pub fn lines_since(&self, since: u64) -> (u64, Vec<String>) {
        let kept = if self.alt { 0 } else { self.scrollback.len() as u64 };
        let oldest = self.pushed - kept;
        let first = since.max(oldest);
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        if !self.alt {
            let skip = (first - oldest) as usize;
            rows.extend(self.scrollback.iter().skip(skip).cloned());
        }
        let screen_from = first.saturating_sub(self.pushed) as usize;
        rows.extend(self.active_rows().into_iter().skip(screen_from));
        let lines = trim_trailing_empty(self.render_rows(rows));
        (first, lines)
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    /// Change the grid size. Rows are kept from the top unless the cursor
    /// would fall off the bottom; then the top rows scroll into history
    /// (primary screen only) so the cursor line stays visible.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.clamp(1, MAX_DIM);
        let rows = rows.clamp(1, MAX_DIM);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let (old_cols, old_rows) = (self.cols, self.rows);
        let (primary, gone) = resize_screen(&self.primary, old_cols, old_rows, cols, rows);
        let (alternate, _) = resize_screen(&self.alternate, old_cols, old_rows, cols, rows);
        self.primary = primary;
        self.alternate = alternate;
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bottom = rows - 1;
        for row in gone {
            self.push_scrollback(row);
        }
    }

    /// Bytes that redraw this screen, with colors, on a fresh terminal of
    /// the same size: up to `history` scrollback rows (primary screen only),
    /// then the visible grid, cursor, replayed modes, and the current pen.
    pub fn snapshot_ansi(&self, history: usize) -> Vec<u8> {
        let mut out = String::from("\x1b[0m");
        if self.alt {
            out.push_str("\x1b[?1049h");
            let skip = self.alt_scrollback.len().saturating_sub(history);
            if skip < self.alt_scrollback.len() {
                out.push_str("\x1b[H\x1b[2J");
                for row in self.alt_scrollback.iter().skip(skip) {
                    render_row(&mut out, row);
                    out.push_str("\r\n");
                }
                for _ in 0..self.rows { out.push('\n'); }
            }
            out.push_str("\x1b[H\x1b[2J");
        } else if !self.scrollback.is_empty() {
            out.push_str("\x1b[H\x1b[2J");
            let skip = self.scrollback.len().saturating_sub(history);
            for row in self.scrollback.iter().skip(skip) {
                render_row(&mut out, row);
                out.push_str("\r\n");
            }
            // Scroll the history rows off the visible screen.
            for _ in 0..self.rows {
                out.push('\n');
            }
        }
        out.push_str("\x1b[H\x1b[2J");
        for (index, row) in self.active().cells.chunks(self.cols).enumerate() {
            if row.iter().all(is_plain_blank) {
                continue;
            }
            out.push_str(&format!("\x1b[{};1H", index + 1));
            render_row(&mut out, row);
        }
        let (row, col) = self.cursor();
        out.push_str(&format!("\x1b[{};{}H", row + 1, col + 1));
        if !self.cursor_visible {
            out.push_str("\x1b[?25l");
        }
        for mode in &self.modes {
            out.push_str(&format!("\x1b[?{mode}h"));
        }
        if self.app_keypad {
            out.push_str("\x1b=");
        }
        out.push_str(&sgr_text(&Cell::from_pen(' ', self.pen)));
        let mut bytes = out.into_bytes();
        bytes.extend(self.pending_prefix());
        bytes
    }

    fn active(&self) -> &Screen {
        if self.alt {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn active_mut(&mut self) -> &mut Screen {
        if self.alt {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    fn active_rows(&self) -> Vec<Vec<Cell>> {
        let screen = self.active();
        screen
            .cells
            .chunks(self.cols)
            .map(|chunk| chunk.to_vec())
            .collect()
    }

    fn render_rows(&self, rows: Vec<Vec<Cell>>) -> Vec<String> {
        rows.into_iter().map(|row| line_text(&row)).collect()
    }

    fn byte(&mut self, b: u8) {
        self.note_pending(b);
        self.step(b);
        if matches!(self.state, State::Ground) && self.utf8.is_empty() {
            self.pending.clear();
            self.pending_overflow = false;
        }
    }

    fn note_pending(&mut self, b: u8) {
        // A C0 control inside a CSI runs at once and is already in the
        // grid; replaying it would run it twice.
        if matches!(self.state, State::Csi) && b < 0x20 && b != 0x1b && b != 0x18 && b != 0x1a {
            return;
        }
        if self.pending.len() < PENDING_CAP {
            self.pending.push(b);
        } else {
            self.pending_overflow = true;
        }
    }

    /// Bytes that put a fresh parser in the state this one is in.
    fn pending_prefix(&self) -> Vec<u8> {
        if !self.pending_overflow {
            return self.pending.clone();
        }
        // Too long to replay: open the same kind of sequence instead.
        match self.state {
            State::Ground => self.utf8.clone(),
            State::Esc => b"\x1b".to_vec(),
            State::EscIntermediate => b"\x1b(".to_vec(),
            State::Csi => b"\x1b[".to_vec(),
            State::Osc => b"\x1b]".to_vec(),
            State::SkipString => b"\x1bP".to_vec(),
            State::SkipStringEsc => b"\x1bP\x1b".to_vec(),
        }
    }

    fn step(&mut self, b: u8) {
        match self.state {
            State::Ground => self.ground(b),
            State::Esc => self.esc(b),
            State::EscIntermediate => self.esc_intermediate(b),
            State::Csi => self.csi(b),
            State::Osc => self.osc(b),
            State::SkipString => self.skip_string(b),
            State::SkipStringEsc => self.skip_string_esc(b),
        }
    }

    fn ground(&mut self, b: u8) {
        if !self.utf8.is_empty() {
            self.utf8.push(b);
            if let Some(ch) = take_utf8(&mut self.utf8) {
                self.write_char(ch);
            }
            return;
        }
        match b {
            0x1b => self.state = State::Esc,
            b'\n' => self.linefeed(),
            b'\r' => self.carriage_return(),
            0x08 => self.backspace(),
            b'\t' => self.tab(),
            0x07 => {}
            0x00..=0x1f | 0x7f => {}
            0x20..=0x7e => self.write_char(b as char),
            _ => {
                self.utf8.push(b);
                if let Some(ch) = take_utf8(&mut self.utf8) {
                    self.write_char(ch);
                }
            }
        }
    }

    fn esc(&mut self, b: u8) {
        match b {
            b'[' => {
                self.csi_private = false;
                self.csi_ignore = false;
                self.csi_params.clear();
                self.csi_current = None;
                self.state = State::Csi;
            }
            b']' => {
                self.osc.clear();
                self.osc_overflow = false;
                self.state = State::Osc;
            }
            // DCS / PM / APC / SOS: ignore through ST.
            b'P' | b'X' | b'^' | b'_' => self.state = State::SkipString,
            b'=' => {
                self.app_keypad = true;
                self.state = State::Ground;
            }
            b'>' => {
                self.app_keypad = false;
                self.state = State::Ground;
            }
            b'7' => {
                self.save_cursor();
                self.state = State::Ground;
            }
            b'8' => {
                self.restore_cursor();
                self.state = State::Ground;
            }
            // IND, NEL, RI, RIS.
            b'D' => {
                self.state = State::Ground;
                self.linefeed();
            }
            b'E' => {
                self.state = State::Ground;
                self.carriage_return();
                self.linefeed();
            }
            b'M' => {
                self.state = State::Ground;
                self.reverse_index();
            }
            b'c' => {
                self.state = State::Ground;
                self.hard_reset();
            }
            // Character set selection and the like: no effect on the text,
            // but the final byte belongs to the sequence and is not printed.
            0x20..=0x2f => self.state = State::EscIntermediate,
            0x18 | 0x1a => self.state = State::Ground,
            _ => self.state = State::Ground,
        }
    }

    fn esc_intermediate(&mut self, b: u8) {
        match b {
            0x20..=0x2f => {}
            0x1b => self.state = State::Esc,
            0x00..=0x1f => {
                if b == 0x18 || b == 0x1a {
                    self.state = State::Ground;
                } else {
                    self.ground(b);
                    self.state = State::EscIntermediate;
                }
            }
            _ => self.state = State::Ground,
        }
    }

    fn save_cursor(&mut self) {
        let screen = self.active_mut();
        screen.saved = Some((screen.row, screen.col));
    }

    fn restore_cursor(&mut self) {
        let (row, col) = self.active().saved.unwrap_or((0, 0));
        self.set_cursor(row, col);
    }

    fn csi(&mut self, b: u8) {
        match b {
            0x00..=0x1f => {
                // Execute C0 and keep the sequence open, except CAN/SUB.
                if b == 0x18 || b == 0x1a {
                    self.state = State::Ground;
                } else {
                    let saved = std::mem::replace(&mut self.state, State::Ground);
                    self.ground(b);
                    if matches!(self.state, State::Ground) {
                        self.state = saved;
                    }
                }
            }
            0x30..=0x39 => {
                let digit = (b - b'0') as u16;
                self.csi_current = Some(
                    self.csi_current
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(digit),
                );
            }
            b';' => {
                if self.csi_params.len() < MAX_CSI_PARAMS {
                    self.csi_params.push(self.csi_current);
                } else {
                    self.csi_ignore = true;
                }
                self.csi_current = None;
            }
            b'?' if self.csi_params.is_empty() && self.csi_current.is_none() && !self.csi_private => {
                self.csi_private = true;
            }
            0x3c..=0x3f => self.csi_ignore = true,
            0x20..=0x2f => self.csi_ignore = true,
            0x40..=0x7e => {
                if self.csi_params.len() < MAX_CSI_PARAMS {
                    self.csi_params.push(self.csi_current);
                } else {
                    self.csi_ignore = true;
                }
                let params = std::mem::take(&mut self.csi_params);
                let private = self.csi_private;
                let ignore = self.csi_ignore;
                self.state = State::Ground;
                if !ignore {
                    self.dispatch_csi(b, private, &params);
                }
            }
            _ => self.state = State::Ground,
        }
    }

    fn dispatch_csi(&mut self, final_byte: u8, private: bool, params: &[Option<u16>]) {
        if private {
            if final_byte == b'h' || final_byte == b'l' {
                let on = final_byte == b'h';
                for p in param_numbers(params) {
                    match p {
                        25 => self.cursor_visible = on,
                        47 | 1049 => self.set_alternate(on),
                        2004 => self.bracketed_paste = on,
                        6 => {
                            self.origin = on;
                            self.home();
                        }
                        7 => self.autowrap = on,
                        _ => {}
                    }
                    if REPLAYED_MODES.contains(&p) {
                        self.modes.retain(|m| *m != p);
                        if on {
                            self.modes.push(p);
                        }
                    }
                }
            }
            return;
        }
        match final_byte {
            b'A' => self.move_row(-(motion(params) as isize)),
            b'B' | b'e' => self.move_row(motion(params) as isize),
            b'a' => self.move_col(motion(params) as isize),
            b'E' => {
                self.move_row(motion(params) as isize);
                self.carriage_return();
            }
            b'F' => {
                self.move_row(-(motion(params) as isize));
                self.carriage_return();
            }
            b'`' => self.set_col(one_based(params.first().copied().flatten())),
            b'd' => {
                let row = one_based(params.first().copied().flatten());
                let col = self.active().col;
                self.set_cursor_origin(row, col);
            }
            b'@' => self.insert_chars(motion(params)),
            b'P' => self.delete_chars(motion(params)),
            b'X' => self.erase_chars(motion(params)),
            b'L' => self.insert_lines(motion(params)),
            b'M' => self.delete_lines(motion(params)),
            b'b' => {
                if let Some(ch) = self.last_char {
                    for _ in 0..motion(params).min(10_000) {
                        self.write_char(ch);
                    }
                }
            }
            b'r' => {
                let top = one_based(params.first().copied().flatten());
                let bottom = match params.get(1).copied().flatten() {
                    None | Some(0) => self.rows - 1,
                    Some(n) => (n as usize).min(self.rows) - 1,
                };
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.home();
                }
            }
            b'h' | b'l' => {
                if param_numbers(params).contains(&4) {
                    self.insert = final_byte == b'h';
                }
            }
            b'C' => self.move_col(motion(params) as isize),
            b'D' => self.move_col(-(motion(params) as isize)),
            b'G' => self.set_col(one_based(params.first().copied().flatten())),
            b'H' | b'f' => {
                let row = one_based(params.first().copied().flatten());
                let col = one_based(params.get(1).copied().flatten());
                self.set_cursor_origin(row, col);
            }
            b'J' => self.erase_display(params.first().copied().flatten().unwrap_or(0)),
            b'K' => self.erase_line(params.first().copied().flatten().unwrap_or(0)),
            b'S' => self.scroll_up(motion(params)),
            b'T' => self.scroll_down(motion(params)),
            b'm' => self.sgr(params),
            b's' if params.iter().all(|p| p.is_none()) => self.save_cursor(),
            b'u' if params.iter().all(|p| p.is_none()) => self.restore_cursor(),
            _ => {}
        }
    }

    fn osc(&mut self, b: u8) {
        if b == 0x07 {
            self.finish_osc();
            return;
        }
        if b == 0x1b {
            self.state = State::SkipStringEsc;
            // Distinguish title OSC from a generic skip by finishing if the
            // next byte is `\`. Stash that this OSC was real via state.
            // `SkipStringEsc` is shared; a flag on the struct records origin.
            self.osc_was_title();
            return;
        }
        if self.osc.len() < 512 {
            self.osc.push(b);
        } else {
            self.osc_overflow = true;
        }
    }

    fn osc_was_title(&mut self) {
        // Reuse csi_ignore as "this string is an OSC title" while skipping ST.
        self.csi_ignore = true;
    }

    fn skip_string(&mut self, b: u8) {
        if b == 0x07 {
            self.state = State::Ground;
            return;
        }
        if b == 0x1b {
            self.csi_ignore = false;
            self.state = State::SkipStringEsc;
        }
    }

    fn skip_string_esc(&mut self, b: u8) {
        if b == b'\\' && self.csi_ignore {
            self.finish_osc();
            return;
        }
        if b == b'\\' {
            self.state = State::Ground;
            return;
        }
        // Not ST. If we came from OSC, keep collecting when it is still OSC.
        if self.csi_ignore {
            self.osc.push(0x1b);
            self.state = State::Osc;
            self.osc(b);
        } else {
            self.state = State::SkipString;
        }
    }

    fn finish_osc(&mut self) {
        self.state = State::Ground;
        if self.osc_overflow {
            self.osc.clear();
            return;
        }
        let text = String::from_utf8_lossy(&self.osc);
        let Some((cmd, rest)) = text.split_once(';') else {
            return;
        };
        if cmd == "0" || cmd == "2" {
            let mut title = String::new();
            for ch in rest.chars().take(256) {
                if !ch.is_control() {
                    title.push(ch);
                }
            }
            self.title = title;
        }
        self.osc.clear();
    }

    fn write_char(&mut self, ch: char) {
        let width = crate::width::char_width(ch);
        if width == 0 {
            // Combining marks, joiners, and variation selectors take no cell.
            return;
        }
        if self.active().wrap {
            self.active_mut().wrap = false;
            self.active_mut().col = 0;
            self.linefeed_inner();
        }
        let pen = self.pen;
        if width == 2 && self.cols < 2 {
            return;
        }
        if width == 2 && self.active().col + 1 >= self.cols {
            // No room for both halves: wrap first (or stay, without autowrap).
            if self.autowrap {
                let (row, col) = (self.active().row, self.active().col);
                self.clear_wide_at(row, col);
                self.put(row, col, Cell::erased(pen));
                self.active_mut().col = 0;
                self.linefeed_inner();
            } else {
                self.active_mut().col = self.cols - 2;
            }
        }
        let col = self.active().col;
        let row = self.active().row;
        if self.insert {
            self.shift_right(row, col, width);
        }
        self.clear_wide_at(row, col);
        if width == 2 {
            self.clear_wide_at(row, col + 1);
        }
        self.put(row, col, Cell::from_pen(ch, pen));
        if width == 2 {
            self.put(row, col + 1, Cell::from_pen(WIDE_TAIL, pen));
        }
        self.last_char = Some(ch);
        if col + width >= self.cols {
            self.active_mut().col = self.cols - 1;
            self.active_mut().wrap = self.autowrap;
        } else {
            self.active_mut().col = col + width;
        }
    }

    /// Writing over half of a wide character blanks its other half.
    fn clear_wide_at(&mut self, row: usize, col: usize) {
        let cols = self.cols;
        if col >= cols {
            return;
        }
        let screen = self.active_mut();
        let i = row * cols + col;
        if screen.cells[i].ch == WIDE_TAIL && col > 0 {
            let bg = screen.cells[i - 1].bg;
            screen.cells[i - 1] = Cell { bg, ..Cell::blank() };
        } else if col + 1 < cols && screen.cells[i + 1].ch == WIDE_TAIL {
            let bg = screen.cells[i + 1].bg;
            screen.cells[i + 1] = Cell { bg, ..Cell::blank() };
        }
    }

    fn shift_right(&mut self, row: usize, col: usize, n: usize) {
        let cols = self.cols;
        let blank = Cell::erased(self.pen);
        let screen = self.active_mut();
        let line = &mut screen.cells[row * cols..(row + 1) * cols];
        let n = n.min(cols - col);
        line[col..].rotate_right(n);
        for cell in &mut line[col..col + n] {
            *cell = blank;
        }
        if line[cols - 1].ch != WIDE_TAIL && crate::width::char_width(line[cols - 1].ch) == 2 {
            line[cols - 1] = blank;
        }
    }

    fn insert_chars(&mut self, n: usize) {
        let (row, col) = (self.active().row, self.active().col);
        self.clear_wide_at(row, col);
        let cols = self.cols;
        if self.active().cells[row * cols + col].ch == WIDE_TAIL {
            let blank = Cell::erased(self.pen);
            self.put(row, col, blank);
        }
        self.shift_right(row, col, n);
    }

    fn delete_chars(&mut self, n: usize) {
        let cols = self.cols;
        let (row, col) = (self.active().row, self.active().col);
        self.clear_wide_at(row, col);
        let blank = Cell::erased(self.pen);
        let screen = self.active_mut();
        screen.wrap = false;
        let line = &mut screen.cells[row * cols..(row + 1) * cols];
        let n = n.min(cols - col);
        line[col..].rotate_left(n);
        for cell in &mut line[cols - n..] {
            *cell = blank;
        }
        if line[col].ch == WIDE_TAIL {
            line[col] = blank;
        }
    }

    fn erase_chars(&mut self, n: usize) {
        let cols = self.cols;
        let (row, col) = (self.active().row, self.active().col);
        let end = (col + n).min(cols);
        self.clear_wide_at(row, col);
        if end > 0 {
            self.clear_wide_at(row, end - 1);
        }
        let blank = Cell::erased(self.pen);
        self.fill_row(row, col, end, blank);
    }

    /// IL: blank lines at the cursor, pushing the region's lines down.
    fn insert_lines(&mut self, n: usize) {
        let row = self.active().row;
        if row < self.top || row > self.bottom {
            return;
        }
        let (cols, bottom) = (self.cols, self.bottom);
        let n = n.min(bottom + 1 - row);
        let blank = Cell::erased(self.pen);
        let screen = self.active_mut();
        let region = &mut screen.cells[row * cols..(bottom + 1) * cols];
        region.rotate_right(n * cols);
        for cell in &mut region[..n * cols] {
            *cell = blank;
        }
        screen.col = 0;
        screen.wrap = false;
    }

    /// DL: remove lines at the cursor, pulling the region's lines up.
    fn delete_lines(&mut self, n: usize) {
        let row = self.active().row;
        if row < self.top || row > self.bottom {
            return;
        }
        let (cols, bottom) = (self.cols, self.bottom);
        let n = n.min(bottom + 1 - row);
        let blank = Cell::erased(self.pen);
        let screen = self.active_mut();
        let region = &mut screen.cells[row * cols..(bottom + 1) * cols];
        region.rotate_left(n * cols);
        let len = region.len();
        for cell in &mut region[len - n * cols..] {
            *cell = blank;
        }
        screen.col = 0;
        screen.wrap = false;
    }

    fn reverse_index(&mut self) {
        let row = self.active().row;
        if row == self.top {
            self.scroll_down(1);
        } else if row > 0 {
            self.active_mut().row = row - 1;
            self.active_mut().wrap = false;
        }
    }

    fn home(&mut self) {
        let row = if self.origin { self.top } else { 0 };
        self.set_cursor(row, 0);
    }

    /// CUP and VPA: rows count from the region's top in origin mode.
    fn set_cursor_origin(&mut self, row: usize, col: usize) {
        if self.origin {
            let row = (self.top + row).min(self.bottom);
            self.set_cursor(row, col);
        } else {
            self.set_cursor(row, col);
        }
    }

    fn hard_reset(&mut self) {
        let (cols, rows) = (self.cols, self.rows);
        self.primary = Screen::new(cols, rows);
        self.alternate = Screen::new(cols, rows);
        self.alt = false;
        self.pen = Pen::reset();
        self.top = 0;
        self.bottom = rows - 1;
        self.autowrap = true;
        self.insert = false;
        self.origin = false;
        self.cursor_visible = true;
        self.bracketed_paste = false;
        self.modes.clear();
        self.app_keypad = false;
    }

    fn put(&mut self, row: usize, col: usize, cell: Cell) {
        let cols = self.cols;
        let screen = self.active_mut();
        screen.cells[row * cols + col] = cell;
    }

    fn carriage_return(&mut self) {
        let screen = self.active_mut();
        screen.col = 0;
        screen.wrap = false;
    }

    fn backspace(&mut self) {
        let screen = self.active_mut();
        screen.wrap = false;
        if screen.col > 0 {
            screen.col -= 1;
        }
    }

    fn tab(&mut self) {
        let cols = self.cols;
        let (row, start) = {
            let screen = self.active_mut();
            screen.wrap = false;
            (screen.row, screen.col)
        };
        let next = start.saturating_add(8) & !7;
        if next >= cols {
            let screen = self.active_mut();
            screen.col = cols - 1;
            screen.wrap = true;
        } else {
            let pen = self.pen;
            for col in start..next {
                self.put(row, col, Cell::from_pen(' ', pen));
            }
            self.active_mut().col = next;
        }
    }

    fn linefeed(&mut self) {
        self.active_mut().wrap = false;
        self.linefeed_inner();
    }

    fn linefeed_inner(&mut self) {
        let row = self.active().row;
        if row == self.bottom {
            self.scroll_up(1);
        } else if row + 1 < self.rows {
            self.active_mut().row += 1;
        }
    }

    fn move_row(&mut self, delta: isize) {
        let rows = self.rows as isize;
        let (top, bottom) = (self.top as isize, self.bottom as isize);
        let screen = self.active_mut();
        let row = screen.row as isize;
        // Inside the scroll region the cursor stops at its margins.
        let lo = if row >= top { top } else { 0 };
        let hi = if row <= bottom { bottom } else { rows - 1 };
        let next = (row + delta).clamp(lo, hi) as usize;
        screen.row = next;
        screen.wrap = false;
    }

    fn move_col(&mut self, delta: isize) {
        let cols = self.cols as isize;
        let screen = self.active_mut();
        let next = (screen.col as isize + delta).clamp(0, cols - 1) as usize;
        screen.col = next;
        screen.wrap = false;
    }

    fn set_col(&mut self, col: usize) {
        let cols = self.cols;
        let screen = self.active_mut();
        screen.col = col.min(cols - 1);
        screen.wrap = false;
    }

    fn set_cursor(&mut self, row: usize, col: usize) {
        let rows = self.rows;
        let cols = self.cols;
        let screen = self.active_mut();
        screen.row = row.min(rows - 1);
        screen.col = col.min(cols - 1);
        screen.wrap = false;
    }

    fn erase_display(&mut self, mode: u16) {
        let cols = self.cols;
        let rows = self.rows;
        let (row, col) = {
            let s = self.active();
            (s.row, s.col)
        };
        let blank = Cell::erased(self.pen);
        match mode {
            1 => {
                for r in 0..row {
                    self.fill_row(r, 0, cols, blank);
                }
                self.fill_row(row, 0, col + 1, blank);
            }
            2 => {
                for r in 0..rows {
                    self.fill_row(r, 0, cols, blank);
                }
            }
            3 => {
                self.scrollback.clear();
                self.scroll_bytes = 0;
            }
            _ => {
                self.fill_row(row, col, cols, blank);
                for r in (row + 1)..rows {
                    self.fill_row(r, 0, cols, blank);
                }
            }
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let cols = self.cols;
        let (row, col) = {
            let s = self.active();
            (s.row, s.col)
        };
        let blank = Cell::erased(self.pen);
        self.clear_wide_at(row, col);
        match mode {
            1 => self.fill_row(row, 0, col + 1, blank),
            2 => self.fill_row(row, 0, cols, blank),
            _ => self.fill_row(row, col, cols, blank),
        }
    }

    fn fill_row(&mut self, row: usize, from: usize, to: usize, cell: Cell) {
        let cols = self.cols;
        let screen = self.active_mut();
        for col in from..to {
            screen.cells[row * cols + col] = cell;
        }
    }

    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.rows);
        if self.top != 0 || self.bottom != self.rows - 1 {
            // A partial region scrolls on its own; nothing goes to history.
            let (cols, top, bottom) = (self.cols, self.top, self.bottom);
            let n = n.min(bottom + 1 - top);
            let blank = Cell::erased(self.pen);
            let screen = self.active_mut();
            let region = &mut screen.cells[top * cols..(bottom + 1) * cols];
            region.rotate_left(n * cols);
            let len = region.len();
            for cell in &mut region[len - n * cols..] {
                *cell = blank;
            }
            return;
        }
        for _ in 0..n {
            let row = self.take_top_row();
            if self.alt {
                self.push_alt_scrollback(row);
            } else {
                self.push_scrollback(row);
            }
            self.push_blank_row();
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.rows);
        let cols = self.cols;
        if self.top != 0 || self.bottom != self.rows - 1 {
            let (top, bottom) = (self.top, self.bottom);
            let n = n.min(bottom + 1 - top);
            let blank = Cell::erased(self.pen);
            let screen = self.active_mut();
            let region = &mut screen.cells[top * cols..(bottom + 1) * cols];
            region.rotate_right(n * cols);
            for cell in &mut region[..n * cols] {
                *cell = blank;
            }
            return;
        }
        for _ in 0..n {
            let screen = self.active_mut();
            let len = screen.cells.len();
            screen.cells.truncate(len - cols);
            let mut blank = vec![Cell::blank(); cols];
            blank.append(&mut screen.cells);
            screen.cells = blank;
        }
    }

    fn take_top_row(&mut self) -> Vec<Cell> {
        let cols = self.cols;
        let screen = self.active_mut();
        screen.cells.drain(0..cols).collect()
    }

    fn push_blank_row(&mut self) {
        let cols = self.cols;
        self.active_mut()
            .cells
            .extend(std::iter::repeat(Cell::blank()).take(cols));
    }

    fn push_scrollback(&mut self, row: Vec<Cell>) {
        self.pushed = self.pushed.saturating_add(1);
        let cost = row.len().saturating_mul(std::mem::size_of::<Cell>());
        self.scrollback.push_back(row);
        self.scroll_bytes = self.scroll_bytes.saturating_add(cost);
        while self.scrollback.len() > self.row_cap
            || (self.scroll_bytes > self.byte_cap && !self.scrollback.is_empty())
        {
            if let Some(old) = self.scrollback.pop_front() {
                let cost = old.len().saturating_mul(std::mem::size_of::<Cell>());
                self.scroll_bytes = self.scroll_bytes.saturating_sub(cost);
            }
        }
    }

    fn push_alt_scrollback(&mut self, row: Vec<Cell>) {
        let cost = row.len().saturating_mul(std::mem::size_of::<Cell>());
        self.alt_scrollback.push_back(row);
        self.alt_scroll_bytes = self.alt_scroll_bytes.saturating_add(cost);
        while self.alt_scrollback.len() > self.row_cap
            || (self.alt_scroll_bytes > self.byte_cap && !self.alt_scrollback.is_empty())
        {
            if let Some(old) = self.alt_scrollback.pop_front() {
                let cost = old.len().saturating_mul(std::mem::size_of::<Cell>());
                self.alt_scroll_bytes = self.alt_scroll_bytes.saturating_sub(cost);
            }
        }
    }

    fn set_alternate(&mut self, on: bool) {
        if on == self.alt {
            return;
        }
        if on {
            self.alternate = Screen::new(self.cols, self.rows);
            self.alt_scrollback.clear();
            self.alt_scroll_bytes = 0;
            self.alt = true;
        } else {
            self.alt = false;
        }
        self.top = 0;
        self.bottom = self.rows - 1;
    }

    fn sgr(&mut self, params: &[Option<u16>]) {
        let nums: Vec<u16> = if params.is_empty() {
            vec![0]
        } else {
            params.iter().map(|p| p.unwrap_or(0)).collect()
        };
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => self.pen = Pen::reset(),
                1 => self.pen.flags |= FLAG_BOLD,
                2 => self.pen.flags |= FLAG_DIM,
                3 => self.pen.flags |= FLAG_ITALIC,
                4 => self.pen.flags |= FLAG_UNDERLINE,
                7 => self.pen.flags |= FLAG_INVERSE,
                9 => self.pen.flags |= FLAG_STRIKE,
                22 => self.pen.flags &= !(FLAG_BOLD | FLAG_DIM),
                23 => self.pen.flags &= !FLAG_ITALIC,
                29 => self.pen.flags &= !FLAG_STRIKE,
                24 => self.pen.flags &= !FLAG_UNDERLINE,
                27 => self.pen.flags &= !FLAG_INVERSE,
                30..=37 => self.pen.fg = Color::Indexed((nums[i] - 30) as u8),
                40..=47 => self.pen.bg = Color::Indexed((nums[i] - 40) as u8),
                90..=97 => self.pen.fg = Color::Indexed((nums[i] - 90 + 8) as u8),
                100..=107 => self.pen.bg = Color::Indexed((nums[i] - 100 + 8) as u8),
                39 => self.pen.fg = Color::Default,
                49 => self.pen.bg = Color::Default,
                38 | 48 => {
                    let fg = nums[i] == 38;
                    if nums.get(i + 1) == Some(&5) {
                        if let Some(&n) = nums.get(i + 2) {
                            let color = Color::Indexed(n.min(255) as u8);
                            if fg {
                                self.pen.fg = color;
                            } else {
                                self.pen.bg = color;
                            }
                            i += 3;
                            continue;
                        }
                    }
                    if nums.get(i + 1) == Some(&2) {
                        if let (Some(&r), Some(&g), Some(&b)) =
                            (nums.get(i + 2), nums.get(i + 3), nums.get(i + 4))
                        {
                            let color = Color::Rgb(r.min(255) as u8, g.min(255) as u8, b.min(255) as u8);
                            if fg {
                                self.pen.fg = color;
                            } else {
                                self.pen.bg = color;
                            }
                            i += 5;
                            continue;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

fn resize_screen(
    screen: &Screen,
    old_cols: usize,
    old_rows: usize,
    cols: usize,
    rows: usize,
) -> (Screen, Vec<Vec<Cell>>) {
    let shift = if screen.row >= rows { screen.row + 1 - rows } else { 0 };
    let gone: Vec<Vec<Cell>> = (0..shift)
        .map(|r| screen.cells[r * old_cols..(r + 1) * old_cols].to_vec())
        .collect();
    let mut next = Screen::new(cols, rows);
    let keep = cols.min(old_cols);
    for r in 0..rows {
        let src = r + shift;
        if src >= old_rows {
            break;
        }
        let from = &screen.cells[src * old_cols..src * old_cols + keep];
        next.cells[r * cols..r * cols + keep].copy_from_slice(from);
    }
    next.row = screen.row - shift;
    next.col = screen.col.min(cols - 1);
    next.wrap = false;
    next.saved = screen
        .saved
        .map(|(r, c)| (r.saturating_sub(shift).min(rows - 1), c.min(cols - 1)));
    (next, gone)
}

fn is_plain_blank(cell: &Cell) -> bool {
    cell.ch == ' ' && !cell.inverse && !cell.underline && cell.bg == Color::Default
}

/// Append one row with SGR changes; trailing plain blanks are dropped.
fn render_row(out: &mut String, row: &[Cell]) {
    let end = row.iter().rposition(|cell| !is_plain_blank(cell)).map_or(0, |i| i + 1);
    let mut pen = Cell::blank();
    for cell in &row[..end] {
        if cell.ch == WIDE_TAIL {
            continue;
        }
        if !same_style(cell, &pen) {
            out.push_str(&sgr_text(cell));
            pen = *cell;
        }
        out.push(if cell.ch.is_control() { ' ' } else { cell.ch });
    }
    if !same_style(&pen, &Cell::blank()) {
        out.push_str("\x1b[0m");
    }
}

fn same_style(a: &Cell, b: &Cell) -> bool {
    a.bold == b.bold
        && a.dim == b.dim
        && a.italic == b.italic
        && a.strike == b.strike
        && a.underline == b.underline
        && a.inverse == b.inverse
        && a.fg == b.fg
        && a.bg == b.bg
}

fn sgr_text(cell: &Cell) -> String {
    let mut parts = vec!["0".to_string()];
    if cell.bold {
        parts.push("1".into());
    }
    if cell.dim {
        parts.push("2".into());
    }
    if cell.italic {
        parts.push("3".into());
    }
    if cell.strike {
        parts.push("9".into());
    }
    if cell.underline {
        parts.push("4".into());
    }
    if cell.inverse {
        parts.push("7".into());
    }
    color_params(&mut parts, cell.fg, 30, 90, 38);
    color_params(&mut parts, cell.bg, 40, 100, 48);
    format!("\x1b[{}m", parts.join(";"))
}

fn color_params(parts: &mut Vec<String>, color: Color, base: u16, bright: u16, ext: u16) {
    match color {
        Color::Default => {}
        Color::Indexed(n) if n < 8 => parts.push((base + n as u16).to_string()),
        Color::Indexed(n) if n < 16 => parts.push((bright + n as u16 - 8).to_string()),
        Color::Indexed(n) => parts.push(format!("{ext};5;{n}")),
        Color::Rgb(r, g, b) => parts.push(format!("{ext};2;{r};{g};{b}")),
    }
}

fn line_text(row: &[Cell]) -> String {
    let mut text: String = row.iter().filter(|cell| cell.ch != WIDE_TAIL).map(|cell| cell.ch).collect();
    while text.ends_with(' ') {
        text.pop();
    }
    text
}

/// Drop trailing empty lines. Internal empty lines stay.
pub fn trim_trailing_empty(lines: Vec<String>) -> Vec<String> {
    let mut lines = lines;
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

pub fn last_nonempty(lines: &[String], n: usize) -> Vec<String> {
    let kept: Vec<String> = lines.iter().filter(|line| !line.is_empty()).cloned().collect();
    if n >= kept.len() {
        kept
    } else {
        kept[kept.len() - n..].to_vec()
    }
}

fn param_numbers(params: &[Option<u16>]) -> Vec<u16> {
    if params.is_empty() {
        vec![0]
    } else {
        params.iter().map(|p| p.unwrap_or(0)).collect()
    }
}

/// Cursor-motion count. Missing and zero both mean 1.
fn motion(params: &[Option<u16>]) -> usize {
    match params.first().copied().flatten() {
        None | Some(0) => 1,
        Some(n) => n as usize,
    }
}

fn one_based(value: Option<u16>) -> usize {
    match value {
        None | Some(0) => 0,
        Some(n) => (n as usize) - 1,
    }
}

fn take_utf8(buf: &mut Vec<u8>) -> Option<char> {
    let width = utf8_width(buf[0]);
    if width == 0 {
        buf.clear();
        return None;
    }
    if buf.len() < width {
        return None;
    }
    let ch = std::str::from_utf8(&buf[..width])
        .ok()
        .and_then(|s| s.chars().next())
        .unwrap_or('\u{fffd}');
    buf.drain(..width);
    Some(ch)
}

fn utf8_width(first: u8) -> usize {
    if first & 0x80 == 0 {
        1
    } else if first & 0xe0 == 0xc0 {
        2
    } else if first & 0xf0 == 0xe0 {
        3
    } else if first & 0xf8 == 0xf0 {
        4
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(vt: &Vt) -> Vec<String> {
        trim_trailing_empty(vt.screen_lines())
    }

    #[test]
    fn plain_text_cr_lf_bs_and_tab() {
        let mut vt = Vt::new(20, 4);
        vt.feed(b"ab\x08c\r\n");
        vt.feed(b"a\tb");
        let lines = visible(&vt);
        assert_eq!(lines[0], "ac");
        assert_eq!(lines[1], "a       b");
    }

    #[test]
    fn cursor_addressing_and_erase() {
        let mut vt = Vt::new(10, 4);
        vt.feed(b"abcdef");
        vt.feed(b"\x1b[1;2H");
        assert_eq!(vt.cursor(), (0, 1));
        vt.feed(b"Z");
        assert!(visible(&vt)[0].starts_with("aZ"));
        vt.feed(b"\x1b[2J");
        assert!(visible(&vt).is_empty() || visible(&vt).iter().all(|l| l.is_empty()));
        vt.feed(b"xy");
        vt.feed(b"\x1b[1K");
        let line = visible(&vt).into_iter().next().unwrap_or_default();
        assert!(!line.contains('x'));
    }

    #[test]
    fn implicit_scroll_keeps_capped_history() {
        let mut vt = Vt::with_caps(8, 2, 2, 10_000);
        vt.feed(b"a\r\nb\r\nc\r\nd\r\n");
        let history = trim_trailing_empty(vt.history_lines());
        assert!(history.iter().any(|l| l == "b") || history.iter().any(|l| l == "c") || history.iter().any(|l| l == "d"));
        assert!(vt.scrollback.len() <= 2);
        assert!(!history.iter().any(|l| l == "a"));
    }

    #[test]
    fn active_history_detects_retained_rows_on_each_screen() {
        let mut vt = Vt::new(10, 3);
        assert!(!vt.has_scrollback());
        vt.feed(b"a\r\nb\r\nc\r\nd");
        assert!(vt.has_scrollback());
        vt.feed(b"\x1b[?1049h");
        assert!(!vt.has_scrollback(), "alternate screen has no history yet");
        vt.feed(b"a\r\nb\r\nc\r\nd");
        assert!(vt.has_scrollback());
    }

    #[test]
    fn sgr_sets_bold_and_colors() {
        let mut vt = Vt::new(10, 2);
        vt.feed(b"\x1b[1;31mX\x1b[0m");
        let cell = vt.cell(0, 0);
        assert_eq!(cell.ch, 'X');
        assert!(cell.bold);
        assert_eq!(cell.fg, Color::Indexed(1));
        vt.feed(b"\x1b[4;7mY");
        let y = vt.cell(0, 1);
        assert!(y.underline && y.inverse);
        vt.feed(b"\x1b[38;5;200mZ");
        assert_eq!(vt.cell(0, 2).fg, Color::Indexed(200));
        vt.feed(b"\x1b[38;2;1;2;3mQ");
        assert_eq!(vt.cell(0, 3).fg, Color::Rgb(1, 2, 3));
    }

    #[test]
    fn alternate_screen_and_cursor_visibility() {
        let mut vt = Vt::new(10, 3);
        vt.feed(b"primary");
        vt.feed(b"\x1b[?1049h");
        vt.feed(b"ALT");
        assert_eq!(visible(&vt), vec!["ALT".to_string()]);
        vt.feed(b"\x1b[?25l");
        assert!(!vt.cursor_visible());
        vt.feed(b"\x1b[?1049l");
        assert_eq!(visible(&vt), vec!["primary".to_string()]);
        vt.feed(b"\x1b[?25h");
        assert!(vt.cursor_visible());
    }

    #[test]
    fn scroll_view_keeps_a_full_frame_for_primary_and_alternate_history() {
        for alt in [false, true] {
            let mut vt = Vt::new(12, 3);
            if alt { vt.feed(b"\x1b[?1049h"); }
            vt.feed(b"EARLY\r\nSECOND\r\nTHIRD\r\nFOURTH\r\nFIFTH\r\n");
            let frame = String::from_utf8(vt.scroll_view_ansi(3)).unwrap();
            assert!(frame.contains("\x1b[1;1HEARLY"), "{frame:?}");
            assert!(frame.contains("SECOND"), "{frame:?}");
            assert!(!frame.contains("\x1b[1;1H\x1b[2;1H"), "row one must be populated: {frame:?}");
        }
    }

    #[test]
    fn osc_title_and_split_sequences() {
        let mut vt = Vt::new(10, 2);
        vt.feed(b"\x1b]0;hello");
        assert_eq!(vt.title(), "");
        vt.feed(b"\x07");
        assert_eq!(vt.title(), "hello");
        vt.feed(b"\x1b]2;two");
        vt.feed(b"\x1b\\");
        assert_eq!(vt.title(), "two");

        vt.feed(b"\x1b");
        vt.feed(b"[1;1H");
        vt.feed(b"Z");
        assert_eq!(vt.cell(0, 0).ch, 'Z');

        vt.feed(b"\x1b[2");
        vt.feed(b"J");
        assert_eq!(vt.cell(0, 0).ch, ' ');

        // Unknown finals are consumed; the following graphic character remains.
        vt.feed(b"\x1b[1;1H\x1b[999~Z");
        assert_eq!(vt.cell(0, 0).ch, 'Z');
    }

    #[test]
    fn split_utf8_and_bel() {
        let mut vt = Vt::new(10, 2);
        vt.feed(&[0xc2]);
        assert_eq!(vt.cell(0, 0).ch, ' ');
        vt.feed(&[0xa9]);
        assert_eq!(vt.cell(0, 0).ch, '\u{a9}');
        vt.feed(b"\x07!");
        assert_eq!(vt.cell(0, 1).ch, '!');
    }

    #[test]
    fn byte_cap_drops_oldest_rows() {
        let mut vt = Vt::with_caps(4, 1, 50, std::mem::size_of::<Cell>() * 4);
        vt.feed(b"a\r\nb\r\nc\r\n");
        assert!(vt.scrollback.len() <= 1);
    }

    #[test]
    fn huge_csi_parameter_run_is_capped_and_ignored() {
        let mut vt = Vt::new(20, 4);
        vt.feed(b"ab");
        let mut flood = b"\x1b[".to_vec();
        flood.extend(std::iter::repeat(b';').take(1_000_000));
        vt.feed(&flood);
        assert!(vt.csi_params.len() <= MAX_CSI_PARAMS, "{}", vt.csi_params.len());
        assert!(vt.csi_params.capacity() <= 4 * MAX_CSI_PARAMS);
        // The final byte would home the cursor; the oversized sequence is dropped.
        vt.feed(b"H");
        assert_eq!(vt.cursor(), (0, 2));
        assert!(vt.csi_params.is_empty());
        vt.feed(b"c\x1b[1;1Hz");
        assert_eq!(visible(&vt)[0], "zbc");
    }

    #[test]
    fn snapshot_redraws_colors_cursor_and_modes() {
        let mut vt = Vt::new(20, 3);
        vt.feed(b"\x1b[?1h\x1b[?2004h\x1b=\x1b[1;31mRED\x1b[0m ok\x1b[38;2;1;2;3mT");
        let snap = String::from_utf8(vt.snapshot_ansi(100)).unwrap();
        assert!(snap.contains("\x1b[0;1;31mRED\x1b[0m ok"), "{snap:?}");
        assert!(snap.contains("\x1b[0;38;2;1;2;3mT"), "{snap:?}");
        assert!(snap.contains("\x1b[?1h") && snap.contains("\x1b[?2004h") && snap.contains("\x1b="));
        assert!(snap.ends_with("\x1b[1;8H\x1b[?1h\x1b[?2004h\x1b=\x1b[0;38;2;1;2;3m"), "{snap:?}");
        let mut copy = Vt::new(20, 3);
        copy.feed(snap.as_bytes());
        assert_eq!(visible(&copy), visible(&vt));
        assert_eq!(copy.cell(0, 0), vt.cell(0, 0));
        assert_eq!(copy.cursor(), vt.cursor());
        vt.feed(b"\x1b[?1l");
        assert!(!String::from_utf8(vt.snapshot_ansi(0)).unwrap().contains("\x1b[?1h"));
    }

    #[test]
    fn snapshot_carries_history_and_alternate_screen() {
        let mut vt = Vt::new(10, 2);
        vt.feed(b"one\r\ntwo\r\nthree");
        let snap = vt.snapshot_ansi(100);
        let mut copy = Vt::new(10, 2);
        copy.feed(&snap);
        assert_eq!(visible(&copy), visible(&vt));
        assert!(trim_trailing_empty(copy.history_lines()).contains(&"one".to_string()));
        vt.feed(b"\x1b[?1049hALT1\r\nALT2\r\nALT3\r\nALT4");
        let snap = String::from_utf8(vt.snapshot_ansi(100)).unwrap();
        assert!(snap.starts_with("\x1b[0m\x1b[?1049h"), "{snap:?}");
        assert!(!snap.contains("one"));
        let mut alt_copy = Vt::new(10, 2);
        alt_copy.feed(snap.as_bytes());
        assert_eq!(visible(&alt_copy), visible(&vt));
        assert!(trim_trailing_empty(alt_copy.history_lines()).contains(&"ALT1".to_string()));
    }

    #[test]
    fn resize_keeps_content_and_cursor_line() {
        let mut vt = Vt::new(10, 4);
        vt.feed(b"a\r\nb\r\nc\r\nd");
        vt.resize(5, 2);
        assert_eq!((vt.cols(), vt.rows()), (5, 2));
        assert_eq!(visible(&vt), vec!["c".to_string(), "d".to_string()]);
        assert_eq!(vt.cursor(), (1, 1));
        assert!(trim_trailing_empty(vt.history_lines()).starts_with(&["a".to_string(), "b".to_string()]));
        vt.resize(12, 6);
        assert_eq!(visible(&vt), vec!["c".to_string(), "d".to_string()]);
        vt.feed(b"\x1b[6;12HZ");
        assert_eq!(vt.cell(5, 11).ch, 'Z');
        vt.resize(0, 100_000);
        assert_eq!((vt.cols(), vt.rows()), (1, MAX_DIM as u16));
    }

    #[test]
    fn snapshot_carries_an_unfinished_sequence_to_the_live_bytes() {
        // A sequence split at the attach point is finished on the client,
        // not printed: CSI, UTF-8, and OSC.
        let cases: [(&[u8], &[u8]); 3] = [
            (b"ab\x1b[3", b"1mX"),
            (b"ab\xc2", b"\xa9X"),
            (b"ab\x1b]0;ti", b"tle\x07X"),
        ];
        for (before, after) in cases {
            let mut vt = Vt::new(20, 3);
            vt.feed(before);
            let mut client = Vt::new(20, 3);
            client.feed(&vt.snapshot_ansi(10));
            client.feed(after);
            vt.feed(after);
            assert_eq!(visible(&client), visible(&vt), "{before:?} + {after:?}");
            assert_eq!(client.cell(0, 2), vt.cell(0, 2));
        }
        let mut vt = Vt::new(20, 3);
        vt.feed(b"ab\x1b[3");
        let mut client = Vt::new(20, 3);
        client.feed(&vt.snapshot_ansi(10));
        client.feed(b"1mX");
        assert_eq!(client.cell(0, 2).fg, Color::Indexed(1));
        // A newline run inside the CSI is already in the grid: not replayed.
        let mut vt = Vt::new(20, 3);
        vt.feed(b"a\x1b[\n");
        assert!(!vt.snapshot_ansi(0).ends_with(b"\n"));
        assert!(vt.snapshot_ansi(0).ends_with(b"\x1b["));
        // Finished sequences leave nothing pending.
        vt.feed(b"m");
        assert!(vt.pending.is_empty());
    }

    #[test]
    fn charset_selection_prints_nothing_and_the_cursor_round_trips() {
        let mut vt = Vt::new(20, 4);
        // Claude Code's exit: reset the charset (`ESC ( B`, then SI), save the
        // cursor, reset the scroll region, restore it.
        vt.feed(b"ab\x1b(B\x0fcd\x1b)0\x1b#8e\x1b7\x1b[r\x1b8f");
        assert_eq!(visible(&vt)[0], "abcdef");
        assert_eq!(vt.cursor(), (0, 6));
        vt.feed(b"\x1b[3;5H\x1b7\x1b[H\x1b[2Bx\x1b8y\x1b[sZ\x1b[1;1H\x1b[u!");
        let lines = visible(&vt);
        assert_eq!(lines[2], "x   y!", "CSI u went back over the Z");
        // Split across feeds, and an ESC 8 with nothing saved goes home.
        let mut vt = Vt::new(10, 2);
        vt.feed(b"q\x1b(");
        vt.feed(b"Br\x1b[2;3H\x1b8s");
        assert_eq!(visible(&vt)[0], "sr");
    }

    #[test]
    fn claude_exit_bytes_leave_no_stray_letter() {
        // The tail of a real Claude Code /exit, then its resume note.
        let mut vt = Vt::new(40, 6);
        vt.feed(b"\x1b[38;2;177;185;249m\xe2\x9d\xaf /exit\x1b[39m\r\n\r\n\x1b[?2004l\x1b(B\x0f\x1b[?1016l\x1b[?7h\x1b[?25h\x1b7\x1b[r\x1b8\x1b]0;\x07\r\nResume this session with:\r\nclaude --resume abc\r\n");
        let text = visible(&vt).join("\n");
        assert!(!text.lines().any(|l| l.trim() == "B"), "{text}");
        assert!(text.contains("Resume this session with:"), "{text}");
    }

    #[test]
    fn line_cursors_only_grow() {
        let mut vt = Vt::new(10, 3);
        vt.feed(b"a\r\nb\r\n");
        assert_eq!(vt.lines_since(0), (0, vec!["a".to_string(), "b".to_string()]));
        assert_eq!(vt.cursor_line(), 2);
        vt.feed(b"c\r\nd\r\ne");
        // a and b scrolled off into history: numbers 0 and 1 still name them.
        assert_eq!(vt.cursor_line(), 4);
        let (first, lines) = vt.lines_since(2);
        assert_eq!((first, lines), (2, vec!["c".to_string(), "d".to_string(), "e".to_string()]));
        let (first, lines) = vt.lines_since(4);
        assert_eq!((first, lines), (4, vec!["e".to_string()]));
        // A capped history: a cursor older than what is kept starts at the oldest.
        let mut small = Vt::with_caps(10, 2, 1, 1 << 20);
        small.feed(b"1\r\n2\r\n3\r\n4");
        let (first, lines) = small.lines_since(0);
        assert_eq!(first, 1);
        assert_eq!(lines, vec!["2", "3", "4"]);
    }

    #[test]
    fn line_filters() {
        let lines = vec!["a".into(), "".into(), "b".into(), "".into()];
        assert_eq!(trim_trailing_empty(lines.clone()), vec!["a", "", "b"]);
        assert_eq!(last_nonempty(&lines, 1), vec!["b"]);
        assert_eq!(last_nonempty(&lines, 5), vec!["a", "b"]);
    }

    #[test]
    fn scroll_region_linefeed_and_reverse_index() {
        let mut vt = Vt::new(10, 5);
        vt.feed(b"top\r\n1\r\n2\r\n3\r\nbottom");
        vt.feed(b"\x1b[2;4r");
        assert_eq!(vt.cursor(), (0, 0), "DECSTBM homes the cursor");
        vt.feed(b"\x1b[4;1H\nX");
        let lines = vt.screen_lines();
        assert_eq!(lines[0], "top");
        assert_eq!(lines[1], "2", "the region scrolled up");
        assert_eq!(lines[3], "X");
        assert_eq!(lines[4], "bottom", "outside the region untouched");
        assert_eq!(vt.top_line(), 0, "a partial region adds no history");
        vt.feed(b"\x1b[2;1H\x1bMY");
        let lines = vt.screen_lines();
        assert_eq!(lines[1], "Y", "RI at the top margin scrolls the region down");
        assert_eq!(lines[2], "2");
        assert_eq!(lines[4], "bottom");
    }

    #[test]
    fn insert_delete_lines_and_chars() {
        let mut vt = Vt::new(8, 4);
        vt.feed(b"a\r\nb\r\nc\r\nd");
        vt.feed(b"\x1b[2;1H\x1b[L");
        assert_eq!(trim_trailing_empty(vt.screen_lines()), vec!["a", "", "b", "c"]);
        vt.feed(b"\x1b[M\x1b[M");
        assert_eq!(trim_trailing_empty(vt.screen_lines()), vec!["a", "c"]);
        let mut vt = Vt::new(10, 2);
        vt.feed(b"abcdef\x1b[1;3H\x1b[2@");
        assert_eq!(vt.screen_lines()[0], "ab  cdef");
        vt.feed(b"\x1b[3P");
        assert_eq!(vt.screen_lines()[0], "abdef");
        vt.feed(b"\x1b[1;1H\x1b[2X");
        assert_eq!(vt.screen_lines()[0], "  def");
        assert_eq!(vt.cursor(), (0, 0), "ECH does not move");
    }

    #[test]
    fn vpa_cnl_rep_and_modes() {
        let mut vt = Vt::new(10, 5);
        vt.feed(b"\x1b[3dX\x1b[2EY\x1b[3bZ");
        let lines = vt.screen_lines();
        assert_eq!(lines[2], "X");
        assert_eq!(lines[4], "YYYYZ");
        let mut vt = Vt::new(5, 2);
        vt.feed(b"\x1b[?7labcdefg");
        assert_eq!(vt.screen_lines()[0], "abcdg", "no autowrap: the last column is overwritten");
        assert_eq!(vt.screen_lines()[1], "");
        let mut vt = Vt::new(8, 2);
        vt.feed(b"abc\x1b[1;2H\x1b[4hX\x1b[4lY");
        assert_eq!(vt.screen_lines()[0], "aXYc", "insert mode shifts b right; replace mode overwrites it");
        assert!(!vt.mode(1));
        vt.feed(b"\x1b[?1h\x1b[?2004h");
        assert!(vt.mode(1) && vt.mode(2004));
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let mut vt = Vt::new(6, 2);
        vt.feed("a中b".as_bytes());
        assert_eq!(vt.screen_lines()[0], "a中b");
        assert_eq!(vt.cursor(), (0, 4));
        assert_eq!(vt.cell(0, 2).ch, WIDE_TAIL);
        // Overwriting half of it blanks the other half.
        vt.feed(b"\x1b[1;3Hx");
        assert_eq!(vt.screen_lines()[0], "a xb");
        // A wide char at the last column wraps first.
        let mut vt = Vt::new(3, 2);
        vt.feed("ab中".as_bytes());
        assert_eq!(vt.screen_lines(), vec!["ab", "中"]);
        // Zero-width marks take no cell.
        let mut vt = Vt::new(6, 1);
        vt.feed("e\u{301}x✅".as_bytes());
        assert_eq!(vt.screen_lines()[0], "ex✅");
        // A snapshot redraws wide text in the same columns.
        let mut src = Vt::new(8, 2);
        src.feed("中文ok".as_bytes());
        let mut dst = Vt::new(8, 2);
        dst.feed(&src.snapshot_ansi(0));
        assert_eq!(dst.screen_lines(), src.screen_lines());
        assert_eq!(dst.cell(0, 4).ch, 'o');
    }

    #[test]
    fn more_sgr_attributes_and_background_erase() {
        let mut vt = Vt::new(6, 2);
        vt.feed(b"\x1b[2;3;9mx\x1b[22;23;29my");
        let x = vt.cell(0, 0);
        assert!(x.dim && x.italic && x.strike);
        let y = vt.cell(0, 1);
        assert!(!y.dim && !y.italic && !y.strike);
        vt.feed(b"\x1b[44m\x1b[2K");
        assert_eq!(vt.cell(0, 3).bg, Color::Indexed(4), "erase uses the current background");
        assert!(String::from_utf8_lossy(&vt.snapshot_ansi(0)).contains("44"));
    }

    /// A Codex-style inline viewport: a scroll region above a fixed bottom
    /// area, history inserted with RI, the input box redrawn in place.
    #[test]
    fn inline_viewport_transcript() {
        let mut vt = Vt::new(20, 8);
        // Viewport rows 6-8 hold the input box.
        vt.feed(b"\x1b[6;1H\x1b[2K> type here\x1b[7;1H\x1b[2K\x1b[2mctrl+c quit\x1b[0m");
        for i in 0..3 {
            // Insert one history line above the viewport.
            vt.feed(b"\x1b[1;5r\x1b[5;1H\n");
            vt.feed(format!("\x1b[5;1H\x1b[2Kline {i}").as_bytes());
            vt.feed(b"\x1b[r\x1b[6;3H");
        }
        let lines = vt.screen_lines();
        assert_eq!(&lines[2..5], &["line 0", "line 1", "line 2"]);
        assert_eq!(lines[5], "> type here");
        assert_eq!(lines[6], "ctrl+c quit");
        assert!(vt.cell(6, 0).dim);
        assert_eq!(vt.cursor(), (5, 2));
    }

    /// A Claude-Code-style redraw: move up, erase lines, rewrite the block.
    #[test]
    fn redraw_in_place_transcript() {
        let mut vt = Vt::new(30, 10);
        vt.feed(b"\xe2\x97\x8f Reading a file\r\n\xe2\x94\x82 > \r\n  esc to interrupt");
        for frame in ["Reading a file", "Writing the doc", "Done"] {
            vt.feed(b"\r\x1b[2A");
            vt.feed(format!("\x1b[2K● {frame}\r\n\x1b[2K│ > \r\n\x1b[2K  esc to interrupt").as_bytes());
        }
        let lines = trim_trailing_empty(vt.screen_lines());
        assert_eq!(lines, vec!["● Done", "│ >", "  esc to interrupt"]);
    }
}
