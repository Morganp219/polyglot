//! The code editor view: draws only the rows on screen.
//!
//! egui's `TextEdit` lays the whole buffer out as one galley whenever the text
//! changes (about 150 bytes of memory per character), paints every glyph, and its
//! undo keeps a full copy of the text per step plus one per frame. That is fine for a
//! form field and slow for a 5 MB file. This view instead keeps:
//!
//! * a line index ([`Lines`]) that is patched on each edit instead of rebuilt,
//! * an undo history of small diffs ([`History`]),
//! * a map from lines to visual rows ([`RowMap`]) that knows about folds and wrapping,
//!
//! and each frame lays out only the rows inside the scroll area's clip rect, one
//! small galley per row. Rows have a fixed height, so the position of any line is
//! simple arithmetic.
//!
//! The selection still lives in egui's `TextEditState` under the view id, so code
//! elsewhere that reads or sets a pane's selection keeps working.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;

use eframe::egui::{
    self,
    text::{CCursor, CCursorRange, LayoutJob},
    text_edit::TextEditState,
    Color32, Event, FontId, Galley, Id, ImeEvent, Key, Modifiers, Pos2, Rect, Response, Sense, Stroke, TextFormat, Ui, Vec2,
};

use crate::highlight::{DocHighlight, Highlighting};

// ------------------------------------------------------------------ line index

/// Where every line starts, in bytes and in chars. Patched in place on edits.
#[derive(Default)]
pub struct Lines {
    starts: Vec<u32>,
    chars: Vec<u32>,
    total_chars: usize,
    /// Byte length of the text this index describes (a cheap staleness check).
    len: usize,
    /// Longest line in chars. After edits this is an upper bound, which is all the
    /// horizontal scroll width needs.
    longest: usize,
    rev: u64,
    hash: Cell<Option<u64>>,
    /// Recent edits as (revision after the edit, first line it touched), so caches
    /// can find what changed without comparing the whole text. Complete for
    /// revisions from `log_floor` on.
    log: VecDeque<(u64, usize)>,
    log_floor: u64,
}

impl Lines {
    pub fn new(text: &str) -> Self {
        let mut l = Self::default();
        l.rebuild(text);
        l
    }

    pub fn rebuild(&mut self, text: &str) {
        self.starts.clear();
        self.chars.clear();
        self.starts.push(0);
        self.chars.push(0);
        let mut chars = 0usize;
        let mut line_start_chars = 0usize;
        let mut longest = 0usize;
        let mut last = 0usize;
        for nl in memchr_iter(text.as_bytes()) {
            chars += count_chars(&text.as_bytes()[last..nl]) + 1;
            longest = longest.max(chars - 1 - line_start_chars);
            line_start_chars = chars;
            last = nl + 1;
            self.starts.push(last as u32);
            self.chars.push(chars as u32);
        }
        chars += count_chars(&text.as_bytes()[last..]);
        longest = longest.max(chars - line_start_chars);
        self.total_chars = chars;
        self.longest = longest;
        self.len = text.len();
        self.starts.shrink_to_fit();
        self.chars.shrink_to_fit();
        self.touch();
        self.log.clear();
        self.log_floor = self.rev;
    }

    /// Rebuild if the text was replaced behind our back.
    pub fn sync(&mut self, text: &str) {
        if self.starts.is_empty() || self.len != text.len() {
            self.rebuild(text);
        }
    }

    fn touch(&mut self) {
        // Unique across all documents, so a cache can never mistake one text for another.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.rev = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.hash.set(None);
    }

    /// Changes whenever the text changes.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// First line changed since revision `rev`, or `None` when unknown (a rebuild
    /// or too long ago). `Some(usize::MAX)` means nothing changed.
    pub fn first_changed_since(&self, rev: u64) -> Option<usize> {
        if rev < self.log_floor || rev > self.rev {
            return None;
        }
        Some(self.log.iter().filter(|e| e.0 > rev).map(|e| e.1).min().unwrap_or(usize::MAX))
    }

    /// Hash of the whole text (std `DefaultHasher` over the `str`), computed once per change.
    pub fn hash(&self, text: &str) -> u64 {
        let current = !self.starts.is_empty() && self.len == text.len();
        if let Some(h) = self.hash.get().filter(|_| current) {
            return h;
        }
        use std::hash::{Hash, Hasher};
        let mut s = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut s);
        let h = s.finish();
        if current {
            self.hash.set(Some(h));
        }
        h
    }

    pub fn count(&self) -> usize {
        self.starts.len().max(1)
    }

    pub fn total_chars(&self) -> usize {
        self.total_chars
    }

    pub fn longest(&self) -> usize {
        self.longest
    }

    /// Char index where line `l` (0-based) starts.
    pub fn line_start(&self, l: usize) -> usize {
        self.chars.get(l).map_or(self.total_chars, |&c| c as usize)
    }

    /// Byte offset where line `l` starts.
    pub fn line_byte(&self, l: usize) -> usize {
        self.starts.get(l).map_or(self.len, |&c| c as usize)
    }

    /// Line `l` without its newline.
    pub fn line<'a>(&self, text: &'a str, l: usize) -> &'a str {
        let a = self.line_byte(l);
        let b = self.starts.get(l + 1).map_or(text.len(), |&b| b as usize - 1);
        text.get(a..b.max(a)).unwrap_or("")
    }

    /// Length of line `l` in chars, without the newline.
    pub fn line_chars(&self, l: usize) -> usize {
        match self.chars.get(l + 1) {
            Some(&n) => n as usize - 1 - self.line_start(l),
            None => self.total_chars.saturating_sub(self.line_start(l)),
        }
    }

    /// 0-based line holding char `c`.
    pub fn line_of_char(&self, c: usize) -> usize {
        self.chars.partition_point(|&s| s as usize <= c).saturating_sub(1)
    }

    /// 0-based line holding byte `b`.
    pub fn line_of_byte(&self, b: usize) -> usize {
        self.starts.partition_point(|&s| s as usize <= b).saturating_sub(1)
    }

    pub fn char_to_byte(&self, text: &str, c: usize) -> usize {
        let c = c.min(self.total_chars);
        let l = self.line_of_char(c);
        let col = c - self.line_start(l);
        let start = self.line_byte(l);
        start + text[start..].char_indices().nth(col).map_or(text.len() - start, |(b, _)| b)
    }

    pub fn byte_to_char(&self, text: &str, b: usize) -> usize {
        let b = b.min(text.len());
        let l = self.line_of_byte(b);
        let start = self.line_byte(l);
        self.line_start(l) + text.get(start..b).map_or(0, |s| s.chars().count())
    }

    /// (0-based line, 0-based char column) of char `c`.
    pub fn line_col(&self, c: usize) -> (usize, usize) {
        let l = self.line_of_char(c.min(self.total_chars));
        (l, c.min(self.total_chars) - self.line_start(l))
    }

    /// Patch the index after bytes `a..a+removed` (`removed_chars` chars) were
    /// replaced by `ins`. `text` is the text after the edit.
    fn edit(&mut self, text: &str, a: usize, removed: usize, removed_chars: usize, ins: &str) {
        let la = self.line_of_byte(a);
        // Lines that started inside the removed range are gone.
        let gone_to = self.starts.partition_point(|&s| (s as usize) <= a + removed);
        let a_char = self.line_start(la) + text[self.line_byte(la)..a].chars().count();
        let ins_chars = ins.chars().count();
        let db = ins.len() as i64 - removed as i64;
        let dc = ins_chars as i64 - removed_chars as i64;
        let mut new_starts = Vec::new();
        let mut new_chars = Vec::new();
        let mut cc = 0usize;
        let mut last = 0usize;
        for nl in memchr_iter(ins.as_bytes()) {
            cc += count_chars(&ins.as_bytes()[last..nl]) + 1;
            last = nl + 1;
            new_starts.push((a + nl + 1) as u32);
            new_chars.push((a_char + cc) as u32);
        }
        let added = new_starts.len();
        self.starts.splice(la + 1..gone_to, new_starts);
        self.chars.splice(la + 1..gone_to, new_chars);
        for s in &mut self.starts[la + 1 + added..] {
            *s = (*s as i64 + db) as u32;
        }
        for s in &mut self.chars[la + 1 + added..] {
            *s = (*s as i64 + dc) as u32;
        }
        self.total_chars = (self.total_chars as i64 + dc) as usize;
        self.len = text.len();
        for l in la..=la + added {
            self.longest = self.longest.max(self.line_chars(l));
        }
        self.touch();
        self.log.push_back((self.rev, la));
        if self.log.len() > 256 {
            if let Some((r, _)) = self.log.pop_front() {
                self.log_floor = r;
            }
        }
    }
}

