//! Vim mode: a modal editing engine that sits in front of the editor's text widget.
//!
//! It is a pure state machine: the editor feeds it keys together with the document text and
//! selection, and it edits the text, moves the selection and returns [`Action`]s for the things
//! only the app can do (save, close, undo, fold, go to definition, …). Insert mode typing goes
//! straight to the normal text widget, so completions, auto-indent and IME keep working.
//!
//! All positions are *char* indices, like egui's text cursor.

use regex::Regex;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    #[default]
    Normal,
    Insert,
    Visual,
    VisualLine,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Normal => "NORMAL",
            Mode::Insert => "INSERT",
            Mode::Visual => "VISUAL",
            Mode::VisualLine => "VISUAL LINE",
        }
    }
}

/// A key as Vim sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VKey {
    Char(char),
    /// Ctrl + a letter (or `[`).
    Ctrl(char),
    Esc,
    Enter,
    Backspace,
    Delete,
    Tab,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
}

// Keys are kept as chars internally so pending commands and the `.` register are plain strings.
const ESC: char = '\u{1b}';
const ENTER: char = '\r';
const BS: char = '\u{8}';
const DEL: char = '\u{7f}';
const LEFT: char = '\u{e000}';
const RIGHT: char = '\u{e001}';
const UP: char = '\u{e002}';
const DOWN: char = '\u{e003}';
const HOME: char = '\u{e004}';
const END: char = '\u{e005}';
const PGUP: char = '\u{e006}';
const PGDN: char = '\u{e007}';
const fn ctrl(c: char) -> char {
    ((c as u8) & 0x1f) as char
}
const C_R: char = ctrl('r');
const C_D: char = ctrl('d');
const C_U: char = ctrl('u');
const C_F: char = ctrl('f');
const C_B: char = ctrl('b');
const C_A: char = ctrl('a');
const C_X: char = ctrl('x');

impl VKey {
    fn to_char(self) -> char {
        match self {
            VKey::Char(c) => c,
            VKey::Ctrl(c) => ctrl(c.to_ascii_lowercase()),
            VKey::Esc => ESC,
            VKey::Enter => ENTER,
            VKey::Backspace => BS,
            VKey::Delete => DEL,
            VKey::Tab => '\t',
            VKey::Left => LEFT,
            VKey::Right => RIGHT,
            VKey::Up => UP,
            VKey::Down => DOWN,
            VKey::Home => HOME,
            VKey::End => END,
            VKey::PageUp => PGUP,
            VKey::PageDown => PGDN,
        }
    }
}

/// Things the editor does on Vim's behalf.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Save,
    SaveAll,
    /// Close the file (`:q`); `force` discards unsaved changes.
    Close { force: bool },
    SaveClose,
    QuitAll { force: bool },
    SaveQuitAll,
    Undo,
    Redo,
    Fold,
    Unfold,
    ToggleFold,
    FoldAll,
    UnfoldAll,
    GotoDefinition,
    NextTab,
    PrevTab,
    SetRelativeNumbers(bool),
    Message(String),
    Error(String),
}

/// The text and selection Vim works on. `sel` is egui's (anchor, cursor).
pub struct Buf {
    pub text: String,
    pub sel: (usize, usize),
    pub changed: bool,
}

impl Buf {
    pub fn new(text: String, sel: (usize, usize)) -> Self {
        Self { text, sel, changed: false }
    }
    fn chars(&self) -> Vec<char> {
        self.text.chars().collect()
    }
    /// Replace chars [a, e) with `s`.
    fn replace(&mut self, a: usize, e: usize, s: &str) {
        let (ba, be) = (byte_of(&self.text, a), byte_of(&self.text, e));
        self.text.replace_range(ba..be, s);
        self.changed = true;
    }
    fn set_cursor(&mut self, c: usize) {
        self.sel = (c, c);
    }
}

/// Settings Vim needs from the editor.
pub struct Env<'a> {
    /// One level of indentation (spaces or a tab).
    pub indent: &'a str,
    /// Lines visible in the editor, for Ctrl+D / Ctrl+F.
    pub page: usize,
}

#[derive(Clone, Default)]
struct Register {
    text: String,
    linewise: bool,
}

#[derive(Default)]
pub struct Vim {
    pub mode: Mode,
    /// Keys typed so far of a command that isn't complete yet ("2d", "f", "g").
    pending: String,
    /// The `:` / `/` / `?` command line being typed: (prompt char, text).
    pub cmdline: Option<(char, String)>,
    register: Register,
    last_find: Option<(char, char)>,
    last_search: Option<(String, bool)>,
    /// Column that j/k try to keep.
    want_col: Option<usize>,
    /// Visual mode: where the selection started, and the cursor end.
    anchor: usize,
    head: usize,
    /// Selection we last gave egui in visual mode (to notice mouse changes).
    vis_sel: (usize, usize),
    /// Lines of the last visual selection, for `:'<,'>`.
    last_visual: Option<(usize, usize)>,
    /// The last change, replayed by `.`.
    dot: String,
    /// A change that entered insert mode: its keys, and where insert started (cursor, text length).
    dot_rec: Option<(String, usize, usize)>,
    replaying: bool,
}

fn byte_of(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}
fn char_of(s: &str, bi: usize) -> usize {
    s[..bi.min(s.len())].chars().count()
}

// ------------------------------------------------------------------ line helpers

fn line_start(t: &[char], c: usize) -> usize {
    let c = c.min(t.len());
    t[..c].iter().rposition(|&x| x == '\n').map(|i| i + 1).unwrap_or(0)
}
/// Index of the newline ending the line at `c` (or the text length).
fn line_end(t: &[char], c: usize) -> usize {
    let c = c.min(t.len());
    t[c..].iter().position(|&x| x == '\n').map(|i| c + i).unwrap_or(t.len())
}
fn line_of(t: &[char], c: usize) -> usize {
    t[..c.min(t.len())].iter().filter(|&&x| x == '\n').count()
}
fn line_count(t: &[char]) -> usize {
    t.iter().filter(|&&x| x == '\n').count() + 1
}
fn start_of_line(t: &[char], n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let mut k = 0;
    for (i, &x) in t.iter().enumerate() {
        if x == '\n' {
            k += 1;
            if k == n {
                return i + 1;
            }
        }
    }
    line_start(t, t.len())
}
fn first_non_blank(t: &[char], ls: usize) -> usize {
    let mut i = ls;
    while i < t.len() && (t[i] == ' ' || t[i] == '\t') {
        i += 1;
    }
    i
}
/// Keep a normal-mode cursor on a character (not on the newline, unless the line is empty).
fn clamp(t: &[char], c: usize) -> usize {
    let c = c.min(t.len());
    let (s, e) = (line_start(t, c), line_end(t, c));
    if e > s { c.clamp(s, e - 1) } else { s }
}
fn class(c: char, big: bool) -> u8 {
    if c.is_whitespace() {
        0
    } else if big || c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Translate a Vim pattern (magic mode) into a Rust regex. Lowercase patterns ignore case.
pub fn vim_regex(pat: &str) -> Option<Regex> {
    let mut out = String::new();
    let mut it = pat.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('<') | Some('>') => out.push_str("\\b"),
                Some(c @ ('(' | ')' | '|' | '+' | '?' | '{' | '}')) => out.push(c),
                Some('=') => out.push('?'),
                Some(c) => {
                    out.push('\\');
                    out.push(c);
                }
                None => out.push_str("\\\\"),
            },
            '(' | ')' | '|' | '+' | '?' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    let ignore = !pat.chars().any(|c| c.is_uppercase());
    let src = if ignore { format!("(?i){out}") } else { out };
    Regex::new(&src).ok().or_else(|| Regex::new(&regex::escape(pat)).ok())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Delete,
    Change,
    Yank,
    Indent,
    Outdent,
    Lower,
    Upper,
    ToggleCase,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    Word(bool),
    Back(bool),
    End(bool),
    BackEnd(bool),
    LineStart,
    FirstNonBlank,
    LineEnd,
    FileStart,
    FileEnd,
    Find(char, char),
    RepeatFind(bool),
    Match,
    ParaFwd,
    ParaBack,
    NextLine,
    PrevLine,
    CurLine,
    Search(bool),
    Star(bool),
    HalfDown,
    HalfUp,
    PageDown,
    PageUp,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Exclusive,
    Inclusive,
    Linewise,
}

enum Parsed {
    More,
    Bad,
    /// (count, explicit count?, command)
    Go(usize, bool, Command),
}

