//! Multiple cursors: the pure text side.
//!
//! The editor keeps its primary cursor in egui's `TextEdit`; when more cursors exist the
//! editor routes typing, deleting and caret movement through these functions instead, so
//! every cursor gets the same edit. All positions are *char* indices, like egui's cursor.

/// One cursor: a selection from `anchor` to `head` (equal when nothing is selected).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Sel {
    pub anchor: usize,
    pub head: usize,
}

impl Sel {
    pub fn new(anchor: usize, head: usize) -> Self {
        Sel { anchor, head }
    }
    pub fn caret(at: usize) -> Self {
        Sel { anchor: at, head: at }
    }
    pub fn start(&self) -> usize {
        self.anchor.min(self.head)
    }
    pub fn end(&self) -> usize {
        self.anchor.max(self.head)
    }
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// All cursors of one editor view, in the order they were added. The last one is the
/// primary cursor (the one egui's TextEdit draws and the view follows).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cursors {
    pub sels: Vec<Sel>,
    /// Set when "select next occurrence" started from a bare caret: matches must then be whole words.
    pub whole_word: bool,
}

impl Cursors {
    pub fn new(sels: Vec<Sel>) -> Self {
        let mut c = Cursors { sels, whole_word: false };
        c.normalize();
        c
    }
    pub fn one(sel: Sel) -> Self {
        Cursors { sels: vec![sel], whole_word: false }
    }
    pub fn primary(&self) -> Sel {
        self.sels.last().copied().unwrap_or_default()
    }
    pub fn len(&self) -> usize {
        self.sels.len()
    }
    /// Indices of `sels` in document order.
    fn order(&self) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.sels.len()).collect();
        idx.sort_by_key(|&i| (self.sels[i].start(), self.sels[i].end()));
        idx
    }
    /// Clamp to the text and merge cursors that overlap or sit on the same spot.
    /// The merged cursor takes the place of the most recently added one.
    pub fn clamp(&mut self, len: usize) {
        for s in &mut self.sels {
            s.anchor = s.anchor.min(len);
            s.head = s.head.min(len);
        }
        self.normalize();
    }
    pub fn normalize(&mut self) {
        if self.sels.len() < 2 {
            return;
        }
        let order = self.order();
        // Groups of overlapping cursors: (union start, union end, newest index, head at end?)
        let mut groups: Vec<(usize, usize, usize, bool)> = Vec::new();
        for i in order {
            let s = self.sels[i];
            let forward = s.head >= s.anchor;
            if let Some(g) = groups.last_mut() {
                let overlaps = s.start() < g.1
                    || s.start() == g.0
                    || (s.start() == g.1 && (s.is_empty() || g.0 == g.1));
                if overlaps {
                    g.1 = g.1.max(s.end());
                    if i > g.2 {
                        g.2 = i;
                        g.3 = forward;
                    }
                    continue;
                }
            }
            groups.push((s.start(), s.end(), i, forward));
        }
        groups.sort_by_key(|g| g.2);
        self.sels = groups
            .into_iter()
            .map(|(a, b, _, fwd)| if fwd { Sel::new(a, b) } else { Sel::new(b, a) })
            .collect();
    }
}

/// Line starts of a text, for line/column math in char indices.
pub struct Lines {
    starts: Vec<usize>,
    len: usize,
}

