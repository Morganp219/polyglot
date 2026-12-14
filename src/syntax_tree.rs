//! Tree-sitter powered structure: code folding ranges and expand/shrink selection.
//!
//! Highlighting stays on syntect. Tree-sitter is only used to understand the
//! structure of a file. Grammars are compiled in, but a parser is only created
//! when a file of that language is folded or selected, and trees are not kept
//! around (only the fold ranges are), so memory stays low. Languages without a
//! grammar fall back to indentation based folding and a word/line/block
//! selection ladder.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};

use tree_sitter::{Language, Node, Parser, Tree};

use crate::edit_ops::{byte_to_char, char_to_byte};
use crate::outline::{self, Symbol};

/// Files bigger than this are folded by indentation only. A Tree-sitter parse
/// peaks at roughly 60 bytes of memory per byte of source, which the allocator
/// tends to keep afterwards, so multi-megabyte files skip it.
const MAX_PARSE_BYTES: usize = 1_000_000;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Lang {
    Rust, Python, JavaScript, TypeScript, Tsx, Go, C, Cpp, Java, Json, CSharp, Ruby,
    Bash, Html, Css, Swift, Php, Lua, Yaml, Toml, Scala, Kotlin, Zig,
}

impl Lang {
    /// Pick a grammar from the file extension, then from the syntect language name.
    pub fn detect(path: Option<&std::path::Path>, syntax: &str) -> Option<Lang> {
        use Lang::*;
        if let Some(ext) = path.and_then(|p| p.extension()).and_then(|e| e.to_str()) {
            let l = match ext.to_ascii_lowercase().as_str() {
                "rs" => Some(Rust),
                "py" | "pyw" | "pyi" => Some(Python),
                "js" | "mjs" | "cjs" | "jsx" => Some(JavaScript),
                "ts" | "mts" | "cts" => Some(TypeScript),
                "tsx" => Some(Tsx),
                "go" => Some(Go),
                "c" | "h" => Some(C),
                "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "ino" => Some(Cpp),
                "java" => Some(Java),
                "json" | "jsonc" => Some(Json),
                "cs" => Some(CSharp),
                "rb" | "rake" | "gemspec" => Some(Ruby),
                "sh" | "bash" | "zsh" => Some(Bash),
                "html" | "htm" | "xhtml" => Some(Html),
                "css" => Some(Css),
                "swift" => Some(Swift),
                "php" => Some(Php),
                "lua" => Some(Lua),
                "yml" | "yaml" => Some(Yaml),
                "toml" => Some(Toml),
                "scala" | "sc" | "sbt" => Some(Scala),
                "kt" | "kts" => Some(Kotlin),
                "zig" => Some(Zig),
                _ => None,
            };
            if l.is_some() {
                return l;
            }
        }
        let s = syntax.to_ascii_lowercase();
        Some(match s.as_str() {
            "rust" => Rust,
            "python" => Python,
            "javascript" | "javascript (babel)" | "javascriptreact" | "jsx" => JavaScript,
            "typescript" => TypeScript,
            "typescriptreact" | "tsx" => Tsx,
            "go" => Go,
            "c" => C,
            "c++" => Cpp,
            "java" => Java,
            "json" => Json,
            "c#" => CSharp,
            "ruby" => Ruby,
            "html" => Html,
            "css" => Css,
            "swift" => Swift,
            "php" => Php,
            "lua" => Lua,
            "yaml" => Yaml,
            "toml" => Toml,
            "scala" => Scala,
            "kotlin" => Kotlin,
            "zig" => Zig,
            _ if s.contains("bash") || s.contains("shell") => Bash,
            _ => return None,
        })
    }