enum Command {
    Move(Motion),
    OpMotion(Op, Motion),
    OpLine(Op),
    OpObject(Op, bool, char),
    VisualOp(Op),
    VisualObject(bool, char),
    /// Another key sequence that means the same (`x` = `dl`).
    Alias(&'static str),
    Simple(char, Option<char>),
}

enum MP {
    More,
    Bad,
    Go(Motion, #[allow(dead_code)] usize),
}

fn parse_motion(p: &[char], i: usize) -> MP {
    let Some(&k) = p.get(i) else { return MP::More };
    let m = match k {
        'h' | LEFT | BS => Motion::Left,
        'l' | RIGHT | ' ' => Motion::Right,
        'j' | DOWN => Motion::Down,
        'k' | UP => Motion::Up,
        'w' => Motion::Word(false),
        'W' => Motion::Word(true),
        'b' => Motion::Back(false),
        'B' => Motion::Back(true),
        'e' => Motion::End(false),
        'E' => Motion::End(true),
        '0' | HOME => Motion::LineStart,
        '^' => Motion::FirstNonBlank,
        '$' | END => Motion::LineEnd,
        'G' => Motion::FileEnd,
        'g' => {
            return match p.get(i + 1) {
                None => MP::More,
                Some('g') => MP::Go(Motion::FileStart, 2),
                Some('e') => MP::Go(Motion::BackEnd(false), 2),
                Some('E') => MP::Go(Motion::BackEnd(true), 2),
                _ => MP::Bad,
            }
        }
        'f' | 'F' | 't' | 'T' => {
            return match p.get(i + 1) {
                None => MP::More,
                Some(&ESC) => MP::Bad,
                Some(&c) => MP::Go(Motion::Find(k, if c == ENTER { '\n' } else { c }), 2),
            }
        }
        ';' => Motion::RepeatFind(false),
        ',' => Motion::RepeatFind(true),
        '%' => Motion::Match,
        '}' => Motion::ParaFwd,
        '{' => Motion::ParaBack,
        '+' | ENTER => Motion::NextLine,
        '-' => Motion::PrevLine,
        '_' => Motion::CurLine,
        'n' => Motion::Search(false),
        'N' => Motion::Search(true),
        '*' => Motion::Star(false),
        '#' => Motion::Star(true),
        C_D => Motion::HalfDown,
        C_U => Motion::HalfUp,
        C_F | PGDN => Motion::PageDown,
        C_B | PGUP => Motion::PageUp,
        _ => return MP::Bad,
    };
    MP::Go(m, 1)
}

/// Read a count ("12"); a leading 0 is a motion, not a count.
fn read_count(p: &[char], i: &mut usize) -> Option<usize> {
    let start = *i;
    while *i < p.len() && p[*i].is_ascii_digit() && !(*i == start && p[*i] == '0') {
        *i += 1;
    }
    if *i > start {
        p[start..*i].iter().collect::<String>().parse().ok().map(|n: usize| n.min(100_000))
    } else {
        None
    }
}

fn op_char(op: Op) -> char {
    match op {
        Op::Delete => 'd',
        Op::Change => 'c',
        Op::Yank => 'y',
        Op::Indent => '>',
        Op::Outdent => '<',
        Op::Lower => 'u',
        Op::Upper => 'U',
        Op::ToggleCase => '~',
    }
}

impl Vim {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keys of a command still being typed, for the status bar.
    pub fn pending(&self) -> String {
        self.pending.chars().filter(|c| !c.is_control() && (*c as u32) < 0xe000).collect()
    }

    /// Where to draw the block cursor, given egui's cursor.
    pub fn block_cursor(&self, egui_cursor: usize) -> Option<usize> {
        match self.mode {
            Mode::Insert => None,
            Mode::Normal => Some(egui_cursor),
            Mode::Visual | Mode::VisualLine => Some(self.head),
        }
    }

    /// Back to normal mode (e.g. when switching files).
    pub fn reset(&mut self) {
        if self.mode != Mode::Insert {
            self.mode = Mode::Normal;
        }
        self.pending.clear();
        self.cmdline = None;
    }

    /// Feed one key. Returns what the editor should do.
    pub fn key(&mut self, k: VKey, b: &mut Buf, env: &Env) -> Vec<Action> {
        let mut out = vec![];
        self.key_char(k.to_char(), b, env, &mut out);
        out
    }

    fn key_char(&mut self, k: char, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        if self.cmdline.is_some() {
            self.cmdline_key(k, b, env, out);
            return;
        }
        if self.mode == Mode::Insert {
            self.insert_key(k, b, env);
            return;
        }
        self.sync_selection(b);
        self.pending.push(k);
        let p: Vec<char> = self.pending.chars().collect();
        if k == ESC {
            self.pending.clear();
            if matches!(self.mode, Mode::Visual | Mode::VisualLine) {
                self.exit_visual(b);
            }
            return;
        }
        match self.parse(&p) {
            Parsed::More => {}
            Parsed::Bad => self.pending.clear(),
            Parsed::Go(count, explicit, cmd) => {
                let keys = std::mem::take(&mut self.pending);
                let len_before = b.text.len();
                let changed_before = b.changed;
                b.changed = false;
                let was_visual = matches!(self.mode, Mode::Visual | Mode::VisualLine);
                self.exec(cmd, count, explicit, b, env, out);
                // Remember changes for `.` (visual mode changes aren't repeatable here).
                if !self.replaying && !was_visual && (b.changed || self.mode == Mode::Insert) && !keys.ends_with('.') {
                    if self.mode == Mode::Insert {
                        self.dot_rec = Some((keys, b.sel.1, b.text.chars().count()));
                    } else {
                        self.dot = keys;
                    }
                }
                let _ = len_before;
                b.changed |= changed_before;
                if self.mode == Mode::Normal {
                    let t = b.chars();
                    let c = clamp(&t, b.sel.1);
                    b.set_cursor(c);
                }
            }
        }
    }

    /// The editor's selection changed under us (mouse): follow it.
    fn sync_selection(&mut self, b: &mut Buf) {
        match self.mode {
            Mode::Normal if b.sel.0 != b.sel.1 => {
                self.mode = Mode::Visual;
                self.anchor = b.sel.0;
                self.head = if b.sel.1 > b.sel.0 { b.sel.1 - 1 } else { b.sel.1 };
                self.vis_sel = b.sel;
            }
            Mode::Visual | Mode::VisualLine if b.sel != self.vis_sel => {
                if b.sel.0 == b.sel.1 {
                    self.mode = Mode::Normal;
                } else {
                    self.mode = Mode::Visual;
                    self.anchor = b.sel.0;
                    self.head = if b.sel.1 > b.sel.0 { b.sel.1 - 1 } else { b.sel.1 };
                    self.vis_sel = b.sel;
                }
            }
            _ => {}
        }
    }

    fn parse(&self, p: &[char]) -> Parsed {
        let visual = matches!(self.mode, Mode::Visual | Mode::VisualLine);
        let mut i = 0;
        let c1 = read_count(p, &mut i);
        let Some(&k) = p.get(i) else { return Parsed::More };
        let mut j = i + 1;
        let op = match k {
            'd' => Some(Op::Delete),
            'c' => Some(Op::Change),
            'y' => Some(Op::Yank),
            '>' => Some(Op::Indent),
            '<' => Some(Op::Outdent),
            'g' => match p.get(i + 1) {
                None => return Parsed::More,
                Some('u') => Some(Op::Lower),
                Some('U') => Some(Op::Upper),
                Some('~') => Some(Op::ToggleCase),
                _ => None,
            },
            'x' | DEL if visual => Some(Op::Delete),
            's' if visual => Some(Op::Change),
            'u' if visual => Some(Op::Lower),
            'U' if visual => Some(Op::Upper),
            '~' if visual => Some(Op::ToggleCase),
            _ => None,
        };
        if k == 'g' && op.is_some() {
            j += 1;
        }
        let n1 = c1.unwrap_or(1);
        if let Some(op) = op {
            if visual {
                return Parsed::Go(n1, c1.is_some(), Command::VisualOp(op));
            }
            let c2 = read_count(p, &mut j);
            let count = n1 * c2.unwrap_or(1);
            let explicit = c1.is_some() || c2.is_some();
            let Some(&m) = p.get(j) else { return Parsed::More };
            if m == ESC {
                return Parsed::Bad;
            }
            // dd, cc, yy, >>, <<, guu / gugu
            let doubled = m == op_char(op)
                || (k == 'g' && m == 'g' && p.get(j + 1).map(|&x| x == op_char(op)).unwrap_or_else(|| false))
                || (k == 'g' && m == op_char(op));
            if doubled {
                if k == 'g' && m == 'g' && p.get(j + 1).is_none() {
                    return Parsed::More;
                }
                return Parsed::Go(count, explicit, Command::OpLine(op));
            }
            if k == 'g' && m == 'g' && p.get(j + 1).is_none() {
                return Parsed::More;
            }
            if m == 'i' || m == 'a' {
                return match p.get(j + 1) {
                    None => Parsed::More,
                    Some(&o) => Parsed::Go(count, explicit, Command::OpObject(op, m == 'i', o)),
                };
            }
            return match parse_motion(p, j) {
                MP::More => Parsed::More,
                MP::Bad => Parsed::Bad,
                MP::Go(mo, _) => Parsed::Go(count, explicit, Command::OpMotion(op, mo)),
            };
        }
        if visual && (k == 'i' || k == 'a') {
            return match p.get(i + 1) {
                None => Parsed::More,
                Some(&o) => Parsed::Go(n1, c1.is_some(), Command::VisualObject(k == 'i', o)),
            };
        }
        match parse_motion(p, i) {
            MP::Go(m, _) => return Parsed::Go(n1, c1.is_some(), Command::Move(m)),
            MP::More => return Parsed::More,
            MP::Bad => {}
        }
        let alias = |s: &'static str| Parsed::Go(n1, c1.is_some(), Command::Alias(s));
        match k {
            'x' | DEL => alias("dl"),
            'X' if !visual => alias("dh"),
            'D' if !visual => alias("d$"),
            'C' if !visual => alias("c$"),
            's' => alias("cl"),
            'S' if !visual => alias("cc"),
            'Y' if !visual => alias("yy"),
            'r' | 'z' | 'Z' | 'g' => match p.get(i + 1) {
                None => Parsed::More,
                Some(&ESC) => Parsed::Bad,
                Some(&c) => Parsed::Go(n1, c1.is_some(), Command::Simple(k, Some(c))),
            },
            'p' | 'P' | 'i' | 'a' | 'I' | 'A' | 'o' | 'O' | 'J' | '~' | 'u' | C_R | '.' | 'v' | 'V' | ':' | '/' | '?' | C_A | C_X | 'D' | 'C' | 'S' | 'Y' | 'R' | 'X' => {
                Parsed::Go(n1, c1.is_some(), Command::Simple(k, None))
            }
            _ => Parsed::Bad,
        }
    }