impl Lines {
    pub fn new(chars: &[char]) -> Self {
        let mut starts = vec![0];
        for (i, c) in chars.iter().enumerate() {
            if *c == '\n' {
                starts.push(i + 1);
            }
        }
        Lines { starts, len: chars.len() }
    }
    pub fn count(&self) -> usize {
        self.starts.len()
    }
    /// 0-based line holding a char index.
    pub fn line_of(&self, pos: usize) -> usize {
        match self.starts.binary_search(&pos) {
            Ok(l) => l,
            Err(l) => l - 1,
        }
    }
    pub fn start(&self, line: usize) -> usize {
        self.starts[line.min(self.starts.len() - 1)]
    }
    /// End of a line, before its newline.
    pub fn end(&self, line: usize) -> usize {
        if line + 1 < self.starts.len() {
            self.starts[line + 1] - 1
        } else {
            self.len
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if is_word(c) {
        1
    } else {
        2
    }
}

fn word_left(chars: &[char], mut p: usize) -> usize {
    while p > 0 && chars[p - 1].is_whitespace() && chars[p - 1] != '\n' {
        p -= 1;
    }
    if p > 0 && chars[p - 1] == '\n' {
        return p - 1;
    }
    if p == 0 {
        return 0;
    }
    let k = class(chars[p - 1]);
    while p > 0 && class(chars[p - 1]) == k && chars[p - 1] != '\n' {
        p -= 1;
    }
    p
}

fn word_right(chars: &[char], mut p: usize) -> usize {
    let n = chars.len();
    while p < n && chars[p].is_whitespace() && chars[p] != '\n' {
        p += 1;
    }
    if p < n && chars[p] == '\n' {
        return p + 1;
    }
    if p == n {
        return n;
    }
    let k = class(chars[p]);
    while p < n && class(chars[p]) == k && chars[p] != '\n' {
        p += 1;
    }
    p
}

/// The word touching a char index, if any.
fn word_at(chars: &[char], p: usize) -> Option<(usize, usize)> {
    let right = p < chars.len() && is_word(chars[p]);
    let left = p > 0 && is_word(chars[p - 1]);
    if !right && !left {
        return None;
    }
    let mut a = p;
    while a > 0 && is_word(chars[a - 1]) {
        a -= 1;
    }
    let mut b = p;
    while b < chars.len() && is_word(chars[b]) {
        b += 1;
    }
    Some((a, b))
}

/// Replace char ranges (sorted, not overlapping) and return the new text plus where each
/// replacement starts in it.
fn apply(text: &str, edits: &[(usize, usize, String)]) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len() + edits.iter().map(|e| e.2.len()).sum::<usize>());
    let mut starts = Vec::with_capacity(edits.len());
    let mut it = text.char_indices().map(|(b, _)| b).chain(std::iter::once(text.len()));
    let (mut ci, mut bi) = (0usize, it.next().unwrap_or(0));
    let mut to_byte = |c: usize| -> usize {
        while ci < c {
            bi = it.next().unwrap_or(text.len());
            ci += 1;
        }
        bi
    };
    let mut copied = 0usize; // byte position copied up to
    let mut new_chars = 0usize; // chars in `out`
    let mut last_char = 0usize; // char position copied up to
    for (s, e, ins) in edits {
        let sb = to_byte(*s);
        new_chars += s - last_char;
        out.push_str(&text[copied..sb]);
        starts.push(new_chars);
        out.push_str(ins);
        new_chars += ins.chars().count();
        copied = to_byte(*e);
        last_char = *e;
    }
    out.push_str(&text[copied..]);
    (out, starts)
}

/// Run one replacement per cursor. `f` gets each selection in document order and returns
/// the char range to replace and its new text; each cursor ends up as a caret after it.
fn edit_each(text: &str, cur: &Cursors, mut f: impl FnMut(usize, Sel) -> (usize, usize, String)) -> (String, Cursors) {
    let order = cur.order();
    let mut edits = Vec::with_capacity(order.len());
    let mut prev_end = 0;
    for (k, &i) in order.iter().enumerate() {
        let (mut s, mut e, ins) = f(k, cur.sels[i]);
        s = s.max(prev_end);
        e = e.max(s);
        prev_end = e;
        edits.push((s, e, ins));
    }
    let (out, starts) = apply(text, &edits);
    let mut sels = cur.sels.clone();
    for (k, &i) in order.iter().enumerate() {
        let c = starts[k] + edits[k].2.chars().count();
        sels[i] = Sel::caret(c);
    }
    let mut c = Cursors { sels, whole_word: false };
    c.normalize();
    (out, c)
}

