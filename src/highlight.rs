//! Syntax highlighting with syntect + bat's grammar collection (via two-face).
//! Highlighting is incremental: parser state is cached per line, so an edit only
//! re-highlights from the first changed line onward.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use eframe::egui::{self, text::LayoutJob, Color32, FontId, TextFormat};
use syntect::highlighting::{
    FontStyle, HighlightState, Highlighter as SynHighlighter, RangedHighlightIterator, Theme,
};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};
use two_face::theme::LazyThemeSet;

/// Files bigger than this are shown without colors to keep editing smooth.
pub const MAX_HIGHLIGHT_BYTES: usize = 4 * 1024 * 1024;

pub struct Highlighting {
    pub syntaxes: SyntaxSet,
    themes: LazyThemeSet,
    pub theme_names: Vec<String>,
}

#[derive(Clone)]
struct Span {
    len: usize,
    color: Color32,
    italic: bool,
    underline: bool,
}

#[derive(Clone)]
struct LineCache {
    hash: u64,
    start: (ParseState, HighlightState),
    end: (ParseState, HighlightState),
    spans: Vec<Span>,
}

/// Per-document highlighting cache.
#[derive(Default)]
pub struct DocHighlight {
    key: Option<(String, String)>, // (syntax, theme)
    lines: Vec<LineCache>,
    job_key: u64,
    job: Option<LayoutJob>,
}

impl DocHighlight {
    /// Changes whenever the laid-out text, syntax, theme or font changes.
    pub fn version(&self) -> u64 {
        self.job_key
    }

    /// Colored runs of one line as (byte length, color), from the last layout.
    /// Empty when the line has not been highlighted (e.g. very large files).
    pub fn line_spans(&self, line: usize) -> impl Iterator<Item = (usize, Color32)> + '_ {
        self.lines.get(line).into_iter().flat_map(|l| l.spans.iter().map(|s| (s.len, s.color)))
    }
}

/// `~/.config/polyglot/syntaxes` (or `%APPDATA%\\polyglot\\syntaxes` on Windows).
pub fn user_syntax_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(std::path::PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("polyglot").join("syntaxes"))
}

/// bat's grammars plus Polyglot's own (`assets/syntaxes`), baked by build.rs.
pub fn bundled_syntaxes() -> SyntaxSet {
    static DUMP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/syntaxes.packdump"));
    syntect::dumps::from_uncompressed_data(DUMP).expect("bundled grammar dump")
}

/// Colors for identifiers that a grammar leaves unscoped. Many grammars only scope
/// keywords, strings and comments, which makes type names and calls look random:
/// colored in one language (or line) and plain in the next. For those leftovers we
/// guess like an editor without a language server would: `name(` is a call,
/// `CamelCase` is a type, `ALL_CAPS` is a constant, and the word after `fn`/`def`/
/// `class`… is a definition. Colors come from the theme, so every theme still rules.
struct Fallback {
    fg: Color32,
    // (color, italic) as the theme draws a real function / type / constant.
    func: Option<(Color32, bool)>,
    ty: Option<(Color32, bool)>,
    constant: Option<(Color32, bool)>,
}

/// Languages where the guesses above would be wrong (capitalized variables, bare
/// words that are commands or data, config files).
const NO_FALLBACK: &[&str] = &[
    "shell", "makefile", "dockerfile", "powershell", "batch", "erlang", "prolog", "yaml", "json", "toml", "ini",
    "csv", "tsv", "diff", "git", "nginx", "apache", "log", "cmake", "sql", "lisp", "clojure", "scheme", "racket",
    "fish", "nushell", "awk", "sed", "dotenv", "ssh", "hosts", "fstab", "crontab", "xml", "plist", "properties",
    "requirements", "cabal", "gn", "env",
];