    // ---------------------------------------------------------------- motions

    fn cursor(&self, b: &Buf) -> usize {
        match self.mode {
            Mode::Visual | Mode::VisualLine => self.head,
            _ => b.sel.1,
        }
    }

    /// Where a motion goes from `c`. `op`: for an operator (may reach the end of a line).
    fn motion(&mut self, t: &[char], text: &str, c: usize, m: Motion, count: usize, explicit: bool, op: bool, env: &Env, out: &mut Vec<Action>) -> Option<(usize, Kind)> {
        let n = t.len();
        let vertical = matches!(m, Motion::Up | Motion::Down | Motion::HalfDown | Motion::HalfUp | Motion::PageDown | Motion::PageUp);
        if !vertical {
            self.want_col = None;
        }
        let ls = line_start(t, c);
        let le = line_end(t, c);
        let r = match m {
            Motion::Left => {
                if c == ls {
                    return None;
                }
                (c.saturating_sub(count).max(ls), Kind::Exclusive)
            }
            Motion::Right => {
                let max = if op { le } else { le.saturating_sub(1).max(ls) };
                if c >= max {
                    return None;
                }
                ((c + count).min(max), Kind::Exclusive)
            }
            Motion::Up | Motion::Down | Motion::HalfDown | Motion::HalfUp | Motion::PageDown | Motion::PageUp => {
                let line = line_of(t, c);
                let last = line_count(t) - 1;
                let page = env.page.max(2);
                let delta = match m {
                    Motion::HalfDown | Motion::HalfUp => (page / 2) * if explicit { 1 } else { 1 },
                    Motion::PageDown | Motion::PageUp => page.saturating_sub(2).max(1) * count,
                    _ => count,
                };
                let target = match m {
                    Motion::Up | Motion::HalfUp | Motion::PageUp => {
                        if line == 0 {
                            return None;
                        }
                        line.saturating_sub(delta)
                    }
                    _ => {
                        if line == last {
                            return None;
                        }
                        (line + delta).min(last)
                    }
                };
                let col = *self.want_col.get_or_insert(c - ls);
                let s = start_of_line(t, target);
                let e = line_end(t, s);
                let at = if col == usize::MAX { e.saturating_sub(1).max(s) } else { (s + col).min(if e > s { e - 1 } else { s }) };
                (at, Kind::Linewise)
            }
            Motion::Word(big) => {
                let mut i = c;
                for _ in 0..count {
                    if i >= n {
                        break;
                    }
                    let cl = class(t[i], big);
                    if cl != 0 {
                        while i < n && class(t[i], big) == cl {
                            i += 1;
                        }
                    }
                    while i < n && class(t[i], big) == 0 {
                        if t[i] == '\n' {
                            i += 1;
                            if i < n && t[i] == '\n' {
                                break;
                            }
                            continue;
                        }
                        i += 1;
                    }
                }
                // Not past the end of the file in normal mode.
                if !op && i >= n {
                    i = n.saturating_sub(1);
                }
                (i, Kind::Exclusive)
            }
            Motion::End(big) => {
                let mut i = c;
                for _ in 0..count {
                    i += 1;
                    while i < n && class(t[i], big) == 0 {
                        i += 1;
                    }
                    if i >= n {
                        i = n.saturating_sub(1);
                        break;
                    }
                    let cl = class(t[i], big);
                    while i + 1 < n && class(t[i + 1], big) == cl {
                        i += 1;
                    }
                }
                (i, Kind::Inclusive)
            }
            Motion::Back(big) => {
                let mut i = c;
                for _ in 0..count {
                    if i == 0 {
                        break;
                    }
                    i -= 1;
                    while i > 0 && class(t[i], big) == 0 {
                        if t[i] == '\n' && t[i - 1] == '\n' {
                            break;
                        }
                        i -= 1;
                    }
                    if t[i] == '\n' {
                        continue;
                    }
                    let cl = class(t[i], big);
                    while i > 0 && class(t[i - 1], big) == cl {
                        i -= 1;
                    }
                }
                (i, Kind::Exclusive)
            }
            Motion::BackEnd(big) => {
                let mut i = c;
                for _ in 0..count {
                    if i == 0 {
                        break;
                    }
                    let cl = class(t[i.min(n.saturating_sub(1))], big);
                    while i > 0 && cl != 0 && class(t[i], big) == cl {
                        i -= 1;
                    }
                    while i > 0 && class(t[i], big) == 0 {
                        i -= 1;
                    }
                }
                (i, Kind::Inclusive)
            }
            Motion::LineStart => (ls, Kind::Exclusive),
            Motion::FirstNonBlank => (first_non_blank(t, ls), Kind::Exclusive),
            Motion::LineEnd => {
                self.want_col = Some(usize::MAX);
                let e = line_end(t, start_of_line(t, (line_of(t, c) + count - 1).min(line_count(t) - 1)));
                (if op { e.saturating_sub(1).max(ls) } else { e.saturating_sub(1).max(line_start(t, e)) }, Kind::Inclusive)
            }
            Motion::FileStart | Motion::FileEnd => {
                let line = if explicit { count - 1 } else if m == Motion::FileStart { 0 } else { line_count(t) - 1 };
                let s = start_of_line(t, line.min(line_count(t) - 1));
                (first_non_blank(t, s), Kind::Linewise)
            }
            Motion::NextLine | Motion::PrevLine | Motion::CurLine => {
                let line = line_of(t, c);
                let target = match m {
                    Motion::NextLine => line + count,
                    Motion::PrevLine => line.checked_sub(count)?,
                    _ => line + count - 1,
                };
                if target >= line_count(t) {
                    return None;
                }
                (first_non_blank(t, start_of_line(t, target)), Kind::Linewise)
            }
            Motion::Find(kind, ch) => {
                self.last_find = Some((kind, ch));
                (self.find_char(t, c, kind, ch, count, false)?, if kind == 'f' || kind == 't' { Kind::Inclusive } else { Kind::Exclusive })
            }
            Motion::RepeatFind(rev) => {
                let (kind, ch) = self.last_find?;
                let kind = if rev {
                    match kind { 'f' => 'F', 'F' => 'f', 't' => 'T', _ => 't' }
                } else {
                    kind
                };
                (self.find_char(t, c, kind, ch, count, true)?, if kind == 'f' || kind == 't' { Kind::Inclusive } else { Kind::Exclusive })
            }
            Motion::Match => {
                let i = (c..le).find(|&i| "()[]{}".contains(t[i]))?;
                (match_pair(t, i)?, Kind::Inclusive)
            }
            Motion::ParaFwd | Motion::ParaBack => {
                let fwd = m == Motion::ParaFwd;
                let mut line = line_of(t, c) as isize;
                let last = line_count(t) as isize - 1;
                let blank = |l: isize| {
                    let s = start_of_line(t, l as usize);
                    line_end(t, s) == s
                };
                for _ in 0..count {
                    // Skip blank lines, then the paragraph, landing on the next blank line.
                    let step = if fwd { 1 } else { -1 };
                    while line + step >= 0 && line + step <= last && blank(line) {
                        line += step;
                    }
                    loop {
                        line += step;
                        if line < 0 || line > last || blank(line) {
                            break;
                        }
                    }
                }
                let pos = if line < 0 { 0 } else if line > last { n } else { start_of_line(t, line as usize) };
                let pos = if !op && pos >= n { n.saturating_sub(1) } else { pos };
                (pos, Kind::Exclusive)
            }
            Motion::Search(rev) => {
                let (pat, fwd) = self.last_search.clone()?;
                let fwd = fwd != rev;
                let mut at = c;
                for _ in 0..count {
                    at = search(text, &pat, at, fwd, out)?;
                }
                (at, Kind::Exclusive)
            }
            Motion::Star(back) => {
                let mut s = c;
                while s < le && !is_word(t[s]) {
                    s += 1;
                }
                if s >= le {
                    return None;
                }
                while s > ls && is_word(t[s - 1]) {
                    s -= 1;
                }
                let mut e = s;
                while e < le && is_word(t[e]) {
                    e += 1;
                }
                let word: String = t[s..e].iter().collect();
                let pat = format!("\\<{}\\>", regex::escape(&word));
                self.last_search = Some((pat.clone(), !back));
                (search(text, &pat, s, !back, out)?, Kind::Exclusive)
            }
        };
        Some(r)
    }

    fn find_char(&self, t: &[char], c: usize, kind: char, ch: char, count: usize, repeat: bool) -> Option<usize> {
        let (ls, le) = (line_start(t, c), line_end(t, c));
        let mut i = c;
        for k in 0..count {
            // `;` after t/T must not stick on the char it already stops before.
            let skip = repeat && k == 0 && (kind == 't' || kind == 'T');
            match kind {
                'f' | 't' => {
                    let from = i + 1 + usize::from(skip && kind == 't');
                    i = (from..le).find(|&j| t[j] == ch)?;
                }
                _ => {
                    let to = if skip { i.saturating_sub(1) } else { i };
                    i = (ls..to).rev().find(|&j| t[j] == ch)?;
                }
            }
        }
        Some(match kind {
            't' => i - 1,
            'T' => i + 1,
            _ => i,
        })
    }