fn memchr_iter(b: &[u8]) -> impl Iterator<Item = usize> + '_ {
    b.iter().enumerate().filter(|(_, &c)| c == b'\n').map(|(i, _)| i)
}

/// Chars in a UTF-8 byte slice (count of non-continuation bytes).
fn count_chars(b: &[u8]) -> usize {
    b.iter().filter(|&&c| (c as i8) >= -0x40).count()
}

// ------------------------------------------------------------------ undo

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum EditKind {
    Typing,
    Delete,
    Other,
}

struct Change {
    at: usize,
    del: String,
    ins: String,
    before: (usize, usize),
    after: (usize, usize),
    kind: EditKind,
    time: f64,
    /// Undone and redone together with the change before it.
    joined: bool,
}

/// Undo history of one document as small diffs, shared by every pane showing it.
#[derive(Default)]
pub struct History {
    undo: VecDeque<Change>,
    redo: Vec<Change>,
    bytes: usize,
}

/// Memory budget for one document's undo history.
const HISTORY_BYTES: usize = 32 * 1024 * 1024;
const HISTORY_STEPS: usize = 5_000;
/// Typing within this many seconds of the last keystroke joins the same undo step.
const MERGE_SECS: f64 = 1.0;

impl History {
    fn cost(c: &Change) -> usize {
        c.del.len() + c.ins.len() + std::mem::size_of::<Change>()
    }

    fn record(&mut self, c: Change) {
        for r in self.redo.drain(..) {
            self.bytes -= Self::cost(&r);
        }
        if let Some(last) = self.undo.back_mut() {
            let recent = c.time - last.time < MERGE_SECS;
            let last_ins = last.ins.chars().count();
            if recent && c.kind == EditKind::Typing && last.kind == EditKind::Typing && c.del.is_empty() && last.at + last_ins == c.at && !c.ins.contains('\n') {
                self.bytes += c.ins.len();
                last.ins.push_str(&c.ins);
                last.after = c.after;
                last.time = c.time;
                return;
            }
            if recent && c.kind == EditKind::Delete && last.kind == EditKind::Delete && c.ins.is_empty() && last.ins.is_empty() {
                let n = c.del.chars().count();
                if c.at + n == last.at {
                    // Backspace
                    self.bytes += c.del.len();
                    last.del.insert_str(0, &c.del);
                    last.at = c.at;
                    last.after = c.after;
                    last.time = c.time;
                    return;
                }
                if c.at == last.at {
                    // Forward delete
                    self.bytes += c.del.len();
                    last.del.push_str(&c.del);
                    last.after = c.after;
                    last.time = c.time;
                    return;
                }
            }
        }
        self.bytes += Self::cost(&c);
        self.undo.push_back(c);
        while (self.bytes > HISTORY_BYTES || self.undo.len() > HISTORY_STEPS) && self.undo.len() > 1 {
            if let Some(old) = self.undo.pop_front() {
                self.bytes -= Self::cost(&old);
            }
        }
    }

    /// Make the last change part of the step before it (e.g. auto-indent after Enter).
    pub fn join_last(&mut self) {
        if self.undo.len() > 1 {
            if let Some(last) = self.undo.back_mut() {
                last.joined = true;
            }
        }
    }

    /// End the current typing run, so the next keystroke starts a new undo step.
    pub fn seal(&mut self) {
        if let Some(last) = self.undo.back_mut() {
            last.time = f64::NEG_INFINITY;
        }
    }
}

/// A document's text with its index and history, for editing.
pub struct Buf<'a> {
    pub text: &'a mut String,
    pub lines: &'a mut Lines,
    pub history: &'a mut History,
}