impl Fallback {
    fn new(theme: &Theme, syntax: &SyntaxReference) -> Option<Self> {
        let top = syntax.scope.build_string();
        if !top.starts_with("source.") || NO_FALLBACK.iter().any(|w| top.contains(w)) {
            return None;
        }
        let hl = SynHighlighter::new(theme);
        let fg = to_color(hl.get_default().foreground);
        let pick = |cands: &[&str]| {
            cands.iter().find_map(|c| {
                let stack = [syntax.scope, Scope::new(c).ok()?];
                let style = hl.style_for_stack(&stack);
                let col = to_color(style.foreground);
                (col != fg).then_some((col, style.font_style.contains(FontStyle::ITALIC)))
            })
        };
        Some(Self {
            fg,
            func: pick(&["variable.function", "entity.name.function", "support.function", "meta.function-call"]),
            ty: pick(&["support.type", "entity.name.type", "entity.name.class", "storage.type"]),
            constant: pick(&["variable.other.constant", "constant.other", "constant.language"]),
        })
    }

    /// Split an unscoped piece of `line` (at `start..end`) into colored words.
    fn split(&self, line: &str, start: usize, end: usize, out: &mut Vec<Span>) {
        let bytes = line.as_bytes();
        let is_word = |b: u8| b == b'_' || b.is_ascii_alphanumeric();
        let mut i = start;
        let mut run = start; // start of the pending plain run
        let flush = |out: &mut Vec<Span>, from: usize, to: usize, (color, italic): (Color32, bool)| {
            if to > from {
                out.push(Span { len: to - from, color, italic, underline: false });
            }
        };
        while i < end {
            let b = bytes[i];
            let at_word = (b == b'_' || b.is_ascii_alphabetic()) && (i == 0 || !is_word(bytes[i - 1]));
            if !at_word {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < end && is_word(bytes[j]) {
                j += 1;
            }
            // The word may run past this piece (only if the grammar split it, which it shouldn't).
            if j == end && end < bytes.len() && is_word(bytes[end]) {
                break;
            }
            let word = &line[i..j];
            let color = self.classify(line, i, j, word);
            if let Some(c) = color {
                flush(out, run, i, (self.fg, false));
                flush(out, i, j, c);
                run = j;
            }
            i = j;
        }
        flush(out, run, end, (self.fg, false));
    }

    fn classify(&self, line: &str, start: usize, end: usize, word: &str) -> Option<(Color32, bool)> {
        let before = line[..start].trim_end();
        let prev_word = before.rsplit(|c: char| !(c == '_' || c.is_ascii_alphanumeric())).next().unwrap_or("");
        let after = line[end..].trim_start();
        let first = word.as_bytes()[0];
        if before.len() < start && matches!(prev_word, "fn" | "def" | "func" | "fun" | "function" | "sub" | "proc" | "method" | "macro") {
            return self.func;
        }
        if before.len() < start && matches!(prev_word, "class" | "struct" | "interface" | "trait" | "enum" | "type" | "data" | "newtype" | "record" | "protocol" | "union" | "object" | "module" | "impl" | "extends" | "implements" | "new") && first.is_ascii_uppercase() {
            return self.ty;
        }
        let call = after.starts_with('(') || after.starts_with("!(") || after.starts_with("::<");
        if call && before.ends_with('.') {
            return self.func; // obj.Method(…)
        }
        if word.len() > 1 && first.is_ascii_uppercase() && word.bytes().all(|b| b == b'_' || b.is_ascii_uppercase() || b.is_ascii_digit()) {
            return self.constant;
        }
        if first.is_ascii_uppercase() && word.bytes().any(|b| b.is_ascii_lowercase()) {
            return self.ty;
        }
        if call {
            return self.func;
        }
        None
    }
}

/// True when the scopes say nothing about the text (only the language, `meta.*` or punctuation).
fn is_bare(stack: &[Scope]) -> bool {
    stack.iter().all(|s| {
        let n = s.build_string();
        n.starts_with("source.") || n.starts_with("meta.") || n.starts_with("punctuation.")
    })
}

fn hash_of<T: Hash + ?Sized>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

pub fn to_color(c: syntect::highlighting::Color) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

impl Highlighting {
    pub fn new() -> Self {
        let mut syntaxes = bundled_syntaxes();
        // Extra grammars: drop any .sublime-syntax file into the user syntax folder.
        if let Some(dir) = user_syntax_dir().filter(|d| d.is_dir()) {
            let mut b = syntaxes.clone().into_builder();
            match b.add_from_folder(&dir, true) {
                Ok(()) => syntaxes = b.build(),
                Err(e) => eprintln!("Could not load grammars from {}: {e}", dir.display()),
            }
        }
        let themes = LazyThemeSet::from(two_face::theme::extra());
        let mut theme_names: Vec<String> = themes
            .theme_names()
            .filter(|n| !n.starts_with("ansi") && !n.starts_with("base16") || n.contains('.'))
            .map(String::from)
            .collect();
        theme_names.sort_by_key(|n| n.to_lowercase());
        Self { syntaxes, themes, theme_names }
    }