    // ---------------------------------------------------------------- text objects

    /// Range [a, e) of a text object around `c`, and whether it's linewise.
    fn object(&self, t: &[char], c: usize, inner: bool, o: char, count: usize) -> Option<(usize, usize, bool)> {
        let (ls, le) = (line_start(t, c), line_end(t, c));
        match o {
            'w' | 'W' => {
                if c >= le {
                    return None;
                }
                let big = o == 'W';
                let cl = class(t[c], big);
                let mut a = c;
                while a > ls && class(t[a - 1], big) == cl {
                    a -= 1;
                }
                let mut e = c;
                while e < le && class(t[e], big) == cl {
                    e += 1;
                }
                if !inner {
                    if cl != 0 {
                        let mut e2 = e;
                        while e2 < le && class(t[e2], big) == 0 {
                            e2 += 1;
                        }
                        if e2 > e {
                            e = e2;
                        } else {
                            while a > ls && class(t[a - 1], big) == 0 {
                                a -= 1;
                            }
                        }
                    } else {
                        let cl2 = if e < le { class(t[e], big) } else { 0 };
                        while e < le && class(t[e], big) == cl2 && cl2 != 0 {
                            e += 1;
                        }
                    }
                }
                let _ = count;
                Some((a, e, false))
            }
            '"' | '\'' | '`' => {
                let qs: Vec<usize> = (ls..le).filter(|&i| t[i] == o && (i == 0 || t[i - 1] != '\\')).collect();
                let pair = qs.chunks(2).filter(|p| p.len() == 2).find(|p| p[0] <= c && c <= p[1]).or_else(|| qs.chunks(2).filter(|p| p.len() == 2).find(|p| p[0] > c))?;
                let (q0, q1) = (pair[0], pair[1]);
                if inner {
                    Some((q0 + 1, q1, false))
                } else {
                    let mut e = q1 + 1;
                    while e < le && (t[e] == ' ' || t[e] == '\t') {
                        e += 1;
                    }
                    Some((q0, e, false))
                }
            }
            '(' | ')' | 'b' | '{' | '}' | 'B' | '[' | ']' | '<' | '>' => {
                let (open, close) = match o {
                    '(' | ')' | 'b' => ('(', ')'),
                    '{' | '}' | 'B' => ('{', '}'),
                    '[' | ']' => ('[', ']'),
                    _ => ('<', '>'),
                };
                let mut start = c;
                for _ in 0..count {
                    start = enclosing_open(t, start, open, close)?;
                    if count > 1 && start > 0 {
                        // Search for the next level from just outside this one.
                        start = start.saturating_sub(0);
                    }
                }
                let end = match_pair(t, start)?;
                if !inner {
                    return Some((start, end + 1, false));
                }
                let mut a = start + 1;
                let mut e = end;
                if a < t.len() && t[a] == '\n' {
                    a += 1;
                    let lse = line_start(t, e);
                    if lse > a && t[lse..e].iter().all(|&x| x == ' ' || x == '\t') {
                        e = lse;
                    }
                }
                Some((a.min(e), e, false))
            }
            'p' => {
                let blank = |l: usize| {
                    let s = start_of_line(t, l);
                    t[s..line_end(t, s)].iter().all(|x| x.is_whitespace())
                };
                let last = line_count(t) - 1;
                let line = line_of(t, c);
                let kind = blank(line);
                let (mut a, mut e) = (line, line);
                while a > 0 && blank(a - 1) == kind {
                    a -= 1;
                }
                while e < last && blank(e + 1) == kind {
                    e += 1;
                }
                if !inner {
                    while e < last && blank(e + 1) != kind {
                        e += 1;
                        if !blank(e) {
                            continue;
                        }
                    }
                    while e < last && blank(e + 1) && !kind {
                        e += 1;
                    }
                }
                Some((start_of_line(t, a), start_of_line(t, e), true))
            }
            _ => None,
        }
    }

    // ---------------------------------------------------------------- execution

    fn exec(&mut self, cmd: Command, count: usize, explicit: bool, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        let visual = matches!(self.mode, Mode::Visual | Mode::VisualLine);
        let c = self.cursor(b);
        match cmd {
            Command::Move(m) => {
                let t = b.chars();
                if let Some((to, _)) = self.motion(&t, &b.text, c, m, count, explicit, false, env, out) {
                    if visual {
                        self.head = to.min(t.len().saturating_sub(1));
                        self.show_visual(b);
                    } else {
                        b.set_cursor(clamp(&t, to));
                    }
                }
            }
            Command::OpMotion(op, m) => {
                let t = b.chars();
                // `cw` on a word changes to its end, like `ce`.
                let m = match m {
                    Motion::Word(big) if op == Op::Change && c < t.len() && class(t[c], big) != 0 => Motion::End(big),
                    m => m,
                };
                let Some((to, kind)) = self.motion(&t, &b.text, c, m, count, explicit, true, env, out) else { return };
                let (mut a, mut e) = (c.min(to), c.max(to));
                match kind {
                    Kind::Linewise => {
                        let (la, lb) = (line_of(&t, a), line_of(&t, e));
                        self.apply_lines(op, la, lb, b, env, out);
                    }
                    Kind::Inclusive => {
                        e = (e + 1).min(t.len());
                        self.apply(op, a, e, b, env, out);
                    }
                    Kind::Exclusive => {
                        // An exclusive motion ending at the start of a line stops at the end of the previous one,
                        // and becomes linewise when it also started at or before the first non-blank.
                        if e > a && e > 0 && t[e - 1] == '\n' && line_of(&t, a) < line_of(&t, e) {
                            if a <= first_non_blank(&t, line_start(&t, a)) && op != Op::Change {
                                let (la, lb) = (line_of(&t, a), line_of(&t, e - 1));
                                self.apply_lines(op, la, lb, b, env, out);
                                return;
                            }
                            e -= 1;
                        }
                        if a == e {
                            if op == Op::Change {
                                self.mode = Mode::Insert;
                                b.set_cursor(a);
                            }
                            return;
                        }
                        a = a.min(e);
                        self.apply(op, a, e, b, env, out);
                    }
                }
            }
            Command::OpLine(op) => {
                let t = b.chars();
                let la = line_of(&t, c);
                let lb = (la + count - 1).min(line_count(&t) - 1);
                self.apply_lines(op, la, lb, b, env, out);
            }
            Command::OpObject(op, inner, o) => {
                let t = b.chars();
                let Some((a, e, lines)) = self.object(&t, c, inner, o, count) else { return };
                if lines {
                    self.apply_lines(op, line_of(&t, a), line_of(&t, e), b, env, out);
                } else if e > a || op == Op::Change {
                    self.apply(op, a, e, b, env, out);
                }
            }
            Command::VisualObject(inner, o) => {
                let t = b.chars();
                if let Some((a, e, lines)) = self.object(&t, c, inner, o, count) {
                    if e > a {
                        if lines {
                            self.mode = Mode::VisualLine;
                        }
                        self.anchor = a;
                        self.head = if lines { line_end(&t, e).saturating_sub(1).max(e) } else { e - 1 };
                        self.show_visual(b);
                    }
                }
            }
            Command::VisualOp(op) => {
                let t = b.chars();
                let (a, e) = (self.anchor.min(self.head), self.anchor.max(self.head));
                let line_mode = self.mode == Mode::VisualLine;
                self.last_visual = Some((line_of(&t, a), line_of(&t, e)));
                self.mode = Mode::Normal;
                if line_mode {
                    self.apply_lines(op, line_of(&t, a), line_of(&t, e), b, env, out);
                } else {
                    self.apply(op, a, (e + 1).min(t.len()), b, env, out);
                }
                if let Some((la, _)) = self.last_visual.filter(|_| matches!(op, Op::Indent | Op::Outdent) && count > 1) {
                    // `3>` in visual mode indents three times.
                    let lb = self.last_visual.unwrap().1;
                    for _ in 1..count {
                        self.apply_lines(op, la, lb, b, env, out);
                    }
                }
            }
            Command::Alias(keys) => {
                let mut p = String::new();
                if explicit {
                    p.push_str(&count.to_string());
                }
                p.push_str(keys);
                let p: Vec<char> = p.chars().collect();
                if let Parsed::Go(n, ex, cmd) = self.parse(&p) {
                    self.exec(cmd, n, ex, b, env, out);
                }
            }
            Command::Simple(k, arg) => self.simple(k, arg, count, explicit, b, env, out),
        }
    }

    fn exit_visual(&mut self, b: &mut Buf) {
        let t = b.chars();
        self.last_visual = Some((line_of(&t, self.anchor.min(self.head)), line_of(&t, self.anchor.max(self.head))));
        self.mode = Mode::Normal;
        b.set_cursor(clamp(&t, self.head));
    }

    /// Show the visual selection in the editor.
    fn show_visual(&mut self, b: &mut Buf) {
        let t = b.chars();
        let n = t.len();
        let (a, h) = (self.anchor.min(n), self.head.min(n));
        b.sel = if self.mode == Mode::VisualLine {
            let (lo, hi) = (a.min(h), a.max(h));
            // Ends at the last line's newline so the editor's cursor stays on that line.
            let (s, e) = (line_start(&t, lo), line_end(&t, hi));
            if h >= a { (s, e) } else { (e, s) }
        } else if h >= a {
            (a, (h + 1).min(n))
        } else {
            ((a + 1).min(n), h)
        };
        self.vis_sel = b.sel;
    }

    fn enter_visual(&mut self, mode: Mode, b: &mut Buf) {
        let c = b.sel.1;
        self.mode = mode;
        self.anchor = c;
        self.head = c;
        self.show_visual(b);
    }