/// Type (or paste) the same text at every cursor, replacing selections.
pub fn insert(text: &str, cur: &Cursors, s: &str) -> (String, Cursors) {
    edit_each(text, cur, |_, sel| (sel.start(), sel.end(), s.to_string()))
}

/// Paste: when the clipboard has one line per cursor, each cursor gets its own line.
pub fn paste(text: &str, cur: &Cursors, clip: &str) -> (String, Cursors) {
    let clip = clip.replace("\r\n", "\n");
    let body = clip.strip_suffix('\n').unwrap_or(&clip);
    let lines: Vec<&str> = body.split('\n').collect();
    if cur.len() > 1 && lines.len() == cur.len() {
        edit_each(text, cur, |k, sel| (sel.start(), sel.end(), lines[k].to_string()))
    } else {
        insert(text, cur, &clip)
    }
}

/// Enter at every cursor, keeping each line's indentation (one level more after an opener).
pub fn newline(text: &str, cur: &Cursors, unit: &str) -> (String, Cursors) {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    edit_each(text, cur, |_, sel| {
        let ls = lines.start(lines.line_of(sel.start()));
        let mut ind: String = chars[ls..sel.start()].iter().take_while(|c| **c == ' ' || **c == '\t').collect();
        let before: String = chars[ls..sel.start()].iter().collect();
        let t = before.trim_end();
        if t.ends_with(['{', '(', '[', ':']) || t.ends_with("=>") {
            ind.push_str(unit);
        }
        (sel.start(), sel.end(), format!("\n{ind}"))
    })
}

/// How far a delete reaches from a caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Char,
    Word,
    Line,
}

/// Backspace (`forward == false`) or Delete at every cursor.
pub fn delete(text: &str, cur: &Cursors, forward: bool, reach: Reach) -> (String, Cursors) {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let n = chars.len();
    edit_each(text, cur, |_, sel| {
        if !sel.is_empty() {
            return (sel.start(), sel.end(), String::new());
        }
        let p = sel.head;
        let (a, b) = if forward {
            let e = match reach {
                Reach::Char => (p + 1).min(n),
                Reach::Word => word_right(&chars, p),
                Reach::Line => {
                    let le = lines.end(lines.line_of(p));
                    if le == p { (p + 1).min(n) } else { le }
                }
            };
            (p, e)
        } else {
            let s = match reach {
                Reach::Char => p.saturating_sub(1),
                Reach::Word => word_left(&chars, p),
                Reach::Line => {
                    let ls = lines.start(lines.line_of(p));
                    if ls == p { p.saturating_sub(1) } else { ls }
                }
            };
            (s, p)
        };
        (a, b, String::new())
    })
}

/// Tab at every cursor: a caret gets spaces to the next tab stop, a selection indents its lines.
pub fn indent(text: &str, cur: &Cursors, unit: &str) -> (String, Cursors) {
    if cur.sels.iter().any(|s| !s.is_empty()) {
        return shift_lines(text, cur, unit, true);
    }
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    edit_each(text, cur, |_, sel| {
        let p = sel.head;
        let ins = if unit == "\t" {
            "\t".to_string()
        } else {
            let col = p - lines.start(lines.line_of(p));
            " ".repeat(unit.len() - col % unit.len())
        };
        (p, p, ins)
    })
}

/// Shift+Tab at every cursor: outdent the lines the cursors touch.
pub fn outdent(text: &str, cur: &Cursors, unit: &str) -> (String, Cursors) {
    shift_lines(text, cur, unit, false)
}