impl Buf<'_> {
    /// Replace chars `a..b` without touching the history. Returns the removed text.
    fn splice(&mut self, a: usize, b: usize, s: &str) -> String {
        self.lines.sync(self.text);
        let (a, b) = (a.min(b), a.max(b));
        let ab = self.lines.char_to_byte(self.text, a);
        let bb = self.lines.char_to_byte(self.text, b);
        let del = self.text[ab..bb].to_string();
        let del_chars = b.min(self.lines.total_chars()) - a.min(self.lines.total_chars());
        self.text.replace_range(ab..bb, s);
        self.lines.edit(self.text, ab, bb - ab, del_chars, s);
        del
    }

    /// Replace chars `a..b` with `s` and record it for undo. `before` is the
    /// selection to restore on undo. Returns the char index after the inserted text.
    pub fn replace(&mut self, a: usize, b: usize, s: &str, before: (usize, usize), kind: EditKind, now: f64) -> usize {
        let (a, b) = (a.min(b), a.max(b));
        let del = self.splice(a, b, s);
        let end = a + s.chars().count();
        self.history.record(Change { at: a, del, ins: s.to_string(), before, after: (end, end), kind, time: now, joined: false });
        end
    }

    /// Replace the whole text, recording only the part that changed.
    pub fn set(&mut self, new: String) {
        self.lines.sync(self.text);
        if *self.text == new {
            return;
        }
        let (old, newb) = (self.text.as_bytes(), new.as_bytes());
        let mut p = old.iter().zip(newb).take_while(|(x, y)| x == y).count();
        while !self.text.is_char_boundary(p) {
            p -= 1;
        }
        let max_s = old.len().min(newb.len()) - p;
        let mut s = old.iter().rev().zip(newb.iter().rev()).take(max_s).take_while(|(x, y)| x == y).count();
        while !self.text.is_char_boundary(old.len() - s) || !new.is_char_boundary(newb.len() - s) {
            s -= 1;
        }
        let ins = &new[p..new.len() - s];
        let a = self.lines.byte_to_char(self.text, p);
        let b = self.lines.byte_to_char(self.text, old.len() - s);
        let end = a + ins.chars().count();
        self.history.seal();
        self.replace(a, b, ins, (a, b), EditKind::Other, 0.0);
        if let Some(last) = self.history.undo.back_mut() {
            last.after = (a, end);
            last.time = f64::NEG_INFINITY;
        }
    }

    /// Undo the last step. Returns the selection to show.
    pub fn undo(&mut self) -> Option<(usize, usize)> {
        let mut sel = None;
        while let Some(c) = self.history.undo.pop_back() {
            let n = c.ins.chars().count();
            self.splice(c.at, c.at + n, &c.del);
            sel = Some(c.before);
            let joined = c.joined;
            self.history.redo.push(c);
            if !joined {
                break;
            }
        }
        sel
    }

    /// Redo the last undone step. Returns the selection to show.
    pub fn redo(&mut self) -> Option<(usize, usize)> {
        let mut sel = None;
        while let Some(mut c) = self.history.redo.pop() {
            let n = c.del.chars().count();
            self.splice(c.at, c.at + n, &c.ins);
            sel = Some(c.after);
            c.time = f64::NEG_INFINITY;
            self.history.undo.push_back(c);
            if !self.history.redo.last().is_some_and(|n| n.joined) {
                break;
            }
        }
        sel
    }
}

// ------------------------------------------------------------------ rows

/// How lines map to visual rows of equal height.
pub enum RowMap {
    /// One row per line, minus the lines hidden in folded regions.
    Plain { hidden: Vec<(usize, usize)>, lines: usize },
    /// Word wrap: `first[l]` is the first row of line `l` (hidden lines have no rows).
    Wrapped { first: Vec<u32>, cols: usize },
}

impl RowMap {
    pub fn plain(hidden: &[(usize, usize)], lines: usize) -> Self {
        RowMap::Plain { hidden: hidden.to_vec(), lines }
    }

    /// Rows for wrapped lines at `cols` columns. Walks the whole text, so cache it.
    pub fn wrapped(text: &str, index: &Lines, hidden: &[(usize, usize)], cols: usize) -> Self {
        let n = index.count();
        let mut first = Vec::with_capacity(n + 1);
        let mut row = 0u32;
        let mut spans = hidden.iter().peekable();
        for l in 0..n {
            first.push(row);
            while spans.peek().is_some_and(|s| s.1 < l) {
                spans.next();
            }
            if spans.peek().is_some_and(|s| s.0 <= l) {
                continue;
            }
            row += wrap_rows(index.line(text, l), cols) as u32;
        }
        first.push(row);
        RowMap::Wrapped { first, cols }
    }

    pub fn cols(&self) -> Option<usize> {
        match self {
            RowMap::Plain { .. } => None,
            RowMap::Wrapped { cols, .. } => Some(*cols),
        }
    }

    pub fn total(&self) -> usize {
        match self {
            RowMap::Plain { hidden, lines } => lines.saturating_sub(hidden.iter().map(|(a, b)| b + 1 - a).sum()).max(1),
            RowMap::Wrapped { first, .. } => (*first.last().unwrap_or(&0) as usize).max(1),
        }
    }

    /// First row of line `l`. A hidden line maps to the row of its fold header.
    pub fn row_of_line(&self, l: usize) -> usize {
        match self {
            RowMap::Plain { hidden, .. } => {
                let mut row = l;
                for &(a, b) in hidden {
                    if a > l {
                        break;
                    }
                    row = row.saturating_sub(b.min(l) + 1 - a);
                }
                row
            }
            RowMap::Wrapped { first, .. } => {
                let r = first.get(l).copied().unwrap_or(*first.last().unwrap_or(&0)) as usize;
                // A hidden line has no rows of its own: use the previous visible row.
                if first.get(l + 1).is_some_and(|&n| n as usize == r) { r.saturating_sub(1) } else { r }
            }
        }
    }

    /// Calls `f` with the first row of each of the first `lines` lines, in order.
    /// Hidden lines get the row of their fold header.
    pub fn each_line_row(&self, lines: usize, mut f: impl FnMut(usize)) {
        match self {
            RowMap::Plain { hidden, .. } => {
                let mut row = 0usize;
                let mut spans = hidden.iter().peekable();
                for l in 0..lines {
                    while spans.peek().is_some_and(|s| s.1 < l) {
                        spans.next();
                    }
                    if spans.peek().is_some_and(|s| s.0 <= l) {
                        f(row.saturating_sub(1));
                    } else {
                        f(row);
                        row += 1;
                    }
                }
            }
            RowMap::Wrapped { .. } => (0..lines).for_each(|l| f(self.row_of_line(l))),
        }
    }

    /// Number of rows line `l` takes (0 when hidden).
    pub fn rows_of_line(&self, l: usize) -> usize {
        match self {
            RowMap::Plain { hidden, .. } => usize::from(!hidden.iter().any(|&(a, b)| a <= l && l <= b)),
            RowMap::Wrapped { first, .. } => match (first.get(l), first.get(l + 1)) {
                (Some(&a), Some(&b)) => (b - a) as usize,
                _ => 0,
            },
        }
    }

    /// (line, row within the line) shown at visual row `r`.
    pub fn line_at_row(&self, r: usize) -> (usize, usize) {
        match self {
            RowMap::Plain { hidden, .. } => {
                let mut line = r;
                for &(a, b) in hidden {
                    if a > line {
                        break;
                    }
                    line += b + 1 - a;
                }
                (line, 0)
            }
            RowMap::Wrapped { first, .. } => {
                let l = first.partition_point(|&s| s as usize <= r).saturating_sub(1).min(first.len().saturating_sub(2));
                (l, r.saturating_sub(first[l] as usize))
            }
        }
    }
}

/// Columns a char takes: tabs are drawn 4 spaces wide, wide East Asian chars 2.
fn char_cols(c: char) -> usize {
    match c {
        '\t' => 4,
        '\u{1100}'..='\u{115F}' | '\u{2E80}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7A3}' | '\u{F900}'..='\u{FAFF}' | '\u{FE30}'..='\u{FE4F}' | '\u{FF00}'..='\u{FF60}' | '\u{FFE0}'..='\u{FFE6}' | '\u{1F300}'..='\u{1F64F}' | '\u{1F900}'..='\u{1F9FF}' | '\u{20000}'..='\u{3FFFD}' => 2,
        _ => 1,
    }
}