    /// Apply an operator to the chars [a, e).
    fn apply(&mut self, op: Op, a: usize, e: usize, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        let t = b.chars();
        let e = e.min(t.len());
        let a = a.min(e);
        let s: String = t[a..e].iter().collect();
        match op {
            Op::Delete | Op::Change => {
                self.register = Register { text: s, linewise: false };
                b.replace(a, e, "");
                b.set_cursor(a);
                if op == Op::Change {
                    self.mode = Mode::Insert;
                }
            }
            Op::Yank => {
                self.register = Register { text: s, linewise: false };
                b.set_cursor(a);
            }
            Op::Indent | Op::Outdent => self.apply_lines(op, line_of(&t, a), line_of(&t, e.saturating_sub(1).max(a)), b, env, out),
            Op::Lower | Op::Upper | Op::ToggleCase => {
                let r: String = s.chars().map(|ch| case(op, ch)).collect();
                if r != s {
                    b.replace(a, e, &r);
                }
                b.set_cursor(a);
            }
        }
    }

    /// Apply an operator to whole lines la..=lb.
    fn apply_lines(&mut self, op: Op, la: usize, lb: usize, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        let t = b.chars();
        let n = t.len();
        let s = start_of_line(&t, la);
        let le = line_end(&t, start_of_line(&t, lb));
        let mut body: String = t[s..le].iter().collect();
        body.push('\n');
        match op {
            Op::Yank => {
                self.register = Register { text: body, linewise: true };
                if lb > la {
                    out.push(Action::Message(format!("{} lines yanked", lb - la + 1)));
                }
                if b.sel.1 > s {
                    b.set_cursor(b.sel.1.min(s.max(line_start(&t, b.sel.1))).max(s).min(b.sel.1));
                }
                if line_of(&t, b.sel.1) > la {
                    b.set_cursor(s);
                }
            }
            Op::Delete => {
                self.register = Register { text: body, linewise: true };
                let (a, e) = if le < n {
                    (s, le + 1)
                } else if s > 0 {
                    (s - 1, n)
                } else {
                    (0, n)
                };
                b.replace(a, e, "");
                let t = b.chars();
                let at = start_of_line(&t, la.min(line_count(&t) - 1));
                b.set_cursor(first_non_blank(&t, at));
                if lb > la + 1 {
                    out.push(Action::Message(format!("{} fewer lines", lb - la + 1)));
                }
            }
            Op::Change => {
                self.register = Register { text: body, linewise: true };
                let fnb = first_non_blank(&t, s);
                let indent: String = t[s..fnb.min(le)].iter().collect();
                b.replace(s, le, &indent);
                b.set_cursor(s + indent.chars().count());
                self.mode = Mode::Insert;
            }
            Op::Indent | Op::Outdent => {
                let unit_w = env.indent.chars().count().max(1);
                let mut lines: Vec<String> = t[s..le].iter().collect::<String>().split('\n').map(String::from).collect();
                for l in &mut lines {
                    if op == Op::Indent {
                        if !l.is_empty() {
                            l.insert_str(0, env.indent);
                        }
                    } else {
                        let mut cut = 0;
                        let mut w = 0;
                        for ch in l.chars() {
                            if w >= unit_w {
                                break;
                            }
                            match ch {
                                '\t' => {
                                    cut += 1;
                                    w = unit_w;
                                }
                                ' ' => {
                                    cut += 1;
                                    w += 1;
                                }
                                _ => break,
                            }
                        }
                        l.replace_range(..cut, "");
                    }
                }
                let joined = lines.join("\n");
                b.replace(s, le, &joined);
                let t = b.chars();
                b.set_cursor(first_non_blank(&t, s));
            }
            Op::Lower | Op::Upper | Op::ToggleCase => {
                let r: String = t[s..le].iter().map(|&ch| case(op, ch)).collect();
                b.replace(s, le, &r);
                b.set_cursor(b.sel.1.min(s.max(b.sel.1)));
            }
        }
    }

    fn simple(&mut self, k: char, arg: Option<char>, count: usize, explicit: bool, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        let visual = matches!(self.mode, Mode::Visual | Mode::VisualLine);
        let t = b.chars();
        let n = t.len();
        let c = self.cursor(b).min(n);
        let (ls, le) = (line_start(&t, c), line_end(&t, c));
        match (k, arg) {
            ('i', _) => self.insert_at(b, c),
            ('a', _) => self.insert_at(b, if c < le { c + 1 } else { c }),
            ('I', _) => self.insert_at(b, first_non_blank(&t, ls)),
            ('A', _) => self.insert_at(b, le),
            ('o', _) | ('O', _) if visual => {
                std::mem::swap(&mut self.anchor, &mut self.head);
                self.show_visual(b);
            }
            ('o', _) | ('O', _) => {
                let indent: String = t[ls..first_non_blank(&t, ls).min(le)].iter().collect();
                if k == 'o' {
                    b.replace(le, le, &format!("\n{indent}"));
                    self.insert_at(b, le + 1 + indent.chars().count());
                } else {
                    b.replace(ls, ls, &format!("{indent}\n"));
                    self.insert_at(b, ls + indent.chars().count());
                }
            }
            ('v', _) | ('V', _) => {
                let want = if k == 'v' { Mode::Visual } else { Mode::VisualLine };
                if self.mode == want {
                    self.exit_visual(b);
                } else if visual {
                    self.mode = want;
                    self.show_visual(b);
                } else {
                    self.enter_visual(want, b);
                }
            }
            ('p', _) | ('P', _) => {
                let reg = self.register.clone();
                if reg.text.is_empty() {
                    return;
                }
                if visual {
                    let (a, e) = (self.anchor.min(self.head), self.anchor.max(self.head));
                    let line_mode = self.mode == Mode::VisualLine;
                    self.mode = Mode::Normal;
                    let (a, e) = if line_mode { (line_start(&t, a), (line_end(&t, e) + 1).min(n)) } else { (a, (e + 1).min(n)) };
                    let old: String = t[a..e].iter().collect();
                    let mut ins = reg.text.repeat(count);
                    if reg.linewise && !line_mode {
                        ins = format!("\n{ins}");
                    } else if !reg.linewise && line_mode {
                        ins.push('\n');
                    }
                    b.replace(a, e, &ins);
                    self.register = Register { text: old, linewise: line_mode };
                    b.set_cursor(a);
                    return;
                }
                if reg.linewise {
                    let body = reg.text.repeat(count);
                    let at = if k == 'P' {
                        b.replace(ls, ls, &body);
                        ls
                    } else if le < n {
                        b.replace(le + 1, le + 1, &body);
                        le + 1
                    } else {
                        b.replace(n, n, &format!("\n{}", body.strip_suffix('\n').unwrap_or(&body)));
                        n + 1
                    };
                    let t = b.chars();
                    b.set_cursor(first_non_blank(&t, at));
                    if body.matches('\n').count() > 2 {
                        out.push(Action::Message(format!("{} more lines", body.matches('\n').count())));
                    }
                } else {
                    let body = reg.text.repeat(count);
                    let at = if k == 'p' && c < le { c + 1 } else { c };
                    b.replace(at, at, &body);
                    b.set_cursor(at + body.chars().count().saturating_sub(1));
                }
            }
            ('J', _) => {
                let times = if visual {
                    let (a, e) = (self.anchor.min(self.head), self.anchor.max(self.head));
                    self.mode = Mode::Normal;
                    b.set_cursor(a);
                    (line_of(&t, e) - line_of(&t, a)).max(1)
                } else {
                    count.max(2) - 1
                };
                for _ in 0..times {
                    let t = b.chars();
                    let c = b.sel.1;
                    let e = line_end(&t, c);
                    if e >= t.len() {
                        break;
                    }
                    let mut f = e + 1;
                    while f < t.len() && (t[f] == ' ' || t[f] == '\t') {
                        f += 1;
                    }
                    let next_empty = f >= t.len() || t[f] == '\n';
                    let ends_blank = e > line_start(&t, e) && (t[e - 1] == ' ' || t[e - 1] == '\t');
                    let sep = if next_empty || ends_blank || t.get(f) == Some(&')') { "" } else { " " };
                    b.replace(e, f, sep);
                    b.set_cursor(e);
                }
            }
            ('r', Some(ch)) => {
                if visual {
                    let (a, e) = (self.anchor.min(self.head), (self.anchor.max(self.head) + 1).min(n));
                    let r: String = t[a..e].iter().map(|&x| if x == '\n' { x } else { ch }).collect();
                    b.replace(a, e, &r);
                    self.mode = Mode::Normal;
                    b.set_cursor(a);
                    return;
                }
                if c + count > le {
                    return;
                }
                if ch == ENTER {
                    b.replace(c, c + count, "\n");
                    b.set_cursor(c + 1);
                } else {
                    b.replace(c, c + count, &ch.to_string().repeat(count));
                    b.set_cursor(c + count - 1);
                }
            }
            ('~', _) => {
                if c >= le {
                    return;
                }
                let e = (c + count).min(le);
                let r: String = t[c..e].iter().map(|&x| case(Op::ToggleCase, x)).collect();
                b.replace(c, e, &r);
                b.set_cursor(e.min(le.saturating_sub(1)));
            }
            ('u', _) => {
                for _ in 0..count {
                    out.push(Action::Undo);
                }
            }
            (C_R, _) => {
                for _ in 0..count {
                    out.push(Action::Redo);
                }
            }
            ('.', _) => {
                let dot = self.dot.clone();
                if dot.is_empty() {
                    return;
                }
                self.replaying = true;
                for _ in 0..count {
                    for ch in dot.chars() {
                        self.key_char(ch, b, env, out);
                    }
                }
                self.replaying = false;
            }
            (':', _) => {
                let init = if visual {
                    let (a, e) = (self.anchor.min(self.head), self.anchor.max(self.head));
                    self.last_visual = Some((line_of(&t, a), line_of(&t, e)));
                    self.mode = Mode::Normal;
                    b.set_cursor(clamp(&t, self.head));
                    "'<,'>".to_string()
                } else if explicit {
                    format!(".,.+{}", count - 1)
                } else {
                    String::new()
                };
                self.cmdline = Some((':', init));
            }
            ('/', _) | ('?', _) => self.cmdline = Some((k, String::new())),
            (C_A, _) | (C_X, _) => {
                // Add to (or subtract from) the number at or after the cursor.
                let mut i = c;
                while i < le && !t[i].is_ascii_digit() {
                    i += 1;
                }
                if i >= le {
                    return;
                }
                let mut s = i;
                while s > ls && t[s - 1].is_ascii_digit() {
                    s -= 1;
                }
                let mut e = i;
                while e < le && t[e].is_ascii_digit() {
                    e += 1;
                }
                let neg = s > ls && t[s - 1] == '-';
                let s = if neg { s - 1 } else { s };
                let num: i64 = t[s..e].iter().collect::<String>().parse().unwrap_or(0);
                let v = if k == C_A { num.saturating_add(count as i64) } else { num.saturating_sub(count as i64) };
                let r = v.to_string();
                b.replace(s, e, &r);
                b.set_cursor(s + r.chars().count() - 1);
            }
            ('z', Some(z)) => match z {
                'a' => out.push(Action::ToggleFold),
                'c' => out.push(Action::Fold),
                'o' => out.push(Action::Unfold),
                'M' => out.push(Action::FoldAll),
                'R' => out.push(Action::UnfoldAll),
                _ => {}
            },
            ('Z', Some('Z')) => out.push(Action::SaveClose),
            ('Z', Some('Q')) => out.push(Action::Close { force: true }),
            ('g', Some(g)) => match g {
                'd' | 'D' => out.push(Action::GotoDefinition),
                't' => out.push(Action::NextTab),
                'T' => out.push(Action::PrevTab),
                'v' => {
                    if let Some((la, lb)) = self.last_visual {
                        self.mode = Mode::Visual;
                        self.anchor = start_of_line(&t, la);
                        self.head = line_end(&t, start_of_line(&t, lb)).saturating_sub(1);
                        self.show_visual(b);
                    }
                }
                'J' => {
                    let e = line_end(&t, c);
                    if e < n {
                        b.replace(e, e + 1, "");
                    }
                }
                'i' => self.insert_at(b, c),
                _ => {}
            },
            ('R', _) => self.insert_at(b, c),
            ('D', _) | ('X', _) if visual => {
                self.mode = Mode::VisualLine;
                self.exec(Command::VisualOp(Op::Delete), 1, false, b, env, out);
            }
            ('C', _) | ('S', _) if visual => {
                self.mode = Mode::VisualLine;
                self.exec(Command::VisualOp(Op::Change), 1, false, b, env, out);
            }
            ('Y', _) if visual => {
                self.mode = Mode::VisualLine;
                self.exec(Command::VisualOp(Op::Yank), 1, false, b, env, out);
            }
            _ => {}
        }
        let _ = explicit;
    }