fn shift_lines(text: &str, cur: &Cursors, unit: &str, add: bool) -> (String, Cursors) {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let mut touched = std::collections::BTreeSet::new();
    for s in &cur.sels {
        let a = lines.line_of(s.start());
        let mut b = lines.line_of(s.end());
        // A selection ending at column 0 doesn't take that line along.
        if b > a && lines.start(b) == s.end() {
            b -= 1;
        }
        touched.extend(a..=b);
    }
    let width = unit.chars().count().max(1);
    // (start, end, inserted len) per line, in order.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for l in touched {
        let ls = lines.start(l);
        let le = lines.end(l);
        if add {
            if le > ls {
                edits.push((ls, ls, unit.to_string()));
            }
        } else {
            let mut k = 0;
            while ls + k < le && k < width && (chars[ls + k] == ' ' || chars[ls + k] == '\t') {
                k += 1;
                if chars[ls + k - 1] == '\t' {
                    break;
                }
            }
            if k > 0 {
                edits.push((ls, ls + k, String::new()));
            }
        }
    }
    if edits.is_empty() {
        return (text.to_string(), cur.clone());
    }
    let (out, _) = apply(text, &edits);
    // `after`: a position right where indentation is inserted moves with the text.
    let map = |p: usize, after: bool| -> usize {
        let mut q = p as isize;
        for (s, e, ins) in &edits {
            let n = ins.chars().count() as isize;
            if p >= *e && (s != e || p > *s || after) {
                q += n - (*e - *s) as isize;
            } else if p > *s {
                q -= (p - *s) as isize; // inside removed indentation
            }
        }
        q.max(0) as usize
    };
    // A selection that starts at column 0 keeps starting there, so whole lines stay selected.
    let sels = cur
        .sels
        .iter()
        .map(|s| {
            let bias = |p: usize| s.is_empty() || p != s.start();
            Sel::new(map(s.anchor, bias(s.anchor)), map(s.head, bias(s.head)))
        })
        .collect();
    (out, Cursors { sels, whole_word: cur.whole_word })
}

/// Caret movements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    Up,
    Down,
    /// First non-blank character, or column 0 when already there.
    Home,
    End,
    DocStart,
    DocEnd,
}

/// Move every cursor; with `extend` the selections grow instead of collapsing.
pub fn move_all(text: &str, cur: &Cursors, m: Motion, extend: bool) -> Cursors {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let n = chars.len();
    let sels = cur
        .sels
        .iter()
        .map(|s| {
            // Left/Right on a selection without Shift just collapse it.
            if !extend && !s.is_empty() {
                match m {
                    Motion::Left => return Sel::caret(s.start()),
                    Motion::Right => return Sel::caret(s.end()),
                    _ => {}
                }
            }
            let p = s.head;
            let line = lines.line_of(p);
            let col = p - lines.start(line);
            let to = match m {
                Motion::Left => p.saturating_sub(1),
                Motion::Right => (p + 1).min(n),
                Motion::WordLeft => word_left(&chars, p),
                Motion::WordRight => word_right(&chars, p),
                Motion::Up if line == 0 => 0,
                Motion::Up => (lines.start(line - 1) + col).min(lines.end(line - 1)),
                Motion::Down if line + 1 >= lines.count() => n,
                Motion::Down => (lines.start(line + 1) + col).min(lines.end(line + 1)),
                Motion::Home => {
                    let ls = lines.start(line);
                    let le = lines.end(line);
                    let mut first = ls;
                    while first < le && (chars[first] == ' ' || chars[first] == '\t') {
                        first += 1;
                    }
                    if p == first { ls } else { first }
                }
                Motion::End => lines.end(line),
                Motion::DocStart => 0,
                Motion::DocEnd => n,
            };
            if extend { Sel::new(s.anchor, to) } else { Sel::caret(to) }
        })
        .collect();
    let mut c = Cursors { sels, whole_word: cur.whole_word };
    c.normalize();
    c
}

/// The selected texts joined by newlines (whole lines when nothing is selected), for Copy.
pub fn copy(text: &str, cur: &Cursors) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let all_empty = cur.sels.iter().all(|s| s.is_empty());
    let mut parts = Vec::new();
    let mut last_line = None;
    for i in cur.order() {
        let s = cur.sels[i];
        if all_empty {
            let l = lines.line_of(s.head);
            if last_line == Some(l) {
                continue;
            }
            last_line = Some(l);
            parts.push(chars[lines.start(l)..lines.end(l)].iter().collect::<String>());
        } else {
            parts.push(chars[s.start()..s.end()].iter().collect::<String>());
        }
    }
    let mut out = parts.join("\n");
    if all_empty {
        out.push('\n');
    }
    out
}