/// Char offsets where wrapped rows of `line` start (after the first), breaking
/// after the last space that fits when there is one.
fn wrap_each(line: &str, cols: usize, mut f: impl FnMut(usize)) {
    let cols = cols.max(8);
    let (mut col, mut row_start) = (0usize, 0usize);
    let mut space: Option<(usize, usize)> = None; // (char after the space, col there)
    for (i, ch) in line.chars().enumerate() {
        let w = char_cols(ch);
        // Spaces may hang past the edge, so a row never starts with the space it broke at.
        if col + w > cols && i > row_start && ch != ' ' {
            match space.filter(|s| s.0 > row_start) {
                Some((at, at_col)) => {
                    f(at);
                    row_start = at;
                    col -= at_col;
                }
                None => {
                    f(i);
                    row_start = i;
                    col = 0;
                }
            }
            space = None;
        }
        col += w;
        if ch == ' ' || ch == '\t' {
            space = Some((i + 1, col));
        }
    }
}

pub fn wrap_rows(line: &str, cols: usize) -> usize {
    let mut n = 1;
    wrap_each(line, cols, |_| n += 1);
    n
}

fn wrap_breaks(line: &str, cols: usize) -> Vec<usize> {
    let mut v = Vec::new();
    wrap_each(line, cols, |b| v.push(b));
    v
}

// ------------------------------------------------------------------ widget

/// Lines longer than this are laid out only around the visible columns (no wrap).
const LONG_LINE: usize = 2000;

#[derive(Clone, Default)]
struct ViewState {
    /// Column (x) to aim for when moving up and down.
    desired_x: Option<f32>,
    /// IME composition in progress, drawn at the cursor but not in the text yet.
    preedit: Option<String>,
    last_interaction: f64,
}

pub struct View<'a> {
    pub id: Id,
    pub font: FontId,
    pub row_h: f32,
    pub rows: &'a RowMap,
    pub hl: &'a Highlighting,
    pub hl_cache: &'a mut DocHighlight,
    pub syntax: &'a str,
    pub theme: &'a str,
    pub fg: Color32,
    /// False while something else owns the pointer (a column selection being dragged).
    pub interactive: bool,
    /// Keep Escape (instead of letting it end the focus): for extra cursors and Vim.
    pub keep_escape: bool,
}

/// A row on screen and its layout.
struct VisRow {
    row: usize,
    line: usize,
    /// Char range of the line shown in this row (columns within the line).
    start: usize,
    end: usize,
    /// x of the row's first char, relative to the text origin.
    x0: f32,
    galley: Arc<Galley>,
}

pub struct Output {
    pub response: Response,
    /// (secondary, primary) char indices of the selection.
    pub cursor: Option<(usize, usize)>,
    origin: Pos2,
    row_h: f32,
    char_w: f32,
    visible: Vec<VisRow>,
}

impl Output {
    /// Screen rect of char `c` (zero width, one row tall). Exact for rows on
    /// screen, estimated from the column for others.
    pub fn char_rect(&self, lines: &Lines, text: &str, rows: &RowMap, c: usize) -> Rect {
        let (line, col) = lines.line_col(c);
        let on_row = self.visible.iter().filter(|v| v.line == line && v.start <= col && col <= v.end);
        // A char at a wrap point belongs to the next row.
        if let Some(v) = on_row.clone().find(|v| col < v.end || v.end == lines.line_chars(line)).or(on_row.last()) {
            let x = v.galley.pos_from_cursor(CCursor::new(col - v.start)).min.x;
            let y = self.origin.y + v.row as f32 * self.row_h;
            return Rect::from_min_size(Pos2::new(self.origin.x + v.x0 + x, y), Vec2::new(0.0, self.row_h));
        }
        let mut row = rows.row_of_line(line);
        let mut col0 = 0;
        if let Some(cols) = rows.cols() {
            for b in wrap_breaks(lines.line(text, line), cols) {
                if b <= col {
                    row += 1;
                    col0 = b;
                }
            }
        }
        let y = self.origin.y + row as f32 * self.row_h;
        Rect::from_min_size(Pos2::new(self.origin.x + (col - col0) as f32 * self.char_w, y), Vec2::new(0.0, self.row_h))
    }

    /// The char whose glyph is under `pos`, if any (only rows on screen).
    pub fn char_at(&self, lines: &Lines, pos: Pos2) -> Option<usize> {
        let row = ((pos.y - self.origin.y) / self.row_h).floor();
        if row < 0.0 {
            return None;
        }
        let v = self.visible.iter().find(|v| v.row == row as usize)?;
        let rel = Vec2::new(pos.x - self.origin.x - v.x0, self.row_h * 0.5);
        let cc = v.galley.cursor_from_pos(rel);
        let r = v.galley.pos_from_cursor(cc);
        let i = if rel.x < r.left() { cc.index.0.saturating_sub(1) } else { cc.index.0 };
        (v.start + i < v.end).then(|| lines.line_start(v.line) + v.start + i)
    }

    /// Top of the text (row 0) on screen.
    pub fn origin(&self) -> Pos2 {
        self.origin
    }

    /// The char nearest to `pos` (clamped to the text). Exact on rows on screen,
    /// estimated from the column elsewhere.
    pub fn pick(&self, lines: &Lines, text: &str, rows: &RowMap, pos: Pos2) -> usize {
        let row = (((pos.y - self.origin.y) / self.row_h).floor().max(0.0) as usize).min(rows.total() - 1);
        if let Some(v) = self.visible.iter().find(|v| v.row == row) {
            let cc = v.galley.cursor_from_pos(Vec2::new(pos.x - self.origin.x - v.x0, self.row_h * 0.5));
            return lines.line_start(v.line) + v.start + cc.index.0.min(v.end - v.start);
        }
        let (line, sub) = rows.line_at_row(row);
        let line = line.min(lines.count() - 1);
        let n = lines.line_chars(line);
        let mut a = 0;
        if let Some(cols) = rows.cols() {
            a = wrap_breaks(lines.line(text, line), cols).get(sub.wrapping_sub(1)).copied().unwrap_or(0);
        }
        let col = a + ((pos.x - self.origin.x) / self.char_w).round().max(0.0) as usize;
        lines.line_start(line) + col.min(n)
    }
}

fn load_sel(ctx: &egui::Context, id: Id, total: usize) -> (usize, usize) {
    TextEditState::load(ctx, id)
        .and_then(|s| s.cursor.char_range())
        .map(|r| (r.secondary.index.0.min(total), r.primary.index.0.min(total)))
        .unwrap_or((0, 0))
}

pub fn store_sel(ctx: &egui::Context, id: Id, sel: (usize, usize)) {
    let mut st = TextEditState::load(ctx, id).unwrap_or_default();
    st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(sel.0), CCursor::new(sel.1))));
    st.store(ctx, id);
}

#[derive(PartialEq, Clone, Copy)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