    fn insert_at(&mut self, b: &mut Buf, at: usize) {
        self.mode = Mode::Insert;
        b.set_cursor(at);
    }

    /// Insert mode: only Esc reaches Vim, unless `.` is replaying typed text.
    fn insert_key(&mut self, k: char, b: &mut Buf, _env: &Env) {
        if k == ESC {
            self.mode = Mode::Normal;
            let t = b.chars();
            let c = b.sel.1.min(t.len());
            if let Some((keys, start, len0)) = self.dot_rec.take() {
                let grown = t.len().saturating_sub(len0);
                if c >= start && c - start == grown {
                    let typed: String = t[start..c].iter().map(|&ch| if ch == '\n' { ENTER } else { ch }).collect();
                    self.dot = format!("{keys}{typed}{ESC}");
                } else {
                    self.dot = keys + &ESC.to_string();
                }
            }
            let ls = line_start(&t, c);
            b.set_cursor(clamp(&t, if c > ls { c - 1 } else { c }));
            return;
        }
        if self.replaying {
            let c = b.sel.1;
            match k {
                BS => {
                    if c > 0 {
                        b.replace(c - 1, c, "");
                        b.set_cursor(c - 1);
                    }
                }
                ENTER => {
                    b.replace(c, c, "\n");
                    b.set_cursor(c + 1);
                }
                k if !k.is_control() && (k as u32) < 0xe000 || k == '\t' => {
                    b.replace(c, c, &k.to_string());
                    b.set_cursor(c + 1);
                }
                _ => {}
            }
        }
    }

    // ---------------------------------------------------------------- command line

    fn cmdline_key(&mut self, k: char, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        let Some((kind, line)) = &mut self.cmdline else { return };
        match k {
            ESC => self.cmdline = None,
            BS => {
                if line.pop().is_none() {
                    self.cmdline = None;
                }
            }
            ENTER => {
                let (kind, line) = (*kind, std::mem::take(line));
                self.cmdline = None;
                if kind == ':' {
                    self.ex(&line, b, env, out);
                } else {
                    let pat = if line.is_empty() { self.last_search.as_ref().map(|s| s.0.clone()).unwrap_or_default() } else { line };
                    if pat.is_empty() {
                        return;
                    }
                    self.last_search = Some((pat.clone(), kind == '/'));
                    let c = b.sel.1;
                    if let Some(at) = search(&b.text, &pat, c, kind == '/', out) {
                        b.set_cursor(at);
                    }
                }
            }
            k if !k.is_control() && (k as u32) < 0xe000 || k == '\t' => line.push(k),
            _ => {}
        }
    }

    /// Run an Ex command (`:w`, `:q`, `:%s/a/b/g`, `:42`, …).
    fn ex(&mut self, line: &str, b: &mut Buf, env: &Env, out: &mut Vec<Action>) {
        let t = b.chars();
        let cur = line_of(&t, b.sel.1);
        let last = line_count(&t) - 1;
        let s = line.trim();
        // Line range
        let mut rest = s;
        let mut range: Option<(usize, usize)> = None;
        let addr = |r: &mut &str| -> Option<usize> {
            let base = if let Some(x) = r.strip_prefix('.') {
                *r = x;
                Some(cur)
            } else if let Some(x) = r.strip_prefix('$') {
                *r = x;
                Some(last)
            } else {
                let d: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
                if d.is_empty() {
                    None
                } else {
                    *r = &r[d.len()..];
                    Some(d.parse::<usize>().unwrap_or(1).saturating_sub(1))
                }
            };
            let mut v = base?;
            while let Some(sign) = r.chars().next().filter(|c| *c == '+' || *c == '-') {
                *r = &r[1..];
                let d: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
                *r = &r[d.len()..];
                let k: usize = d.parse().unwrap_or(1);
                v = if sign == '+' { v + k } else { v.saturating_sub(k) };
            }
            Some(v.min(last))
        };
        if let Some(x) = rest.strip_prefix('%') {
            rest = x;
            range = Some((0, last));
        } else if let Some(x) = rest.strip_prefix("'<,'>") {
            rest = x;
            range = self.last_visual;
        } else if let Some(a) = addr(&mut rest) {
            if let Some(x) = rest.strip_prefix(',') {
                rest = x;
                let e = addr(&mut rest).unwrap_or(a);
                range = Some((a.min(e), a.max(e)));
            } else {
                range = Some((a, a));
            }
        }
        let rest = rest.trim();
        if rest.is_empty() {
            if let Some((_, l)) = range {
                let at = start_of_line(&t, l);
                b.set_cursor(first_non_blank(&t, at));
            }
            return;
        }
        let (name, bang) = match rest.strip_suffix('!') {
            Some(x) if !x.contains(' ') => (x, true),
            _ => (rest, false),
        };
        match name {
            "w" | "write" | "up" | "update" => out.push(Action::Save),
            "wa" | "wall" => out.push(Action::SaveAll),
            "q" | "quit" | "close" | "bd" | "bdelete" => out.push(Action::Close { force: bang }),
            "wq" | "x" | "xit" | "exit" => out.push(Action::SaveClose),
            "qa" | "qall" | "quitall" => out.push(Action::QuitAll { force: bang }),
            "wqa" | "wqall" | "xa" | "xall" => out.push(Action::SaveQuitAll),
            "noh" | "nohlsearch" => {}
            "bn" | "bnext" | "tabn" | "tabnext" => out.push(Action::NextTab),
            "bp" | "bprev" | "bprevious" | "tabp" | "tabprevious" | "tabN" => out.push(Action::PrevTab),
            "set rnu" | "set relativenumber" => out.push(Action::SetRelativeNumbers(true)),
            "set nornu" | "set norelativenumber" | "set nu" | "set number" => out.push(Action::SetRelativeNumbers(false)),
            "d" | "delete" | "y" | "yank" | ">" | "<" => {
                let (la, lb) = range.unwrap_or((cur, cur));
                let op = match name.chars().next() {
                    Some('d') => Op::Delete,
                    Some('y') => Op::Yank,
                    Some('>') => Op::Indent,
                    _ => Op::Outdent,
                };
                self.apply_lines(op, la, lb, b, env, out);
            }
            _ if name.starts_with('s') && name.len() > 1 && !name[1..].starts_with(|c: char| c.is_alphanumeric() || c == ' ') => {
                let (la, lb) = range.unwrap_or((cur, cur));
                self.substitute(&rest[1..], la, lb, b, out);
            }
            _ if name.starts_with("s ") || name == "s" => out.push(Action::Error("Usage: :s/pattern/replacement/g".into())),
            _ => out.push(Action::Error(format!("Not an editor command: {rest}"))),
        }
    }