    pub fn theme(&self, name: &str) -> &Theme {
        self.themes
            .get(name)
            .or_else(|| self.themes.get("Catppuccin Mocha"))
            .expect("bundled theme")
    }

    /// Every language with a grammar, sorted by name.
    pub fn languages(&self) -> Vec<&SyntaxReference> {
        let mut v: Vec<_> = self.syntaxes.syntaxes().iter().filter(|s| !s.hidden).collect();
        v.sort_by_key(|s| s.name.to_lowercase());
        v.dedup_by_key(|s| s.name.clone());
        v
    }

    /// Pick a grammar from the file name, extension, or first line (shebangs, modelines, `<?xml`).
    pub fn detect(&self, path: Option<&Path>, text: &str) -> String {
        let ss = &self.syntaxes;
        if let Some(p) = path {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let lower = name.to_lowercase();
            // Whole-name matches first (Dockerfile, Makefile, CMakeLists.txt, .bashrc …)
            if let Some(s) = ss.find_syntax_by_extension(name).or_else(|| ss.find_syntax_by_extension(&lower)) {
                return s.name.clone();
            }
            let alias = match lower.as_str() {
                "containerfile" => Some("Dockerfile"),
                "gnumakefile" => Some("Makefile"),
                "gemfile" | "rakefile" | "podfile" | "vagrantfile" => Some("Ruby"),
                "jenkinsfile" => Some("Groovy"),
                "justfile" => Some("Makefile"),
                _ if lower.starts_with("dockerfile") => Some("Dockerfile"),
                _ if lower.starts_with(".env") => Some("Bourne Again Shell (bash)"),
                _ => None,
            };
            if let Some(s) = alias.and_then(|a| ss.find_syntax_by_name(a)) {
                return s.name.clone();
            }
            // Compound extensions: try the longest first ("d.ts", "blade.php", "gradle.kts")
            let parts: Vec<&str> = lower.split('.').collect();
            for i in 1..parts.len() {
                let ext = parts[i..].join(".");
                if let Some(s) = ss.find_syntax_by_extension(&ext) {
                    return s.name.clone();
                }
                let mapped = match ext.as_str() {
                    "tsx" | "mts" | "cts" => Some("TypeScriptReact"),
                    "jsx" | "mjs" | "cjs" => Some("JavaScript (Babel)"),
                    "kt" | "kts" => Some("Kotlin"),
                    "vue" => Some("Vue Component"),
                    "svelte" => Some("Svelte"),
                    "zig" => Some("Zig"),
                    "tf" | "tfvars" | "hcl" => Some("Terraform"),
                    "ex" | "exs" => Some("Elixir"),
                    "jl" => Some("Julia"),
                    "dart" => Some("Dart"),
                    "proto" => Some("Protocol Buffer"),
                    "ps1" | "psm1" => Some("PowerShell"),
                    _ => None,
                };
                if let Some(s) = mapped.and_then(|m| ss.find_syntax_by_name(m)) {
                    return s.name.clone();
                }
            }
        }
        let first = text.lines().next().unwrap_or("");
        ss.find_syntax_by_first_line(first)
            .unwrap_or_else(|| ss.find_syntax_plain_text())
            .name
            .clone()
    }