    fn language(self) -> Language {
        use Lang::*;
        match self {
            Rust => tree_sitter_rust::LANGUAGE.into(),
            Python => tree_sitter_python::LANGUAGE.into(),
            JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Go => tree_sitter_go::LANGUAGE.into(),
            C => tree_sitter_c::LANGUAGE.into(),
            Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Java => tree_sitter_java::LANGUAGE.into(),
            Json => tree_sitter_json::LANGUAGE.into(),
            CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Bash => tree_sitter_bash::LANGUAGE.into(),
            Html => tree_sitter_html::LANGUAGE.into(),
            Css => tree_sitter_css::LANGUAGE.into(),
            Swift => tree_sitter_swift::LANGUAGE.into(),
            Php => tree_sitter_php::LANGUAGE_PHP.into(),
            Lua => tree_sitter_lua::LANGUAGE.into(),
            Yaml => tree_sitter_yaml::LANGUAGE.into(),
            Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Scala => tree_sitter_scala::LANGUAGE.into(),
            Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
            Zig => tree_sitter_zig::LANGUAGE.into(),
        }
    }
}

thread_local! {
    /// One parser per language per thread, created the first time it's needed.
    static PARSERS: RefCell<HashMap<Lang, Parser>> = RefCell::new(HashMap::new());
}

pub fn parse(lang: Lang, text: &str) -> Option<Tree> {
    if text.len() > MAX_PARSE_BYTES {
        return None;
    }
    PARSERS.with(|p| {
        let mut map = p.borrow_mut();
        let parser = match map.entry(lang) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let mut parser = Parser::new();
                parser.set_language(&lang.language()).ok()?;
                e.insert(parser)
            }
        };
        parser.parse(text, None)
    })
}

// ------------------------------------------------------------------ folding

/// A foldable region: `start` is the header line that stays visible, lines
/// `start + 1 ..= end` are hidden when folded. 0-based line numbers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FoldRange {
    pub start: usize,
    pub end: usize,
}

/// Fold ranges from the syntax tree when there is a grammar, else by indentation.
#[allow(dead_code)]
pub fn fold_ranges(lang: Option<Lang>, text: &str, tab_size: usize) -> Vec<FoldRange> {
    fold_ranges_in(lang, lang.and_then(|l| parse(l, text)).as_ref(), text, tab_size)
}

fn fold_ranges_in(lang: Option<Lang>, tree: Option<&Tree>, text: &str, tab_size: usize) -> Vec<FoldRange> {
    if let (Some(_), Some(tree)) = (lang, tree) {
        let r = tree_fold_ranges(tree, text);
        if !r.is_empty() || text.lines().count() < 3 {
            return r;
        }
    }
    indent_fold_ranges(text, tab_size)
}

/// Fold ranges and outline symbols from one parse.
fn structure(job: &FoldJob) -> (Vec<FoldRange>, Vec<Symbol>) {
    let tree = job.lang.and_then(|l| parse(l, &job.text));
    let ranges = fold_ranges_in(job.lang, tree.as_ref(), &job.text, job.tab_size);
    let symbols = outline::symbols(job.lang, tree.as_ref(), &job.text, job.path.as_deref(), &job.syntax);
    (ranges, symbols)
}

fn is_blockish(kind: &str) -> bool {
    kind.contains("block") || kind.contains("body") || kind.contains("suite")
}

/// Does this (trimmed) line open with something that closes the region above it?
fn starts_with_closer(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with(['}', ')', ']']) || t.starts_with("</") || t.starts_with("-->") || t.starts_with("*/") {
        return true;
    }
    let word: String = t.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    matches!(word.as_str(), "end" | "fi" | "done" | "esac" | "endif" | "endfor" | "endwhile" | "endforeach")
}

/// The row a region's fold chevron goes on: after leading decorators,
/// annotations and attributes, so `@dataclass` doesn't hide the class line.
fn header_row<'a>(node: Node<'a>, cursor: &mut tree_sitter::TreeCursor<'a>) -> usize {
    for child in node.children(cursor) {
        let k = child.kind();
        if ["decorator", "annotation", "attribute", "modifiers", "comment"].iter().any(|w| k.contains(w)) {
            continue;
        }
        return child.start_position().row;
    }
    node.start_position().row
}