    fn substitute(&mut self, spec: &str, la: usize, lb: usize, b: &mut Buf, out: &mut Vec<Action>) {
        let mut chars = spec.chars();
        let Some(delim) = chars.next() else { return };
        // Split on unescaped delimiters.
        let mut parts = vec![String::new()];
        let mut esc = false;
        for ch in chars {
            if esc {
                if ch != delim {
                    parts.last_mut().unwrap().push('\\');
                }
                parts.last_mut().unwrap().push(ch);
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == delim && parts.len() < 3 {
                parts.push(String::new());
            } else {
                parts.last_mut().unwrap().push(ch);
            }
        }
        if esc {
            parts.last_mut().unwrap().push('\\');
        }
        let pat = if parts[0].is_empty() { self.last_search.as_ref().map(|s| s.0.clone()).unwrap_or_default() } else { parts[0].clone() };
        if pat.is_empty() {
            return;
        }
        let rep_src = parts.get(1).cloned().unwrap_or_default();
        let flags = parts.get(2).cloned().unwrap_or_default();
        let global = flags.contains('g');
        let pat_for_re = if flags.contains('I') {
            pat.clone()
        } else if flags.contains('i') {
            pat.to_lowercase()
        } else {
            pat.clone()
        };
        let Some(re) = vim_regex(&pat_for_re) else {
            out.push(Action::Error(format!("Invalid pattern: {pat}")));
            return;
        };
        // Vim replacement -> regex replacement: & and \0 are the match, \1.. groups, \n newline.
        let mut rep = String::new();
        let mut it = rep_src.chars().peekable();
        while let Some(ch) = it.next() {
            match ch {
                '$' => rep.push_str("$$"),
                '&' => rep.push_str("${0}"),
                '\\' => match it.next() {
                    Some(d) if d.is_ascii_digit() => rep.push_str(&format!("${{{d}}}")),
                    Some('n') | Some('r') => rep.push('\n'),
                    Some('t') => rep.push('\t'),
                    Some('&') => rep.push('&'),
                    Some(x) => rep.push(x),
                    None => rep.push('\\'),
                },
                c => rep.push(c),
            }
        }
        self.last_search = Some((pat.clone(), true));
        let t = b.chars();
        let s = start_of_line(&t, la);
        let e = line_end(&t, start_of_line(&t, lb));
        let region: String = t[s..e].iter().collect();
        let mut count = 0;
        let mut lines_hit = 0;
        let new: Vec<String> = region
            .split('\n')
            .map(|l| {
                let n = if global { re.find_iter(l).count() } else { usize::from(re.is_match(l)) };
                if n == 0 {
                    return l.to_string();
                }
                count += n;
                lines_hit += 1;
                if global { re.replace_all(l, rep.as_str()).into_owned() } else { re.replace(l, rep.as_str()).into_owned() }
            })
            .collect();
        if count == 0 {
            out.push(Action::Error(format!("Pattern not found: {pat}")));
            return;
        }
        b.replace(s, e, &new.join("\n"));
        let t = b.chars();
        let at = start_of_line(&t, lb.min(line_count(&t) - 1));
        b.set_cursor(first_non_blank(&t, at));
        if count > 1 {
            out.push(Action::Message(format!("{count} substitutions on {lines_hit} line{}", if lines_hit == 1 { "" } else { "s" })));
        }
    }
}

fn case(op: Op, ch: char) -> char {
    match op {
        Op::Lower => ch.to_lowercase().next().unwrap_or(ch),
        Op::Upper => ch.to_uppercase().next().unwrap_or(ch),
        _ => {
            if ch.is_lowercase() {
                ch.to_uppercase().next().unwrap_or(ch)
            } else {
                ch.to_lowercase().next().unwrap_or(ch)
            }
        }
    }
}

/// The bracket matching the one at `i`.
fn match_pair(t: &[char], i: usize) -> Option<usize> {
    let (open, close, fwd) = match t.get(i)? {
        '(' => ('(', ')', true),
        ')' => ('(', ')', false),
        '[' => ('[', ']', true),
        ']' => ('[', ']', false),
        '{' => ('{', '}', true),
        '}' => ('{', '}', false),
        '<' => ('<', '>', true),
        '>' => ('<', '>', false),
        _ => return None,
    };
    let mut depth = 0i32;
    if fwd {
        for (j, &ch) in t.iter().enumerate().skip(i) {
            if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
        }
    } else {
        for j in (0..=i).rev() {
            if t[j] == close {
                depth += 1;
            } else if t[j] == open {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
        }
    }
    None
}

/// The open bracket of the innermost pair around `c` (or at it).
fn enclosing_open(t: &[char], c: usize, open: char, close: char) -> Option<usize> {
    if t.get(c) == Some(&open) {
        return Some(c);
    }
    if t.get(c) == Some(&close) {
        return match_pair(t, c);
    }
    let mut depth = 0;
    for j in (0..c.min(t.len())).rev() {
        if t[j] == close {
            depth += 1;
        } else if t[j] == open {
            if depth == 0 {
                return Some(j);
            }
            depth -= 1;
        }
    }
    None
}

/// Next (or previous) match of a Vim pattern from char `c`, wrapping around the file.
fn search(text: &str, pat: &str, c: usize, fwd: bool, out: &mut Vec<Action>) -> Option<usize> {
    let Some(re) = vim_regex(pat) else {
        out.push(Action::Error(format!("Invalid pattern: {pat}")));
        return None;
    };
    let cb = byte_of(text, c);
    let hit = if fwd {
        let after = text[cb..].chars().next().map(|ch| cb + ch.len_utf8()).unwrap_or(text.len());
        match re.find_at(text, after).filter(|m| m.start() > cb || m.end() > m.start()) {
            Some(m) => Some(m.start()),
            None => {
                let m = re.find(text).map(|m| m.start());
                if m.is_some() {
                    out.push(Action::Message("search hit BOTTOM, continuing at TOP".into()));
                }
                m
            }
        }
    } else {
        let mut before = None;
        let mut lastm = None;
        for m in re.find_iter(text) {
            if m.start() < cb {
                before = Some(m.start());
            }
            lastm = Some(m.start());
        }
        if before.is_none() && lastm.is_some() {
            out.push(Action::Message("search hit TOP, continuing at BOTTOM".into()));
        }
        before.or(lastm)
    };
    match hit {
        Some(bi) => Some(char_of(text, bi)),
        None => {
            out.push(Action::Error(format!("Pattern not found: {pat}")));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run keys on `text` with the cursor at `|` and return the text with `|` at the new cursor.
    fn run(text: &str, keys: &str) -> String {
        let (v, _, _) = run_full(text, keys);
        v
    }

    fn run_full(text: &str, keys: &str) -> (String, Vim, Vec<Action>) {
        let c = text.chars().position(|c| c == '|').expect("cursor");
        let clean: String = text.chars().filter(|&c| c != '|').collect();
        let mut b = Buf::new(clean, (c, c));
        let mut vim = Vim::new();
        let env = Env { indent: "    ", page: 20 };
        let mut actions = vec![];
        for k in keys.chars() {
            let k = match k {
                '⎋' => VKey::Esc,
                '⏎' => VKey::Enter,
                '⌫' => VKey::Backspace,
                k => VKey::Char(k),
            };
            if vim.mode == Mode::Insert && !matches!(k, VKey::Esc) {
                // Simulate the text widget typing in insert mode.
                if let VKey::Char(ch) = k {
                    let c = b.sel.1;
                    b.replace(c, c, &ch.to_string());
                    b.set_cursor(c + 1);
                }
                continue;
            }
            actions.extend(vim.key(k, &mut b, &env));
        }
        let mut s = b.text.clone();
        let at = byte_of(&s, b.sel.1);
        s.insert(at, '|');
        (s, vim, actions)
    }

    #[test]
    fn motions() {
        assert_eq!(run("|hello world foo", "w"), "hello |world foo");
        assert_eq!(run("|hello world foo", "2w"), "hello world |foo");
        assert_eq!(run("hello world |foo", "b"), "hello |world foo");
        assert_eq!(run("|hello world", "e"), "hell|o world");
        assert_eq!(run("|hello world", "$"), "hello worl|d");
        assert_eq!(run("  hel|lo", "0"), "|  hello");
        assert_eq!(run("  hel|lo", "^"), "  |hello");
        assert_eq!(run("|foo.bar(baz)", "w"), "foo|.bar(baz)");
        assert_eq!(run("|foo.bar(baz)", "W"), "foo.bar(baz|)");
        assert_eq!(run("|one\ntwo\nthree", "G"), "one\ntwo\n|three");
        assert_eq!(run("one\ntwo\nth|ree", "gg"), "|one\ntwo\nthree");
        assert_eq!(run("|one\ntwo\nthree", "2G"), "one\n|two\nthree");
        assert_eq!(run("|a(b[c]d)e", "f["), "a(b|[c]d)e");
        assert_eq!(run("|a(b[c]d)e", "t]"), "a(b[|c]d)e");
        assert_eq!(run("|a,b,c,d", "f,;;"), "a,b,c|,d");
        assert_eq!(run("|a,b,c,d", "f,;,"), "a|,b,c,d");
        assert_eq!(run("|(a (b) c)", "%"), "(a (b) c|)");
        assert_eq!(run("one\n|two\n\nfour\nfive\n\nseven", "}"), "one\ntwo\n|\nfour\nfive\n\nseven");
        assert_eq!(run("one\n|two\n\nfour\nfive\n\nseven", "2}"), "one\ntwo\n\nfour\nfive\n|\nseven");
    }

    #[test]
    fn vertical_keeps_column() {
        assert_eq!(run("abc|def\nx\nabcdef", "jj"), "abcdef\nx\nabc|def");
        assert_eq!(run("ab|c\nabcdef", "$j"), "abc\nabcde|f");
    }

    #[test]
    fn deletes() {
        assert_eq!(run("|hello world", "dw"), "|world");
        assert_eq!(run("|hello world", "x"), "|ello world");
        assert_eq!(run("hello worl|d", "x"), "hello wor|l");
        assert_eq!(run("|hello world", "3x"), "|lo world");
        assert_eq!(run("hello |world", "D"), "hello| ");
        assert_eq!(run("one\n|two\nthree", "dd"), "one\n|three");
        assert_eq!(run("one\ntwo\n|three", "dd"), "one\n|two");
        assert_eq!(run("|one\ntwo\nthree", "2dd"), "|three");
        assert_eq!(run("|one\ntwo\nthree", "dj"), "|three");
        assert_eq!(run("one\n|two\nthree", "dk"), "|three");
        assert_eq!(run("|one\ntwo\nthree", "dG"), "|");
        // dw at the last word of a line keeps the newline
        assert_eq!(run("one |two\nthree", "dw"), "one| \nthree");
        assert_eq!(run("a |b c d", "d2w"), "a |d");
        assert_eq!(run("a |b c d", "2dw"), "a |d");
        assert_eq!(run("fn(a, |b)", "dt)"), "fn(a, |)");
        assert_eq!(run("fn(a, |b)", "df)"), "fn(a,| ");
    }

    #[test]
    fn text_objects() {
        assert_eq!(run("foo b|ar baz", "diw"), "foo | baz");
        assert_eq!(run("foo b|ar baz", "daw"), "foo |baz");
        assert_eq!(run("x = \"he|llo\";", "di\""), "x = \"|\";");
        assert_eq!(run("x = \"he|llo\";", "da\""), "x = |;");
        assert_eq!(run("f(a, (b|), c)", "di("), "f(a, (|), c)");
        assert_eq!(run("f(a, |(b), c)", "di("), "f(a, (|), c)");
        assert_eq!(run("f(a|, b)", "ci(x⎋"), "f(|x)");
        assert_eq!(run("f(a|, b)", "da("), "|f");
        assert_eq!(run("fn x() {\n    a|;\n    b;\n}", "di{"), "fn x() {\n|}");
        assert_eq!(run("a\n|b\nc\n\nd", "dap"), "|d");
    }

    #[test]
    fn change_and_insert() {
        assert_eq!(run("|hello world", "cwbye⎋"), "by|e world");
        assert_eq!(run("hello |world", "C!⎋"), "hello |!");
        assert_eq!(run("  |one\ntwo", "ccX⎋"), "  |X\ntwo");
        assert_eq!(run("|ab", "ix⎋"), "|xab");
        assert_eq!(run("|ab", "ax⎋"), "a|xb");
        assert_eq!(run("a|b", "Ax⎋"), "ab|x");
        assert_eq!(run("  a|b", "Ix⎋"), "  |xab");
        assert_eq!(run("  a|b\nc", "onew⎋"), "  ab\n  ne|w\nc");
        assert_eq!(run("  a|b\nc", "Onew⎋"), "  ne|w\n  ab\nc");
        assert_eq!(run("|abc", "sX⎋"), "|Xbc");
    }

    #[test]
    fn yank_put() {
        assert_eq!(run("|one\ntwo", "yyp"), "one\n|one\ntwo");
        assert_eq!(run("one\n|two", "yyp"), "one\ntwo\n|two");
        assert_eq!(run("|one\ntwo", "yyjP"), "one\n|one\ntwo");
        assert_eq!(run("|one\ntwo", "ddp"), "two\n|one");
        assert_eq!(run("|ab cd", "yawP"), "ab| ab cd");
        assert_eq!(run("|abc", "xp"), "b|ac");
        assert_eq!(run("|ab", "yl3p"), "aaa|ab");
    }

    #[test]
    fn misc() {
        assert_eq!(run("|one\n  two\nthree", "J"), "one| two\nthree");
        assert_eq!(run("|one\n  two\nthree", "3J"), "one two| three");
        assert_eq!(run("|abc", "rx"), "|xbc");
        assert_eq!(run("|abc", "2rx"), "x|xc");
        assert_eq!(run("|abc", "~~"), "AB|c");
        assert_eq!(run("|abc def", "gUiw"), "|ABC def");
        assert_eq!(run("|one\ntwo", ">>"), "    |one\ntwo");
        assert_eq!(run("    |one\ntwo", "<<"), "|one\ntwo");
        assert_eq!(run("|one\ntwo", ">j"), "    |one\n    two");
        assert_eq!(run("x = |41;", "\u{1}"), "x = 4|2;");
        assert_eq!(run("x = |5;", "10\u{18}"), "x = -|5;");
    }

    #[test]
    fn dot_repeat() {
        assert_eq!(run("|a b c d", "dw."), "|c d");
        assert_eq!(run("|one\ntwo\nthree", "dd."), "|three");
        assert_eq!(run("|foo bar", "cwxy⎋w."), "xy x|y");
        assert_eq!(run("|a\nb", "A;⎋j."), "a;\nb|;");
    }

    #[test]
    fn visual() {
        assert_eq!(run("|hello world", "vlld"), "|lo world");
        assert_eq!(run("|hello world", "vey$p"), "hello worldhell|o");
        assert_eq!(run("one\n|two\nthree\nfour", "Vjd"), "one\n|four");
        assert_eq!(run("|one\ntwo", "Vj>"), "    |one\n    two");
        assert_eq!(run("|hello", "vlU"), "|HEllo");
        assert_eq!(run("a |b c", "viwd"), "a | c");
        assert_eq!(run("|hello", "vl⎋"), "h|ello");
        assert_eq!(run("|one\ntwo\nthree", "VjJ"), "one| two\nthree");
        assert_eq!(run("ab|cd", "vlohd"), "|a");
        assert_eq!(run("|one\ntwo", "vX"), "|two");
    }

    #[test]
    fn search_and_ex() {
        assert_eq!(run("|foo bar foo bar", "/bar⏎"), "foo |bar foo bar");
        assert_eq!(run("|foo bar foo bar", "/bar⏎n"), "foo bar foo |bar");
        assert_eq!(run("|foo bar foo bar", "/bar⏎nn"), "foo |bar foo bar");
        assert_eq!(run("foo bar foo |bar", "?foo⏎"), "foo bar |foo bar");
        assert_eq!(run("|foo bar foo", "*"), "foo bar |foo");
        assert_eq!(run("|foo bar foo", "#"), "foo bar |foo");
        assert_eq!(run("|a\nb\nc", ":3⏎"), "a\nb\n|c");
        assert_eq!(run("|a a\na", ":s/a/b/⏎"), "|b a\na");
        assert_eq!(run("|a a\na", ":%s/a/b/g⏎"), "b b\n|b");
        assert_eq!(run("|foo(1) foo(2)", ":s/foo(\\(\\d\\))/bar\\1/g⏎"), "|bar1 bar2");
        assert_eq!(run("|one\ntwo\nthree", "Vj:s/o/0/g⏎"), "0ne\n|tw0\nthree");
        assert_eq!(run("|a\nb\nc", ":2,3d⏎"), "|a");
        let (_, _, acts) = run_full("|a", ":wq⏎");
        assert_eq!(acts, vec![Action::SaveClose]);
        let (_, _, acts) = run_full("|a", ":q!⏎");
        assert_eq!(acts, vec![Action::Close { force: true }]);
        let (_, _, acts) = run_full("|a", ":frobnicate⏎");
        assert!(matches!(acts[0], Action::Error(_)));
    }

    #[test]
    fn modes_and_actions() {
        let (_, vim, _) = run_full("|a", "i");
        assert_eq!(vim.mode, Mode::Insert);
        let (_, vim, _) = run_full("|a", "v");
        assert_eq!(vim.mode, Mode::Visual);
        let (_, _, acts) = run_full("|a", "uu\u{12}");
        assert_eq!(acts, vec![Action::Undo, Action::Undo, Action::Redo]);
        let (_, _, acts) = run_full("|a", "zagd");
        assert_eq!(acts, vec![Action::ToggleFold, Action::GotoDefinition]);
        let (_, vim, _) = run_full("|a", "2d");
        assert_eq!(vim.pending(), "2d");
    }

    #[test]
    fn vim_patterns() {
        let re = vim_regex("\\<foo\\>").unwrap();
        assert!(re.is_match("a foo b") && !re.is_match("foobar"));
        assert!(vim_regex("a(b)").unwrap().is_match("a(b)"));
        assert!(vim_regex("Foo").unwrap().is_match("Foo") && !vim_regex("Foo").unwrap().is_match("foo"));
        assert!(vim_regex("foo").unwrap().is_match("FOO"));
    }
}