/// Cut: delete the selections (whole lines when nothing is selected). Returns the clipboard text too.
pub fn cut(text: &str, cur: &Cursors) -> (String, Cursors, String) {
    let clip = copy(text, cur);
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let n = chars.len();
    let all_empty = cur.sels.iter().all(|s| s.is_empty());
    let (out, c) = edit_each(text, cur, |_, s| {
        if all_empty {
            let l = lines.line_of(s.head);
            (lines.start(l), (lines.end(l) + 1).min(n), String::new())
        } else {
            (s.start(), s.end(), String::new())
        }
    });
    (out, c, clip)
}

fn matches_at(chars: &[char], at: usize, needle: &[char], whole_word: bool) -> bool {
    if at + needle.len() > chars.len() || chars[at..at + needle.len()] != *needle {
        return false;
    }
    !whole_word
        || ((at == 0 || !is_word(chars[at - 1])) && (at + needle.len() == chars.len() || !is_word(chars[at + needle.len()])))
}

/// Cmd+D. With a bare caret, select the word under each caret. Otherwise add the next
/// occurrence of the primary selection after it (wrapping around) as the new primary.
/// Returns None when there is nothing (more) to select.
pub fn select_next(text: &str, cur: &Cursors) -> Option<Cursors> {
    let chars: Vec<char> = text.chars().collect();
    let p = cur.primary();
    if p.is_empty() {
        let mut any = false;
        let sels = cur
            .sels
            .iter()
            .map(|s| match (s.is_empty(), word_at(&chars, s.head)) {
                (true, Some((a, b))) => {
                    any = true;
                    Sel::new(a, b)
                }
                _ => *s,
            })
            .collect();
        if !any {
            return None;
        }
        let mut c = Cursors { sels, whole_word: true };
        c.normalize();
        return Some(c);
    }
    let needle = &chars[p.start()..p.end()];
    let n = chars.len();
    let taken = |a: usize| cur.sels.iter().any(|s| s.start() < a + needle.len() && a < s.end().max(s.start() + 1));
    for k in 0..n {
        let at = (p.end() + k) % n;
        if matches_at(&chars, at, needle, cur.whole_word) && !taken(at) {
            let mut c = cur.clone();
            c.sels.push(Sel::new(at, at + needle.len()));
            return Some(c);
        }
    }
    None
}

/// Cmd+Shift+L: a cursor on every occurrence of the primary selection (or the word under the caret).
pub fn select_all(text: &str, cur: &Cursors) -> Option<Cursors> {
    let chars: Vec<char> = text.chars().collect();
    let mut p = cur.primary();
    let mut whole_word = cur.whole_word;
    if p.is_empty() {
        let (a, b) = word_at(&chars, p.head)?;
        p = Sel::new(a, b);
        whole_word = true;
    }
    let needle = &chars[p.start()..p.end()];
    let mut sels = Vec::new();
    let mut at = 0;
    while at + needle.len() <= chars.len() {
        if matches_at(&chars, at, needle, whole_word) {
            if at != p.start() {
                sels.push(Sel::new(at, at + needle.len()));
            }
            at += needle.len();
        } else {
            at += 1;
        }
    }
    sels.push(Sel::new(p.start(), p.end()));
    let mut c = Cursors { sels, whole_word };
    c.normalize();
    Some(c)
}

/// Cmd+Alt+Up/Down: a new caret one line above the topmost (or below the bottommost) cursor.
pub fn add_vertical(text: &str, cur: &Cursors, up: bool) -> Cursors {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let edge = if up { cur.sels.iter().min_by_key(|s| s.head) } else { cur.sels.iter().max_by_key(|s| s.head) };
    let Some(edge) = edge.copied() else { return cur.clone() };
    let line = lines.line_of(edge.head);
    let col = edge.head - lines.start(line);
    let target = if up { line.checked_sub(1) } else { Some(line + 1).filter(|l| *l < lines.count()) };
    let Some(t) = target else { return cur.clone() };
    let mut c = cur.clone();
    c.sels.push(Sel::caret((lines.start(t) + col).min(lines.end(t))));
    c.normalize();
    c
}