/// Start of the word before char `c` (crossing to the end of the previous line at column 0).
fn word_left(lines: &Lines, text: &str, c: usize) -> usize {
    let (l, col) = lines.line_col(c);
    if col == 0 {
        return c.saturating_sub(1);
    }
    let chars: Vec<char> = lines.line(text, l).chars().take(col).collect();
    let mut i = col;
    while i > 0 && class(chars[i - 1]) == Class::Space {
        i -= 1;
    }
    if i > 0 {
        let k = class(chars[i - 1]);
        while i > 0 && class(chars[i - 1]) == k {
            i -= 1;
        }
    }
    lines.line_start(l) + i
}

/// End of the word after char `c` (crossing to the next line at the end of a line).
fn word_right(lines: &Lines, text: &str, c: usize) -> usize {
    let (l, col) = lines.line_col(c);
    let n = lines.line_chars(l);
    if col >= n {
        return (c + 1).min(lines.total_chars());
    }
    let chars: Vec<char> = lines.line(text, l).chars().collect();
    let mut i = col;
    while i < n && class(chars[i]) == Class::Space {
        i += 1;
    }
    if i < n {
        let k = class(chars[i]);
        while i < n && class(chars[i]) == k {
            i += 1;
        }
    }
    lines.line_start(l) + i
}

/// The word (or run of punctuation / spaces) around char `c`.
fn word_at(lines: &Lines, text: &str, c: usize) -> (usize, usize) {
    let (l, col) = lines.line_col(c);
    let chars: Vec<char> = lines.line(text, l).chars().collect();
    if chars.is_empty() {
        return (c, c);
    }
    let at = col.min(chars.len() - 1);
    let k = class(chars[at]);
    let (mut a, mut b) = (at, at + 1);
    while a > 0 && class(chars[a - 1]) == k {
        a -= 1;
    }
    while b < chars.len() && class(chars[b]) == k {
        b += 1;
    }
    let s = lines.line_start(l);
    (s + a, s + b)
}