pub fn tree_fold_ranges(tree: &Tree, text: &str) -> Vec<FoldRange> {
    let lines: Vec<&str> = text.split('\n').collect();
    // For each header row, the smallest multi-line region starting there:
    // `if a {` folds to `} else {`, not to the end of the whole chain.
    let mut best: HashMap<usize, usize> = HashMap::new();
    let mut add = |start: usize, end: usize| {
        if end > start {
            best.entry(start).and_modify(|e| *e = (*e).min(end)).or_insert(end);
        }
    };
    // Runs of single-line comments fold together.
    let mut comment_rows: Vec<usize> = Vec::new();

    let mut cursor = tree.walk();
    let mut stack: Vec<Node> = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let (s, e) = (node.start_position().row, node.end_position().row);
        // A node ending at column 0 really ends on the line before.
        let e = if e > s && node.end_position().column == 0 { e - 1 } else { e };
        if node.id() != tree.root_node().id() && node.is_named() {
            if node.kind().contains("comment") && s == e {
                let starts_line = lines.get(s).map(|l| l[..node.start_position().column.min(l.len())].trim().is_empty()).unwrap_or(false);
                if starts_line {
                    comment_rows.push(s);
                }
            } else if e > s {
                add(header_row(node, &mut tree.walk()), e);
            }
            // `if x:` / `class A:` whose body starts on the next line (Python, Ruby, …)
            if is_blockish(node.kind()) && e >= s {
                if let Some(p) = node.parent() {
                    let ps = p.start_position().row;
                    if ps < s && p.id() != tree.root_node().id() {
                        add(ps, e);
                    }
                }
            }
        }
        if e > s || node.id() == tree.root_node().id() || node.child_count() > 0 {
            for child in node.children(&mut cursor) {
                if child.end_position().row > child.start_position().row || child.is_named() {
                    stack.push(child);
                }
            }
        }
    }
    comment_rows.sort_unstable();
    comment_rows.dedup();
    let mut i = 0;
    while i < comment_rows.len() {
        let mut j = i;
        while j + 1 < comment_rows.len() && comment_rows[j + 1] == comment_rows[j] + 1 {
            j += 1;
        }
        if j > i {
            best.entry(comment_rows[i]).or_insert(comment_rows[j]);
        }
        i = j + 1;
    }

    let mut out: Vec<FoldRange> = best
        .into_iter()
        .filter_map(|(start, end)| {
            let end = if end > start && lines.get(end).map(|l| starts_with_closer(l)).unwrap_or(false) { end - 1 } else { end };
            (end > start).then_some(FoldRange { start, end })
        })
        .collect();
    out.sort_by_key(|r| r.start);
    out
}

fn indent_of(line: &str, tab: usize) -> Option<usize> {
    if line.trim().is_empty() {
        return None;
    }
    let mut w = 0;
    for c in line.chars() {
        match c {
            ' ' => w += 1,
            '\t' => w += tab.max(1) - w % tab.max(1),
            _ => break,
        }
    }
    Some(w)
}

/// Indentation folding: a line folds everything below it that is indented deeper.
pub fn indent_fold_ranges(text: &str, tab_size: usize) -> Vec<FoldRange> {
    let indents: Vec<Option<usize>> = text.split('\n').map(|l| indent_of(l, tab_size)).collect();
    let mut out = Vec::new();
    // Stack of (indent, start line) of open regions.
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut last_non_blank = 0;
    for (i, ind) in indents.iter().enumerate() {
        let Some(ind) = *ind else { continue };
        while let Some(&(sind, start)) = stack.last() {
            if ind <= sind {
                stack.pop();
                if last_non_blank > start {
                    out.push(FoldRange { start, end: last_non_blank });
                }
            } else {
                break;
            }
        }
        stack.push((ind, i));
        last_non_blank = i;
    }
    while let Some((_, start)) = stack.pop() {
        if last_non_blank > start {
            out.push(FoldRange { start, end: last_non_blank });
        }
    }
    out.sort_by_key(|r| r.start);
    out
}