/// Shift+Alt+I: a caret at the end of every line each selection covers.
pub fn line_ends(text: &str, cur: &Cursors) -> Cursors {
    let chars: Vec<char> = text.chars().collect();
    let lines = Lines::new(&chars);
    let mut sels = Vec::new();
    for s in &cur.sels {
        let a = lines.line_of(s.start());
        let b = lines.line_of(s.end());
        for l in a..=b {
            sels.push(Sel::caret(lines.end(l)));
        }
    }
    Cursors::new(sels)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carets(v: &[usize]) -> Cursors {
        Cursors::new(v.iter().map(|&p| Sel::caret(p)).collect())
    }
    fn heads(c: &Cursors) -> Vec<usize> {
        let mut v: Vec<usize> = c.sels.iter().map(|s| s.head).collect();
        v.sort();
        v
    }

    #[test]
    fn typing_at_every_cursor() {
        let (t, c) = insert("ab\ncd\nef", &carets(&[0, 3, 6]), "x");
        assert_eq!(t, "xab\nxcd\nxef");
        assert_eq!(heads(&c), vec![1, 5, 9]);
        // Multibyte text keeps char positions right.
        let (t, c) = insert("é\né", &carets(&[1, 3]), "ü");
        assert_eq!(t, "éü\néü");
        assert_eq!(heads(&c), vec![2, 5]);
    }

    #[test]
    fn replaces_selections() {
        let c = Cursors::new(vec![Sel::new(0, 3), Sel::new(8, 11)]);
        let (t, c) = insert("foo bar foo", &c, "baz");
        assert_eq!(t, "baz bar baz");
        assert_eq!(heads(&c), vec![3, 11]);
    }

    #[test]
    fn backspace_and_delete() {
        let (t, c) = delete("abc\nabc", &carets(&[3, 7]), false, Reach::Char);
        assert_eq!(t, "ab\nab");
        assert_eq!(heads(&c), vec![2, 5]);
        let (t, _) = delete("abc\nabc", &carets(&[0, 4]), true, Reach::Char);
        assert_eq!(t, "bc\nbc");
        let (t, _) = delete("let foo = 1;\nlet bar = 2;", &carets(&[7, 20]), false, Reach::Word);
        assert_eq!(t, "let  = 1;\nlet  = 2;");
        // Adjacent carets don't delete the same char twice.
        let (t, c) = delete("abcd", &carets(&[2, 3]), false, Reach::Char);
        assert_eq!(t, "ad");
        assert_eq!(heads(&c), vec![1]);
    }

    #[test]
    fn newline_keeps_indent() {
        let (t, c) = newline("    a {\n  b", &carets(&[7, 11]), "    ");
        assert_eq!(t, "    a {\n        \n  b\n  ");
        assert_eq!(heads(&c), vec![16, 23]);
    }

    #[test]
    fn merging_keeps_newest_last() {
        let c = Cursors::new(vec![Sel::caret(5), Sel::caret(1), Sel::caret(5)]);
        assert_eq!(c.sels, vec![Sel::caret(1), Sel::caret(5)]);
        let c = Cursors::new(vec![Sel::new(0, 4), Sel::new(2, 6)]);
        assert_eq!(c.sels, vec![Sel::new(0, 6)]);
        // Touching selections stay apart.
        let c = Cursors::new(vec![Sel::new(0, 3), Sel::new(3, 6)]);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn movement() {
        let t = "abc\nde\nfghij";
        let c = carets(&[2, 5]);
        assert_eq!(heads(&move_all(t, &c, Motion::Down, false)), vec![6, 8]);
        assert_eq!(heads(&move_all(t, &c, Motion::End, false)), vec![3, 6]);
        assert_eq!(heads(&move_all(t, &c, Motion::Up, false)), vec![0, 1]);
        let ext = move_all(t, &c, Motion::Right, true);
        assert!(ext.sels.contains(&Sel::new(2, 3)) && ext.sels.contains(&Sel::new(5, 6)));
        // Left on a selection collapses to its start.
        assert_eq!(heads(&move_all(t, &ext, Motion::Left, false)), vec![2, 5]);
        let h = move_all("  ab\n  cd", &carets(&[4, 9]), Motion::Home, false);
        assert_eq!(heads(&h), vec![2, 7]);
        assert_eq!(heads(&move_all("  ab\n  cd", &h, Motion::Home, false)), vec![0, 5]);
    }

    #[test]
    fn select_next_occurrence() {
        let t = "foo bar foobar foo";
        // First press selects the word under the caret.
        let c = select_next(t, &carets(&[1])).unwrap();
        assert_eq!(c.sels, vec![Sel::new(0, 3)]);
        assert!(c.whole_word);
        // Next press skips "foobar" (whole words only) and finds the last "foo".
        let c = select_next(t, &c).unwrap();
        assert_eq!(c.primary(), Sel::new(15, 18));
        // Nothing left.
        assert!(select_next(t, &c).is_none());
        // A selection made by hand matches inside words too, and wraps around.
        let c = select_next(t, &Cursors::one(Sel::new(15, 18))).unwrap();
        assert_eq!(c.primary(), Sel::new(0, 3));
        let c = select_next(t, &c).unwrap();
        assert_eq!(c.primary(), Sel::new(8, 11));
    }

    #[test]
    fn select_every_occurrence() {
        let c = select_all("a.x = x + xx", &carets(&[2])).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c.primary(), Sel::new(2, 3));
    }

    #[test]
    fn copy_and_paste_per_cursor() {
        let t = "one two\nthree four";
        let c = Cursors::new(vec![Sel::new(0, 3), Sel::new(8, 13)]);
        assert_eq!(copy(t, &c), "one\nthree");
        let (t2, _) = paste("a\nb", &carets(&[1, 3]), "X\nY");
        assert_eq!(t2, "aX\nbY");
        let (t3, _) = paste("a\nb", &carets(&[1, 3]), "Z");
        assert_eq!(t3, "aZ\nbZ");
        let (t4, _, clip) = cut("ab\ncd\nef", &carets(&[0, 7]));
        assert_eq!(t4, "cd\n");
        assert_eq!(clip, "ab\nef\n");
    }

    #[test]
    fn tab_and_shift_tab() {
        let (t, c) = indent("ab\ncd", &carets(&[1, 4]), "    ");
        assert_eq!(t, "a   b\nc   d");
        assert_eq!(heads(&c), vec![4, 10]);
        let sel = Cursors::new(vec![Sel::new(0, 4)]);
        let (t, c) = indent("ab\ncd", &sel, "  ");
        assert_eq!(t, "  ab\n  cd");
        assert_eq!(c.sels, vec![Sel::new(0, 8)]);
        let (t, c) = outdent("    ab\n  cd", &carets(&[6, 11]), "    ");
        assert_eq!(t, "ab\ncd");
        assert_eq!(heads(&c), vec![2, 5]);
    }

    #[test]
    fn cursors_above_and_below() {
        let t = "abcdef\nab\nabcdef";
        let c = add_vertical(t, &carets(&[4]), false);
        assert_eq!(c.primary(), Sel::caret(9));
        let c = add_vertical(t, &c, false);
        assert_eq!(c.primary(), Sel::caret(12));
        assert_eq!(c.len(), 3);
        assert_eq!(add_vertical(t, &carets(&[4]), true).len(), 1);
    }

    #[test]
    fn carets_at_line_ends() {
        let c = line_ends("ab\ncde\nf", &Cursors::one(Sel::new(1, 8)));
        assert_eq!(heads(&c), vec![2, 6, 8]);
    }
}