impl View<'_> {
    /// Columns of `line` shown in its row `sub` (wrapping) or around the visible x range (long lines).
    fn segment(&self, text: &str, lines: &Lines, line: usize, sub: usize, x_range: (f32, f32), char_w: f32) -> (usize, usize, f32) {
        let n = lines.line_chars(line);
        if let Some(cols) = self.rows.cols() {
            let breaks = wrap_breaks(lines.line(text, line), cols);
            let a = if sub == 0 { 0 } else { breaks.get(sub - 1).copied().unwrap_or(n) };
            let b = breaks.get(sub).copied().unwrap_or(n);
            return (a, b, 0.0);
        }
        if n <= LONG_LINE {
            return (0, n, 0.0);
        }
        // Very long line: lay out only the columns in view (positions estimated from the
        // monospace advance, so tabs and wide glyphs before the window shift it slightly).
        let a = ((x_range.0 / char_w).floor().max(0.0) as usize).saturating_sub(16).min(n);
        let b = ((x_range.1 / char_w).ceil() as usize + 16).min(n).max(a);
        (a, b, a as f32 * char_w)
    }

    fn layout_row(&mut self, ui: &Ui, text: &str, lines: &Lines, line: usize, a: usize, b: usize) -> Arc<Galley> {
        let s = lines.line(text, line);
        let byte_of = |col: usize| s.char_indices().nth(col).map_or(s.len(), |(i, _)| i);
        let (ba, bb) = (byte_of(a), byte_of(b));
        let mut job = LayoutJob::default();
        job.wrap.max_width = f32::INFINITY;
        let fmt = |color: Color32, italic: bool, underline: bool| {
            let mut f = TextFormat::simple(self.font.clone(), color);
            f.italics = italic;
            if underline {
                f.underline = Stroke::new(1.0, color);
            }
            f
        };
        let mut pos = 0usize;
        for (len, color, italic, underline) in self.hl_cache.line_runs(line) {
            let (x, y) = (pos.max(ba), (pos + len).min(bb).min(s.len()));
            if x < y {
                if let Some(t) = s.get(x..y) {
                    job.append(t, 0.0, fmt(color, italic, underline));
                }
            }
            pos += len;
            if pos >= bb {
                break;
            }
        }
        if pos.max(ba) < bb {
            if let Some(t) = s.get(pos.max(ba)..bb) {
                job.append(t, 0.0, fmt(self.fg, false, false));
            }
        }
        if job.sections.is_empty() {
            job.append("", 0.0, fmt(self.fg, false, false));
        }
        ui.fonts_mut(|f| f.layout_job(job))
    }

    /// The char at `pos` (clamped to the text), for clicks and drags.
    fn char_at_pos(&mut self, ui: &Ui, text: &str, lines: &Lines, origin: Pos2, pos: Pos2, char_w: f32) -> usize {
        let total = self.rows.total();
        let row = (((pos.y - origin.y) / self.row_h).floor().max(0.0) as usize).min(total - 1);
        let (line, sub) = self.rows.line_at_row(row);
        let line = line.min(lines.count() - 1);
        let x = pos.x - origin.x;
        let (a, b, x0) = self.segment(text, lines, line, sub, (x - 400.0, x + 400.0), char_w);
        let g = self.layout_row(ui, text, lines, line, a, b);
        let cc = g.cursor_from_pos(Vec2::new(x - x0, self.row_h * 0.5));
        let mut col = a + cc.index.0.min(b - a);
        // Clicking past the end of a wrapped row puts the cursor before the wrap point.
        if col == b && b < lines.line_chars(line) && b > a {
            col -= 1;
        }
        lines.line_start(line) + col
    }

    /// x of char `c` within its row and that row's index.
    fn x_of(&mut self, ui: &Ui, text: &str, lines: &Lines, c: usize, char_w: f32) -> (usize, f32) {
        let (line, col) = lines.line_col(c);
        let mut sub = 0;
        if let Some(cols) = self.rows.cols() {
            sub = wrap_breaks(lines.line(text, line), cols).iter().filter(|&&b| b <= col).count();
        }
        let row = self.rows.row_of_line(line) + sub;
        let guess = col as f32 * char_w;
        let (a, b, x0) = self.segment(text, lines, line, sub, (guess - 400.0, guess + 400.0), char_w);
        let g = self.layout_row(ui, text, lines, line, a, b);
        (row, x0 + g.pos_from_cursor(CCursor::new(col.clamp(a, b) - a)).min.x)
    }

    /// Move `c` by `d` rows, aiming for `x`.
    fn vertical(&mut self, ui: &Ui, text: &str, lines: &Lines, c: usize, d: isize, x: f32, char_w: f32) -> usize {
        let (row, _) = self.x_of(ui, text, lines, c, char_w);
        let target = row as isize + d;
        if target < 0 {
            return 0;
        }
        if target as usize >= self.rows.total() {
            return lines.total_chars();
        }
        let (line, sub) = self.rows.line_at_row(target as usize);
        let line = line.min(lines.count() - 1);
        let (a, b, x0) = self.segment(text, lines, line, sub, (x - 400.0, x + 400.0), char_w);
        let g = self.layout_row(ui, text, lines, line, a, b);
        let mut col = a + g.cursor_from_pos(Vec2::new(x - x0, self.row_h * 0.5)).index.0.min(b - a);
        if col == b && b < lines.line_chars(line) && b > a {
            col -= 1;
        }
        lines.line_start(line) + col
    }

    /// Show the view. `text`, `lines` and `history` are the document; `min_width`
    /// is the width to fill when lines are shorter.
    pub fn show(mut self, ui: &mut Ui, buf: &mut Buf<'_>, min_width: f32) -> Output {
        let id = self.id;
        let ctx = ui.ctx().clone();
        buf.lines.sync(buf.text);
        let char_w = ui.fonts_mut(|f| f.glyph_width(&self.font, '0'));
        let row_h = self.row_h;
        let total_rows = self.rows.total();
        let width = match self.rows.cols() {
            Some(_) => min_width,
            None => min_width.max((buf.lines.longest() as f32 + 4.0) * char_w),
        };
        let height = total_rows as f32 * row_h + 4.0;
        let (_, rect) = ui.allocate_space(Vec2::new(width, height));
        let response = ui.interact(rect, id, Sense::click_and_drag());
        let origin = rect.min + Vec2::new(0.0, 2.0);
        let mut st: ViewState = ctx.data(|d| d.get_temp(id.with("cv"))).unwrap_or_default();
        let now = ui.input(|i| i.time);
        let total = buf.lines.total_chars();
        let prev_sel = load_sel(&ctx, id, total);
        let mut sel = prev_sel;
        let mut changed = false;
        let mut moved = false;

        if response.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::Text);
        }

        // ---- Mouse
        if let Some(pos) = response.interact_pointer_pos().filter(|_| self.interactive) {
            let c = self.char_at_pos(ui, buf.text, buf.lines, origin, pos, char_w);
            let shift = ui.input(|i| i.modifiers.shift);
            if response.triple_clicked() {
                let l = buf.lines.line_of_char(c);
                sel = (buf.lines.line_start(l), buf.lines.line_start(l + 1).min(total));
            } else if response.double_clicked() {
                sel = word_at(buf.lines, buf.text, c);
            } else if response.clicked() || response.drag_started() || (ui.input(|i| i.pointer.any_pressed()) && response.is_pointer_button_down_on()) {
                sel = if shift { (sel.0, c) } else { (c, c) };
                ui.memory_mut(|m| m.request_focus(id));
            } else if response.dragged() {
                sel.1 = c;
            }
            if sel != prev_sel {
                st.desired_x = None;
                st.last_interaction = now;
                moved = true;
            }
        }
        if response.clicked() && self.interactive {
            ui.memory_mut(|m| m.request_focus(id));
        }

        // ---- Keyboard
        let focused = ui.memory(|m| m.has_focus(id));
        if focused && self.interactive {
            let filter = egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: self.keep_escape };
            ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
            let mac = ctx.os() == egui::os::OperatingSystem::Mac;
            let events = ui.input(|i| i.filtered_events(&filter));
            let page = ((ui.clip_rect().height() / row_h).floor() as isize - 1).max(1);
            let alt_down = ui.input(|i| i.modifiers.alt && !i.modifiers.ctrl);
            for ev in &events {
                let (a, b) = (sel.0.min(sel.1), sel.0.max(sel.1));
                let mut edit: Option<(usize, usize, String, EditKind)> = None;
                let mut keep_x = false;
                let before = sel;
                match ev {
                    // Alt+letter shortcuts (Alt+Z) still send the letter as text on Linux and Windows.
                    Event::Text(t) if !mac && alt_down && t.is_ascii() => {}
                    Event::Text(t) if !t.is_empty() && t != "\n" && t != "\r" => {
                        edit = Some((a, b, t.clone(), EditKind::Typing));
                    }
                    Event::Paste(t) if !t.is_empty() => {
                        buf.history.seal();
                        edit = Some((a, b, t.replace("\r\n", "\n"), EditKind::Other));
                    }
                    Event::Copy => {
                        if a < b {
                            let (x, y) = (buf.lines.char_to_byte(buf.text, a), buf.lines.char_to_byte(buf.text, b));
                            ctx.copy_text(buf.text[x..y].to_string());
                        }
                    }
                    Event::Cut => {
                        if a < b {
                            let (x, y) = (buf.lines.char_to_byte(buf.text, a), buf.lines.char_to_byte(buf.text, b));
                            ctx.copy_text(buf.text[x..y].to_string());
                            buf.history.seal();
                            edit = Some((a, b, String::new(), EditKind::Other));
                        }
                    }
                    Event::Ime(ime) => match ime {
                        ImeEvent::Preedit { text, .. } => st.preedit = (!text.is_empty()).then(|| text.clone()),
                        ImeEvent::Commit(t) => {
                            st.preedit = None;
                            if !t.is_empty() && t != "\n" && t != "\r" {
                                edit = Some((a, b, t.clone(), EditKind::Typing));
                            }
                        }
                        _ => {}
                    },
                    Event::Key { key, pressed: true, modifiers: m, .. } => {
                        let word = if mac { m.alt } else { m.ctrl };
                        let line_edge = mac && m.mac_cmd;
                        let doc_edge = if mac { m.mac_cmd } else { m.ctrl };
                        let head = sel.1;
                        let mut to: Option<usize> = None;
                        match key {
                            Key::Z if m.matches_logically(Modifiers::COMMAND) && !m.shift => {
                                if let Some(s) = buf.undo() {
                                    sel = s;
                                    changed = true;
                                }
                            }
                            Key::Z if m.matches_logically(Modifiers::COMMAND | Modifiers::SHIFT) => {
                                if let Some(s) = buf.redo() {
                                    sel = s;
                                    changed = true;
                                }
                            }
                            Key::Y if m.matches_logically(Modifiers::COMMAND) => {
                                if let Some(s) = buf.redo() {
                                    sel = s;
                                    changed = true;
                                }
                            }
                            Key::A if m.matches_logically(Modifiers::COMMAND) => sel = (0, total),
                            Key::Enter => {
                                buf.history.seal();
                                edit = Some((a, b, "\n".into(), EditKind::Typing));
                            }
                            Key::Backspace => {
                                if a < b {
                                    edit = Some((a, b, String::new(), EditKind::Delete));
                                } else if head > 0 {
                                    let from = if line_edge {
                                        let l = buf.lines.line_of_char(head);
                                        let s = buf.lines.line_start(l);
                                        if s == head { head - 1 } else { s }
                                    } else if word {
                                        word_left(buf.lines, buf.text, head)
                                    } else {
                                        head - 1
                                    };
                                    edit = Some((from, head, String::new(), EditKind::Delete));
                                }
                            }
                            Key::Delete => {
                                if a < b {
                                    edit = Some((a, b, String::new(), EditKind::Delete));
                                } else if head < buf.lines.total_chars() {
                                    let upto = if word { word_right(buf.lines, buf.text, head) } else { head + 1 };
                                    edit = Some((head, upto, String::new(), EditKind::Delete));
                                }
                            }
                            Key::ArrowLeft => {
                                to = Some(if line_edge {
                                    buf.lines.line_start(buf.lines.line_of_char(head))
                                } else if word {
                                    word_left(buf.lines, buf.text, head)
                                } else if a < b && !m.shift {
                                    a
                                } else {
                                    head.saturating_sub(1)
                                });
                            }
                            Key::ArrowRight => {
                                to = Some(if line_edge {
                                    let l = buf.lines.line_of_char(head);
                                    buf.lines.line_start(l) + buf.lines.line_chars(l)
                                } else if word {
                                    word_right(buf.lines, buf.text, head)
                                } else if a < b && !m.shift {
                                    b
                                } else {
                                    (head + 1).min(total)
                                });
                            }
                            Key::ArrowUp | Key::ArrowDown | Key::PageUp | Key::PageDown => {
                                let d = match key {
                                    Key::ArrowUp => -1,
                                    Key::ArrowDown => 1,
                                    Key::PageUp => -page,
                                    _ => page,
                                };
                                if doc_edge && matches!(key, Key::ArrowUp | Key::ArrowDown) && mac {
                                    to = Some(if d < 0 { 0 } else { buf.lines.total_chars() });
                                } else {
                                    let x = match st.desired_x {
                                        Some(x) => x,
                                        None => self.x_of(ui, buf.text, buf.lines, head, char_w).1,
                                    };
                                    st.desired_x = Some(x);
                                    keep_x = true;
                                    to = Some(self.vertical(ui, buf.text, buf.lines, head, d, x, char_w));
                                }
                            }
                            Key::Home => {
                                to = Some(if doc_edge {
                                    0
                                } else {
                                    // First press: first non-blank column; again: column 0.
                                    let l = buf.lines.line_of_char(head);
                                    let s = buf.lines.line_start(l);
                                    let indent = buf.lines.line(buf.text, l).chars().take_while(|c| c.is_whitespace()).count();
                                    if head == s + indent { s } else { s + indent }
                                });
                            }
                            Key::End => {
                                to = Some(if doc_edge {
                                    buf.lines.total_chars()
                                } else {
                                    let l = buf.lines.line_of_char(head);
                                    buf.lines.line_start(l) + buf.lines.line_chars(l)
                                });
                            }
                            _ => {}
                        }
                        if let Some(t) = to {
                            sel = if m.shift { (sel.0, t) } else { (t, t) };
                            buf.history.seal();
                        }
                    }
                    _ => {}
                }
                if let Some((x, y, s, kind)) = edit {
                    let end = buf.replace(x, y, &s, before, kind, now);
                    sel = (end, end);
                    changed = true;
                }
                if !keep_x && sel != before {
                    st.desired_x = None;
                }
            }
            if sel != prev_sel || changed {
                st.last_interaction = now;
                moved = true;
            }
        }
        let total = buf.lines.total_chars();
        sel = (sel.0.min(total), sel.1.min(total));
        if sel != prev_sel || TextEditState::load(&ctx, id).is_none() {
            store_sel(&ctx, id, sel);
        }

        // ---- Paint the rows in view
        let clip = ui.clip_rect();
        let rows = self.rows;
        let total_rows = rows.total();
        let first = (((clip.top() - origin.y) / row_h).floor().max(0.0) as usize).min(total_rows);
        let last = ((((clip.bottom() - origin.y) / row_h).ceil().max(0.0) as usize) + 1).min(total_rows);
        let last_line = rows.line_at_row(last.saturating_sub(1)).0;
        // Highlight up to the last visible line (and a screen beyond, for the minimap and
        // scrolling), a few milliseconds per frame at most.
        // While typing, only what is on screen; in quiet frames, a screen further.
        let start = std::time::Instant::now();
        let mut done = self.hl.prepare(self.hl_cache, self.syntax, self.theme, buf.text, buf.lines, last_line, Some(start + std::time::Duration::from_millis(8)));
        if done && !moved && !changed {
            let ahead = last_line + (last - first) + 64;
            done = self.hl.prepare(self.hl_cache, self.syntax, self.theme, buf.text, buf.lines, ahead, Some(start + std::time::Duration::from_millis(6)));
        }
        let idle = now - st.last_interaction > 0.5;
        self.hl.background(self.hl_cache, self.syntax, self.theme, buf.text, buf.lines, idle, &ctx);
        if !done && idle && self.hl_cache.in_background() {
            // The background thread will deliver the rest; just keep what is on screen colored.
            done = true;
        }
        if !done {
            ctx.request_repaint_after(std::time::Duration::from_millis(if moved || changed { 30 } else { 0 }));
        }
        let x_range = (clip.left() - origin.x, clip.right() - origin.x);
        let mut visible = Vec::with_capacity(last.saturating_sub(first));
        for row in first..last {
            let (line, sub) = rows.line_at_row(row);
            if line >= buf.lines.count() {
                break;
            }
            let (a, b, x0) = self.segment(buf.text, buf.lines, line, sub, x_range, char_w);
            let galley = self.layout_row(ui, buf.text, buf.lines, line, a, b);
            visible.push(VisRow { row, line, start: a, end: b, x0, galley });
        }
        let painter = ui.painter().with_clip_rect(clip);
        let (sa, sb) = (sel.0.min(sel.1), sel.0.max(sel.1));
        let sel_color = if focused { ui.visuals().selection.bg_fill } else { ui.visuals().selection.bg_fill.gamma_multiply(0.6) };
        for v in &visible {
            let y = origin.y + v.row as f32 * row_h;
            let ls = buf.lines.line_start(v.line);
            if sa < sb {
                let (ra, rb) = (ls + v.start, ls + v.end);
                if sa <= rb && sb > ra || (sa < ra && sb >= ra) {
                    let a = sa.max(ra) - ls - v.start;
                    let b = sb.min(rb) - ls - v.start;
                    let xa = v.galley.pos_from_cursor(CCursor::new(a)).min.x;
                    let mut xb = v.galley.pos_from_cursor(CCursor::new(b)).min.x;
                    // The newline at the end of a selected line shows as a little extra.
                    let line_end = ls + buf.lines.line_chars(v.line);
                    if sb > rb && rb == line_end {
                        xb += char_w * 0.5;
                    }
                    if xb > xa {
                        let r = Rect::from_min_max(Pos2::new(origin.x + v.x0 + xa, y), Pos2::new(origin.x + v.x0 + xb, y + row_h));
                        painter.rect_filled(r, 2.0, sel_color);
                    }
                }
            }
            painter.galley(Pos2::new(origin.x + v.x0, y), v.galley.clone(), self.fg);
        }

        let out = Output { response, cursor: Some((sel.0, sel.1)), origin, row_h, char_w, visible };
        let cursor_rect = out.char_rect(buf.lines, buf.text, rows, sel.1).expand2(Vec2::new(0.0, -1.0));
        if focused {
            if moved {
                ui.scroll_to_rect(cursor_rect.expand2(Vec2::new(char_w * 2.0, 0.0)), None);
            }
            if ui.input(|i| i.focused) {
                match &st.preedit {
                    Some(p) => {
                        let g = ui.painter().layout_no_wrap(p.clone(), self.font.clone(), self.fg);
                        let r = Rect::from_min_size(cursor_rect.min, Vec2::new(g.size().x, row_h));
                        painter.rect_filled(r, 2.0, ui.visuals().extreme_bg_color);
                        painter.galley(r.min, g, self.fg);
                        painter.line_segment([r.left_bottom(), r.right_bottom()], Stroke::new(1.0, self.fg));
                    }
                    None => egui::text_selection::visuals::paint_text_cursor(ui, &painter, cursor_rect, now - st.last_interaction),
                }
            }
            let to_global = ctx.layer_transform_to_global(ui.layer_id()).unwrap_or_default();
            ctx.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Normal,
                    rect: to_global * clip,
                    cursor_rect: to_global * cursor_rect,
                    should_interrupt_composition: false,
                })
            });
        }
        ctx.data_mut(|d| d.insert_temp(id.with("cv"), st));
        if changed {
            let mut r = out.response.clone();
            r.mark_changed();
            return Output { response: r, ..out };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(lines: &Lines, text: &str) {
        let fresh = Lines::new(text);
        assert_eq!(lines.starts, fresh.starts, "byte starts for {text:?}");
        assert_eq!(lines.chars, fresh.chars, "char starts for {text:?}");
        assert_eq!(lines.total_chars, fresh.total_chars);
    }

    #[test]
    fn index_patches_match_rebuilds() {
        let mut text = String::from("fn main() {\n    let é = 1;\n}\n");
        let mut lines = Lines::new(&text);
        let mut hist = History::default();
        let edits: &[(usize, usize, &str)] = &[(0, 0, "// hi\n"), (10, 20, ""), (3, 3, "a\nb\nc"), (0, 4, "ü"), (5, 9, "x\n"), (0, 0, "")];
        for &(a, b, s) in edits {
            let n = lines.total_chars();
            let mut buf = Buf { text: &mut text, lines: &mut lines, history: &mut hist };
            buf.replace(a.min(n), b.min(n), s, (0, 0), EditKind::Other, 0.0);
            check(&lines, &text);
        }
    }

    #[test]
    fn undo_and_redo_restore_text() {
        let orig = "alpha\nbeta\ngamma\n".to_string();
        let mut text = orig.clone();
        let mut lines = Lines::new(&text);
        let mut hist = History::default();
        let mut buf = Buf { text: &mut text, lines: &mut lines, history: &mut hist };
        // Typing in one run is one undo step.
        let mut at = 5;
        for (i, ch) in ["!", "!", "?"].iter().enumerate() {
            at = buf.replace(at, at, ch, (at, at), EditKind::Typing, i as f64 * 0.1);
        }
        assert_eq!(buf.text.as_str(), "alpha!!?\nbeta\ngamma\n");
        buf.set("alpha!!?\nBETA\ngamma\n".into());
        assert_eq!(buf.undo(), Some((9, 13)));
        assert_eq!(buf.text.as_str(), "alpha!!?\nbeta\ngamma\n");
        assert_eq!(buf.undo(), Some((5, 5)));
        assert_eq!(buf.text.as_str(), orig);
        assert_eq!(buf.redo(), Some((8, 8)));
        assert_eq!(buf.redo(), Some((9, 13)));
        assert_eq!(buf.text.as_str(), "alpha!!?\nBETA\ngamma\n");
        check(buf.lines, buf.text);
    }

    #[test]
    fn backspaces_merge() {
        let mut text = "hello world".to_string();
        let mut lines = Lines::new(&text);
        let mut hist = History::default();
        let mut buf = Buf { text: &mut text, lines: &mut lines, history: &mut hist };
        for (i, c) in (6..11).rev().enumerate() {
            buf.replace(c, c + 1, "", (c + 1, c + 1), EditKind::Delete, i as f64 * 0.1);
        }
        assert_eq!(buf.text.as_str(), "hello ");
        buf.undo();
        assert_eq!(buf.text.as_str(), "hello world");
    }

    #[test]
    fn wrapping_prefers_spaces() {
        assert_eq!(wrap_breaks("aaaa bbbb cccc", 10), vec![10]);
        assert_eq!(wrap_breaks("aaaaaaaaaaaaaaaaaaaa", 8), vec![8, 16]);
        assert_eq!(wrap_rows("short", 80), 1);
        let text = "one two three four five six\nx\n";
        let lines = Lines::new(text);
        let rows = RowMap::wrapped(text, &lines, &[], 10);
        assert_eq!(rows.total(), 3 + 1 + 1);
        assert_eq!(rows.line_at_row(3), (1, 0));
        assert_eq!(rows.line_at_row(2), (0, 2));
        // Folding line 1 away.
        let rows = RowMap::wrapped(text, &lines, &[(1, 1)], 10);
        assert_eq!(rows.total(), 4);
        assert_eq!(rows.line_at_row(3), (2, 0));
    }

    #[test]
    fn plain_rows_skip_folds() {
        let rows = RowMap::plain(&[(2, 4)], 10);
        assert_eq!(rows.total(), 7);
        assert_eq!(rows.line_at_row(2), (5, 0));
        assert_eq!(rows.row_of_line(5), 2);
        assert_eq!(rows.row_of_line(3), 1);
    }

    #[test]
    fn edit_log_reports_first_changed_line() {
        let mut text = "a\nb\nc\nd\n".to_string();
        let mut lines = Lines::new(&text);
        let mut hist = History::default();
        let r0 = lines.rev();
        assert_eq!(lines.first_changed_since(r0), Some(usize::MAX));
        let mut buf = Buf { text: &mut text, lines: &mut lines, history: &mut hist };
        buf.replace(6, 6, "x", (6, 6), EditKind::Typing, 0.0);
        buf.replace(2, 2, "y", (2, 2), EditKind::Typing, 5.0);
        assert_eq!(lines.first_changed_since(r0), Some(1));
        assert_eq!(lines.first_changed_since(0), None);
    }

    #[test]
    fn char_byte_conversions() {
        let text = "héllo\nwörld\n";
        let lines = Lines::new(text);
        assert_eq!(lines.count(), 3);
        assert_eq!(lines.char_to_byte(text, 7), 8);
        assert_eq!(lines.byte_to_char(text, 8), 7);
        assert_eq!(lines.line_col(8), (1, 2));
        assert_eq!(lines.line(text, 1), "wörld");
        assert_eq!(lines.line_chars(2), 0);
    }
}