/// Merge folded ranges into sorted, non-overlapping hidden line spans (inclusive).
pub fn hidden_spans(ranges: &[FoldRange], folded: &std::collections::BTreeSet<usize>) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = ranges
        .iter()
        .filter(|r| folded.contains(&r.start))
        .map(|r| (r.start + 1, r.end))
        .collect();
    spans.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

// ------------------------------------------------------------------ background worker

pub struct FoldJob {
    pub doc: u64,
    pub key: u64,
    pub lang: Option<Lang>,
    pub text: String,
    pub tab_size: usize,
    /// For outline symbols of files without a grammar (Markdown headings).
    pub path: Option<std::path::PathBuf>,
    pub syntax: String,
}
pub struct FoldResult {
    pub doc: u64,
    pub key: u64,
    pub ranges: Vec<FoldRange>,
    pub symbols: Vec<Symbol>,
}

/// Computes fold ranges off the UI thread. The thread starts on first use.
#[derive(Default)]
pub struct FoldWorker {
    tx: Option<Sender<FoldJob>>,
    rx: Option<Receiver<FoldResult>>,
}

impl FoldWorker {
    pub fn submit(&mut self, job: FoldJob, ctx: &eframe::egui::Context) {
        if self.tx.is_none() {
            let (jtx, jrx) = channel::<FoldJob>();
            let (rtx, rrx) = channel::<FoldResult>();
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name("polyglot-folding".into())
                .spawn(move || {
                    while let Ok(mut job) = jrx.recv() {
                        // Only the newest job per document matters.
                        while let Ok(next) = jrx.try_recv() {
                            if next.doc != job.doc {
                                let (ranges, symbols) = structure(&job);
                                let _ = rtx.send(FoldResult { doc: job.doc, key: job.key, ranges, symbols });
                            }
                            job = next;
                        }
                        let (ranges, symbols) = structure(&job);
                        if rtx.send(FoldResult { doc: job.doc, key: job.key, ranges, symbols }).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                })
                .ok();
            self.tx = Some(jtx);
            self.rx = Some(rrx);
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(job);
        }
    }

    pub fn poll(&self) -> Vec<FoldResult> {
        self.rx.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default()
    }
}

// ------------------------------------------------------------------ selection

/// The next larger selection around the char range `sel` (start <= end).
/// Uses the syntax tree when there is one, else words, lines and indented blocks.
pub fn expand_selection(tree: Option<&Tree>, text: &str, sel: (usize, usize), tab_size: usize) -> Option<(usize, usize)> {
    let (a, b) = (char_to_byte(text, sel.0), char_to_byte(text, sel.1));
    let next = match tree {
        Some(t) => tree_expand(t, text, a, b),
        None => None,
    }
    .or_else(|| plain_expand(text, a, b, tab_size))?;
    Some((byte_to_char(text, next.0), byte_to_char(text, next.1)))
}

fn tree_expand(tree: &Tree, text: &str, a: usize, b: usize) -> Option<(usize, usize)> {
    let root = tree.root_node();
    // Start from the smallest node touching the selection (the word under the cursor).
    let mut node = root.descendant_for_byte_range(a, b)?;
    if a == b {
        // Prefer the token the cursor is in or right after, like VS Code.
        if node.start_byte() == a && node.end_byte() > a {
            // fine, cursor at its start
        } else if a > 0 {
            if let Some(n) = root.descendant_for_byte_range(a.saturating_sub(1), a) {
                if n.end_byte() == a && n.child_count() == 0 && (n.is_named() || n.kind().chars().all(|c| c.is_alphanumeric() || c == '_')) {
                    node = n;
                }
            }
        }
    }
    let grows = |s: usize, e: usize| s <= a && e >= b && (s < a || e > b);
    loop {
        let (s, e) = (node.start_byte(), node.end_byte());
        // Inside brackets/quotes first: `{ … }` selects the contents before the braces.
        if node.child_count() >= 2 {
            let first = node.child(0)?;
            let last = node.child(node.child_count() - 1)?;
            if !first.is_named() && !last.is_named() && is_open_delim(first.kind()) {
                let (mut is, mut ie) = (first.end_byte(), last.start_byte());
                // Trim surrounding whitespace/newlines.
                while is < ie && text.as_bytes()[is].is_ascii_whitespace() {
                    is += 1;
                }
                while ie > is && text.as_bytes()[ie - 1].is_ascii_whitespace() {
                    ie -= 1;
                }
                if is < ie && grows(is, ie) {
                    return Some((is, ie));
                }
            }
        }
        // Statements: the line without its trailing `;` is not worth a step, go to the node.
        if grows(s, e) {
            return Some((s, e));
        }
        node = node.parent()?;
    }
}

fn is_open_delim(k: &str) -> bool {
    matches!(k, "{" | "(" | "[" | "\"" | "'" | "`" | "<" | "${" | "#{" | "{{" | "\"\"\"" | "'''" | "r\"" | "b\"")
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte ranges: word → line text → whole line → indented block → enclosing blocks → document.
fn plain_expand(text: &str, a: usize, b: usize, tab_size: usize) -> Option<(usize, usize)> {
    let grows = |s: usize, e: usize| s <= a && e >= b && (s < a || e > b);
    // Word
    let ws = text[..a].char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map(|(i, _)| i).unwrap_or(a);
    let we = b + text[b..].char_indices().take_while(|(_, c)| is_word(*c)).last().map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
    if grows(ws, we) && !text[ws..we].contains('\n') {
        return Some((ws, we));
    }
    // Line contents, then the line
    let ls = text[..a].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let le = text[b..].find('\n').map(|i| b + i).unwrap_or(text.len());
    let line = &text[ls..le];
    let ts = ls + (line.len() - line.trim_start().len());
    let te = le - (line.len() - line.trim_end().len());
    if ts < te && grows(ts, te) {
        return Some((ts, te));
    }
    if grows(ls, le) {
        return Some((ls, le));
    }
    // Indented blocks containing the selection, smallest first
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let line_of = |byte: usize| starts.partition_point(|&s| s <= byte).saturating_sub(1);
    let (la, lb) = (line_of(a), line_of(b));
    let line_end = |l: usize| starts.get(l + 1).map(|s| s - 1).unwrap_or(text.len());
    let mut blocks: Vec<(usize, usize)> = indent_fold_ranges(text, tab_size)
        .into_iter()
        .filter(|r| r.start <= la && r.end >= lb)
        .map(|r| (starts[r.start], line_end(r.end)))
        .filter(|&(s, e)| grows(s, e))
        .collect();
    blocks.sort_by_key(|&(s, e)| e - s);
    if let Some(&blk) = blocks.first() {
        return Some(blk);
    }
    grows(0, text.len()).then_some((0, text.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(lang: Lang, src: &str) -> Vec<(usize, usize)> {
        fold_ranges(Some(lang), src, 4).into_iter().map(|r| (r.start, r.end)).collect()
    }

    #[test]
    fn rust_folds_keep_closing_brace_visible() {
        let src = "fn main() {\n    let x = 1;\n    if x > 0 {\n        println!(\"hi\");\n    } else {\n        return;\n    }\n}\n";
        let r = ranges(Lang::Rust, src);
        assert!(r.contains(&(0, 6)), "{r:?}");
        assert!(r.contains(&(2, 3)), "{r:?}");
        assert!(r.contains(&(4, 5)), "{r:?}");
    }

    #[test]
    fn python_folds_bodies() {
        let src = "class A:\n    def f(self):\n        if x:\n            pass\n        else:\n            y()\n        return 1\n\nprint(1)\n";
        let r = ranges(Lang::Python, src);
        assert!(r.contains(&(0, 6)), "{r:?}");
        assert!(r.contains(&(1, 6)), "{r:?}");
        assert!(r.contains(&(2, 3)), "{r:?}");
        assert!(r.contains(&(4, 5)), "{r:?}");
    }

    #[test]
    fn decorators_stay_above_the_fold() {
        let src = "@dataclass\nclass A:\n    x: int\n    y: int\n";
        let r = ranges(Lang::Python, src);
        assert!(r.contains(&(1, 3)), "{r:?}");
        assert!(!r.iter().any(|r| r.0 == 0), "{r:?}");
        let java = "class A {\n    @Override\n    public String toString() {\n        return \"a\";\n    }\n}\n";
        let r = ranges(Lang::Java, java);
        assert!(r.contains(&(2, 3)), "{r:?}");
    }

    #[test]
    fn comment_runs_fold() {
        let src = "// one\n// two\n// three\nfn a() {}\n";
        assert!(ranges(Lang::Rust, src).contains(&(0, 2)));
    }

    #[test]
    fn every_grammar_loads() {
        use Lang::*;
        for l in [Rust, Python, JavaScript, TypeScript, Tsx, Go, C, Cpp, Java, Json, CSharp, Ruby, Bash, Html, Css, Swift, Php, Lua, Yaml, Toml, Scala, Kotlin, Zig] {
            assert!(parse(l, "x").is_some(), "{l:?}");
        }
    }

    #[test]
    fn json_and_html_fold() {
        assert!(ranges(Lang::Json, "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n").contains(&(1, 3)));
        assert!(ranges(Lang::Html, "<div>\n  <p>hi</p>\n</div>\n").contains(&(0, 1)));
    }

    #[test]
    fn indentation_fallback() {
        let src = "a:\n  b:\n    c\n\n  d\ne\n";
        let r: Vec<_> = indent_fold_ranges(src, 4).into_iter().map(|r| (r.start, r.end)).collect();
        assert_eq!(r, vec![(0, 4), (1, 2)]);
    }

    #[test]
    fn hidden_spans_merge_nested() {
        let ranges = vec![FoldRange { start: 0, end: 10 }, FoldRange { start: 2, end: 4 }, FoldRange { start: 12, end: 14 }];
        let folded = [0, 2, 12].into_iter().collect();
        assert_eq!(hidden_spans(&ranges, &folded), vec![(1, 10), (13, 14)]);
    }

    #[test]
    fn expand_selection_walks_up_the_tree() {
        let src = "fn main() {\n    foo(bar, baz);\n}\n";
        let tree = parse(Lang::Rust, src).unwrap();
        let at = src.find("bar").unwrap() + 1;
        let mut sel = (at, at);
        let mut steps = vec![];
        for _ in 0..10 {
            match expand_selection(Some(&tree), src, sel, 4) {
                Some(n) => {
                    steps.push(src.chars().skip(n.0).take(n.1 - n.0).collect::<String>());
                    sel = n;
                }
                None => break,
            }
        }
        assert_eq!(steps[0], "bar");
        assert_eq!(steps[1], "bar, baz");
        assert_eq!(steps[2], "(bar, baz)");
        assert_eq!(steps[3], "foo(bar, baz)");
        assert!(steps.contains(&"foo(bar, baz);".to_string()), "{steps:?}");
        assert!(steps.contains(&src.trim_end().to_string()) || steps.contains(&src.to_string()), "{steps:?}");
    }

    #[test]
    fn plain_expand_ladder() {
        let src = "a:\n  hello world\n  more\nz\n";
        let at = src.find("world").unwrap() + 2;
        let s1 = expand_selection(None, src, (at, at), 4).unwrap();
        assert_eq!(&src[s1.0..s1.1], "world");
        let s2 = expand_selection(None, src, s1, 4).unwrap();
        assert_eq!(&src[s2.0..s2.1], "hello world");
        let s3 = expand_selection(None, src, s2, 4).unwrap();
        assert_eq!(&src[s3.0..s3.1], "  hello world");
        let s4 = expand_selection(None, src, s3, 4).unwrap();
        assert_eq!(&src[s4.0..s4.1], "a:\n  hello world\n  more");
    }
}