    /// Build a colored layout for `text`, reusing cached work from previous calls.
    pub fn layout(
        &self,
        cache: &mut DocHighlight,
        syntax_name: &str,
        theme_name: &str,
        text: &str,
        font: FontId,
        wrap_width: f32,
    ) -> LayoutJob {
        let theme = self.theme(theme_name);
        let fg = theme.settings.foreground.map(to_color).unwrap_or(Color32::LIGHT_GRAY);
        let job_key = hash_of(&(text, syntax_name, theme_name, font.size.to_bits(), wrap_width.to_bits()));
        if cache.job_key == job_key {
            if let Some(job) = &cache.job {
                return job.clone();
            }
        }
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;

        if text.len() > MAX_HIGHLIGHT_BYTES {
            job.append(text, 0.0, TextFormat::simple(font, fg));
        } else {
            let key = (syntax_name.to_string(), theme_name.to_string());
            if cache.key.as_ref() != Some(&key) {
                cache.lines.clear();
                cache.key = Some(key);
            }
            let syntax = self
                .syntaxes
                .find_syntax_by_name(syntax_name)
                .unwrap_or_else(|| self.syntaxes.find_syntax_plain_text());
            let hl = SynHighlighter::new(theme);
            let fallback = Fallback::new(theme, syntax);
            let mut state = (
                ParseState::new(syntax),
                HighlightState::new(&hl, ScopeStack::new()),
            );
            let mut new_lines = Vec::with_capacity(cache.lines.len().max(16));
            let mut old = std::mem::take(&mut cache.lines).into_iter();
            let mut reuse = true;
            for line in text.split_inclusive('\n') {
                let h = hash_of(line);
                let cached = if reuse { old.next() } else { None };
                let lc = match cached {
                    Some(c) if c.hash == h && c.start == state => c,
                    _ => {
                        reuse = false;
                        let start = state.clone();
                        let ops = state.0.parse_line(line, &self.syntaxes).unwrap_or_default();
                        // Where the scope stack is bare, so the fallback may color words.
                        let mut bare_from = Vec::new(); // (byte offset, bare from here on)
                        if fallback.is_some() {
                            let mut path = state.1.path.clone();
                            bare_from.push((0, is_bare(path.as_slice())));
                            for (i, op) in &ops {
                                let _ = path.apply(op);
                                bare_from.push((*i, is_bare(path.as_slice())));
                            }
                        }
                        let bare_at = |pos: usize| {
                            bare_from.iter().rev().find(|(i, _)| *i <= pos).is_some_and(|(_, b)| *b)
                        };
                        let mut spans = Vec::new();
                        for (style, _, range) in RangedHighlightIterator::new(&mut state.1, &ops, line, &hl) {
                            let color = to_color(style.foreground);
                            match &fallback {
                                Some(fb) if color == fb.fg && style.font_style.is_empty() && bare_at(range.start) => {
                                    fb.split(line, range.start, range.end, &mut spans)
                                }
                                _ => spans.push(Span {
                                    len: range.len(),
                                    color,
                                    italic: style.font_style.contains(FontStyle::ITALIC),
                                    underline: style.font_style.contains(FontStyle::UNDERLINE),
                                }),
                            }
                        }
                        LineCache { hash: h, start, end: state.clone(), spans }
                    }
                };
                state = lc.end.clone();
                let mut pos = 0;
                for s in &lc.spans {
                    let piece = &line[pos..pos + s.len];
                    pos += s.len;
                    let mut fmt = TextFormat::simple(font.clone(), s.color);
                    fmt.italics = s.italic;
                    if s.underline {
                        fmt.underline = egui::Stroke::new(1.0, s.color);
                    }
                    job.append(piece, 0.0, fmt);
                }
                if pos < line.len() {
                    job.append(&line[pos..], 0.0, TextFormat::simple(font.clone(), fg));
                }
                new_lines.push(lc);
            }
            cache.lines = new_lines;
        }
        cache.job_key = job_key;
        cache.job = Some(job.clone());
        job
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_common_languages() {
        let h = Highlighting::new();
        println!("languages: {}, themes: {}", h.languages().len(), h.theme_names.len());
        assert!(h.languages().len() > 150);
        for (file, want) in [
            ("a.rs", "Rust"), ("a.py", "Python"), ("a.ts", "TypeScript"), ("a.tsx", "TypeScriptReact"), ("a.go", "Go"),
            ("a.kt", "Kotlin"), ("a.swift", "Swift"), ("Dockerfile", "Dockerfile"), ("Makefile", "Makefile"), ("a.zig", "Zig"),
            ("a.toml", "TOML"), ("a.ex", "Elixir"), ("a.vue", "Vue Component"), ("a.svelte", "Svelte"), ("a.tf", "Terraform"),
        ] {
            assert_eq!(h.detect(Some(Path::new(file)), ""), want, "{file}");
        }
        assert_eq!(h.detect(Some(Path::new("script")), "#!/usr/bin/env python3\n"), "Python");
    }
    /// Colors of each word in `text`, highlighted with `syntax` in Catppuccin Mocha.
    fn word_colors(h: &Highlighting, syntax: &str, text: &str) -> Vec<(String, Color32)> {
        let job = h.layout(&mut DocHighlight::default(), syntax, "Catppuccin Mocha", text, FontId::monospace(14.0), f32::INFINITY);
        let mut out = Vec::new();
        for sec in &job.sections {
            let piece = &job.text[sec.byte_range.start.0..sec.byte_range.end.0];
            for w in piece.split(|c: char| !(c == '_' || c.is_alphanumeric())).filter(|w| !w.is_empty()) {
                out.push((w.to_string(), sec.format.color));
            }
        }
        out
    }

    fn color_of(words: &[(String, Color32)], w: &str) -> Vec<Color32> {
        words.iter().filter(|(x, _)| x == w).map(|(_, c)| *c).collect()
    }

    #[test]
    fn swift_types_and_calls_are_colored() {
        let h = Highlighting::new();
        let fg = to_color(h.theme("Catppuccin Mocha").settings.foreground.unwrap());
        let src = "protocol Shape { var area: Double { get } }\n\nstruct Circle: Shape {\n    let r: Double\n    var area: Double { .pi * r * r }\n}\n\nlet shapes: [Shape] = [Circle(r: 1), Circle(r: 2.5)]\nprint(shapes.map(\\.area).reduce(0, +))\n";
        let w = word_colors(&h, "Swift", src);
        let double = color_of(&w, "Double")[0];
        assert_ne!(double, fg);
        // Every use of a type is colored, and uses look the same as `Double`.
        for t in ["Shape", "Circle"] {
            let cs = color_of(&w, t);
            assert!(cs.iter().all(|c| *c != fg), "{t}: {cs:?}");
            assert!(cs[1..].iter().all(|c| *c == double), "{t} uses: {cs:?}");
        }
        for f in ["print", "map", "reduce"] {
            assert!(color_of(&w, f).iter().all(|c| *c != fg && *c != double), "{f}");
        }
    }

    #[test]
    fn fallback_colors_calls_and_types_in_sparse_grammars() {
        let h = Highlighting::new();
        let fg = to_color(h.theme("Catppuccin Mocha").settings.foreground.unwrap());
        let w = word_colors(&h, "Julia", "function mean(xs)\n    sum(xs) / length(xs)\nend\nprintln(mean([1, 2]))\n");
        for f in ["sum", "length", "println"] {
            assert!(color_of(&w, f).iter().all(|c| *c != fg), "{f}");
        }
        assert!(color_of(&w, "xs")[1..].iter().all(|c| *c == fg), "plain variables stay plain: {w:?}");
        // Strings and comments are never touched.
        let w = word_colors(&h, "Python", "# Call(me)\nx = \"Foo(bar)\"\n");
        let comment = color_of(&w, "Call")[0];
        assert_eq!(color_of(&w, "me")[0], comment);
        let s = color_of(&w, "Foo")[0];
        assert_eq!(color_of(&w, "bar")[0], s);
        // Shell words are left alone.
        let w = word_colors(&h, "Bourne Again Shell (bash)", "echo Hello World\n");
        assert_eq!(color_of(&w, "Hello"), color_of(&w, "World"));
    }

    #[test]
    fn incremental_highlight_matches_full() {
        let h = Highlighting::new();
        let mut c = DocHighlight::default();
        let font = FontId::monospace(14.0);
        let a = "fn main() {\n    let x = 1;\n}\n";
        let b = "fn main() {\n    let x = \"open string;\n}\n";
        h.layout(&mut c, "Rust", "Nord", a, font.clone(), f32::INFINITY);
        let inc = h.layout(&mut c, "Rust", "Nord", b, font.clone(), f32::INFINITY);
        let full = h.layout(&mut DocHighlight::default(), "Rust", "Nord", b, font, f32::INFINITY);
        assert_eq!(inc.sections.len(), full.sections.len());
        assert_eq!(inc.text, full.text);
    }
}
