//! Colors from the Neovim `grok` colorscheme and the Neovim Bird float, and
//! the state glyphs. Every state has its own glyph so it reads without color.

use super::render::{Color, Style};

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub const SURFACE: Color = rgb(0x171717);
pub const BAR: Color = rgb(0x0e0e0e);
pub const DIALOG: Color = rgb(0x242424);
pub const TEXT: Color = rgb(0xc8c8c8);
pub const TEXT2: Color = rgb(0xb2b2b2);
pub const DIM: Color = rgb(0x51597d);
pub const BORDER: Color = rgb(0x525252);
pub const FOCUS: Color = rgb(0x73daca);
pub const SELECT: Color = rgb(0x383838);
pub const SELECT_DIM: Color = rgb(0x222222);
/// The focused split pane's title bar.
pub const TITLE_FOCUS: Color = rgb(0x2a3b39);
pub const MATCH: Color = rgb(0x0db9d7);
pub const WORKING: Color = rgb(0x7aa2f7);
/// The working dot's dim step, only with `tui.motion` on.
pub const WORKING_DIM: Color = rgb(0x4a6296);
pub const WAITING: Color = rgb(0xe0af68);
pub const DONE: Color = rgb(0x9ece6a);
pub const EXITED: Color = rgb(0x713d5f);
pub const ERROR: Color = rgb(0xff5370);
pub const ON: Color = rgb(0x9ece6a);

pub fn base() -> Style {
    Style::new(TEXT, SURFACE)
}
pub fn text2() -> Style {
    Style::new(TEXT2, SURFACE)
}
pub fn dim() -> Style {
    Style::new(DIM, SURFACE)
}
pub fn bar() -> Style {
    Style::new(TEXT2, BAR)
}
pub fn bar_dim() -> Style {
    Style::new(DIM, BAR)
}
pub fn bar_key() -> Style {
    Style::new(TEXT, BAR).bold()
}
pub fn focus_block() -> Style {
    Style::new(BAR, FOCUS).bold()
}

/// What the agent list shows for a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    Done,
    Working,
    Idle,
    Starting,
    Unknown,
    Exited,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Done => "done",
            State::Working => "working",
            State::Idle => "idle",
            State::Starting => "starting",
            State::Unknown => "unknown",
            State::Exited => "exited",
        }
    }

    pub fn glyph(self, ascii: bool) -> char {
        match (self, ascii) {
            (State::Working, false) => '●',
            (State::Waiting, false) => '◆',
            (State::Done, false) => '✓',
            (State::Idle, false) => '○',
            (State::Exited, false) => '✕',
            (State::Starting | State::Unknown, false) => '·',
            (State::Working, true) => '*',
            (State::Waiting, true) => '!',
            (State::Done, true) => '+',
            (State::Idle, true) => 'o',
            (State::Exited, true) => 'x',
            (State::Starting | State::Unknown, true) => '.',
        }
    }

    pub fn color(self) -> Color {
        match self {
            State::Working => WORKING,
            State::Waiting => WAITING,
            State::Done => DONE,
            State::Exited => EXITED,
            _ => DIM,
        }
    }

    /// Priority order: waiting first, exited last.
    pub fn rank(self) -> u8 {
        match self {
            State::Waiting => 0,
            State::Done => 1,
            State::Working => 2,
            State::Idle => 3,
            State::Starting => 4,
            State::Unknown => 5,
            State::Exited => 6,
        }
    }
}

/// Box drawing set.
pub struct Lines {
    pub h: char,
    pub v: char,
    pub tl: char,
    pub tr: char,
    pub bl: char,
    pub br: char,
    pub lt: char,
    pub rt: char,
}

pub fn lines(ascii: bool) -> Lines {
    if ascii {
        Lines { h: '-', v: '|', tl: '+', tr: '+', bl: '+', br: '+', lt: '+', rt: '+' }
    } else {
        Lines { h: '─', v: '│', tl: '╭', tr: '╮', bl: '╰', br: '╯', lt: '├', rt: '┤' }
    }
}
