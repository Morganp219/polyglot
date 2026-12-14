//! Syntax highlighting with syntect + bat's grammar collection (via two-face).
//! Highlighting is incremental: parser state is cached per line, so an edit only
//! re-highlights from the first changed line onward.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use eframe::egui::Color32;
#[cfg(test)]
use eframe::egui::{self, text::LayoutJob, FontId, TextFormat};
use syntect::highlighting::{
    FontStyle, HighlightState, Highlighter as SynHighlighter, RangedHighlightIterator, Theme,
};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};
use two_face::theme::LazyThemeSet;

/// Files bigger than this are shown without colors to keep editing smooth.
pub const MAX_HIGHLIGHT_BYTES: usize = 4 * 1024 * 1024;

pub struct Highlighting {
    pub syntaxes: std::sync::Arc<SyntaxSet>,
    themes: LazyThemeSet,
    /// Color themes from extensions, by name.
    extra_themes: std::collections::HashMap<String, Theme>,
    pub theme_names: Vec<String>,
    /// Problems loading extension grammars and themes, for the Extensions panel.
    pub problems: Vec<String>,
}

/// One colored run inside a line. Kept tiny because there is one per token.
#[derive(Clone, Copy)]
struct Span {
    len: u32,
    style: u16,
}

/// A span before it is stored in the cache.
struct RawSpan {
    len: usize,
    style: Style,
}

#[derive(Clone, Copy, PartialEq)]
struct Style {
    color: Color32,
    italic: bool,
    underline: bool,
}

/// Parser state is saved only every `CHECKPOINT_EVERY` lines instead of on every line.
/// After an edit we resume from the closest checkpoint at or before the first
/// changed line, which costs at most a few dozen extra lines of parsing.
const CHECKPOINT_EVERY: usize = 64;

/// Per-document highlighting cache.
///
/// Memory matters here: an open file keeps this around for as long as its tab
/// is open, so we store a line hash plus compact spans per line, and full
/// parser snapshots only at checkpoints.
#[derive(Default)]
pub struct DocHighlight {
    key: Option<(String, String)>, // (syntax, theme)
    /// Per line: hash of the line text and the end index of its spans in `spans`.
    lines: Vec<(u64, u32)>,
    spans: Vec<Span>,
    styles: Vec<Style>,
    checkpoints: Vec<(ParseState, HighlightState)>,
    /// Parser state after the last highlighted line (where to continue lazily).
    state: Option<(ParseState, HighlightState)>,
    /// Text revision (`code_view::Lines::rev`) the cache was checked against.
    rev: u64,
    /// Whole-file highlighting running on a background thread.
    bg: Option<std::sync::mpsc::Receiver<DocHighlight>>,
}

impl DocHighlight {
    fn style_id(&mut self, s: Style) -> u16 {
        match self.styles.iter().position(|x| *x == s) {
            Some(i) => i as u16,
            None => {
                self.styles.push(s);
                (self.styles.len() - 1).min(u16::MAX as usize) as u16
            }
        }
    }

    fn clear(&mut self) {
        self.lines = Vec::new();
        self.spans = Vec::new();
        self.styles = Vec::new();
        self.checkpoints = Vec::new();
        self.state = None;
    }
}

impl DocHighlight {
    /// Whether the rest of the file is being highlighted on a background thread.
    pub fn in_background(&self) -> bool {
        self.bg.is_some()
    }

    /// Colored runs of one line as (byte length, color, italic, underline).
    /// Empty when the line has not been highlighted (yet).
    pub fn line_runs(&self, line: usize) -> impl Iterator<Item = (usize, Color32, bool, bool)> + '_ {
        let start = if line == 0 { 0 } else { self.lines.get(line - 1).map_or(usize::MAX, |l| l.1 as usize) };
        let end = self.lines.get(line).map_or(0, |l| l.1 as usize);
        self.spans.get(start..end.max(start)).unwrap_or(&[]).iter().map(|s| {
            let st = self.styles.get(s.style as usize).copied().unwrap_or(Style { color: Color32::TRANSPARENT, italic: false, underline: false });
            (s.len as usize, st.color, st.italic, st.underline)
        })
    }

    /// Colored runs of one line as (byte length, color), from the last layout.
    /// Empty when the line has not been highlighted (e.g. very large files).
    pub fn line_spans(&self, line: usize) -> impl Iterator<Item = (usize, Color32)> + '_ {
        let start = if line == 0 { 0 } else { self.lines.get(line - 1).map_or(usize::MAX, |l| l.1 as usize) };
        let end = self.lines.get(line).map_or(0, |l| l.1 as usize);
        self.spans
            .get(start..end.max(start))
            .unwrap_or(&[])
            .iter()
            .map(|s| (s.len as usize, self.styles.get(s.style as usize).map_or(Color32::TRANSPARENT, |st| st.color)))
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
    fn split(&self, line: &str, start: usize, end: usize, out: &mut Vec<RawSpan>) {
        let bytes = line.as_bytes();
        let is_word = |b: u8| b == b'_' || b.is_ascii_alphanumeric();
        let mut i = start;
        let mut run = start; // start of the pending plain run
        let flush = |out: &mut Vec<RawSpan>, from: usize, to: usize, (color, italic): (Color32, bool)| {
            if to > from {
                out.push(RawSpan { len: to - from, style: Style { color, italic, underline: false } });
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
    #[allow(dead_code)] // tests and tools; the app passes its extensions
    pub fn new() -> Self {
        Self::with_extensions(&[], &[])
    }

    /// Built-in grammars and themes plus the ones extensions bring (files, already resolved).
    pub fn with_extensions(grammar_files: &[std::path::PathBuf], theme_files: &[std::path::PathBuf]) -> Self {
        let mut syntaxes = bundled_syntaxes();
        let mut problems = vec![];
        // Extra grammars: drop any .sublime-syntax file into the user syntax folder.
        let user_dir = user_syntax_dir().filter(|d| d.is_dir());
        if user_dir.is_some() || !grammar_files.is_empty() {
            let mut b = syntaxes.clone().into_builder();
            if let Some(dir) = &user_dir {
                if let Err(e) = b.add_from_folder(dir, true) {
                    eprintln!("Could not load grammars from {}: {e}", dir.display());
                }
            }
            for f in grammar_files {
                let loaded = std::fs::read_to_string(f)
                    .map_err(|e| e.to_string())
                    .and_then(|s| syntect::parsing::SyntaxDefinition::load_from_str(&s, true, f.file_stem().and_then(|n| n.to_str())).map_err(|e| e.to_string()));
                match loaded {
                    Ok(def) => b.add(def),
                    Err(e) => problems.push(format!("{}: {e}", f.display())),
                }
            }
            syntaxes = b.build();
        }
        let themes = LazyThemeSet::from(two_face::theme::extra());
        let mut theme_names: Vec<String> = themes
            .theme_names()
            .filter(|n| !n.starts_with("ansi") && !n.starts_with("base16") || n.contains('.'))
            .map(String::from)
            .collect();
        let mut extra_themes = std::collections::HashMap::new();
        for f in theme_files {
            match syntect::highlighting::ThemeSet::get_theme(f) {
                Ok(t) => {
                    let name = t.name.clone().filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| f.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                    if !theme_names.contains(&name) {
                        theme_names.push(name.clone());
                    }
                    extra_themes.insert(name, t);
                }
                Err(e) => problems.push(format!("{}: {e}", f.display())),
            }
        }
        theme_names.sort_by_key(|n| n.to_lowercase());
        Self { syntaxes: std::sync::Arc::new(syntaxes), themes, extra_themes, theme_names, problems }
    }

    pub fn theme(&self, name: &str) -> &Theme {
        self.extra_themes
            .get(name)
            .or_else(|| self.themes.get(name))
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
            // Extensions decide first for the files they claim.
            if let Some((_, grammar)) = crate::extensions::language_for(p) {
                if let Some(s) = ss.find_syntax_by_name(&grammar) {
                    return s.name.clone();
                }
            }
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

    /// Build a colored layout for the whole of `text`, reusing cached work from
    /// previous calls. The editor lays out rows itself; this is for tests.
    #[cfg(test)]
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
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;

        if text.len() > MAX_HIGHLIGHT_BYTES {
            cache.clear();
            cache.key = None;
            job.append(text, 0.0, TextFormat::simple(font, fg));
            return job;
        }
        self.prepare(cache, syntax_name, theme_name, text, &crate::code_view::Lines::new(text), usize::MAX, None);

        // Build the layout job, merging neighbouring runs that look the same
        // (including across line breaks) so egui has fewer sections to handle.
        job.text.reserve(text.len());
        let fmt_for = |s: Style| {
            let mut f = TextFormat::simple(font.clone(), s.color);
            f.italics = s.italic;
            if s.underline {
                f.underline = egui::Stroke::new(1.0, s.color);
            }
            f
        };
        let plain = Style { color: fg, italic: false, underline: false };
        let mut run: Option<(Style, usize)> = None; // (style, start byte)
        let mut pos = 0usize;
        let push = |job: &mut LayoutJob, style: Style, start: usize, end: usize| {
            if end > start {
                job.append(&text[start..end], 0.0, fmt_for(style));
            }
        };
        let mut span_start = 0usize;
        for (line, &(_, span_end)) in text.split_inclusive('\n').zip(cache.lines.iter()) {
            let line_end = pos + line.len();
            for sp in &cache.spans[span_start..span_end as usize] {
                let style = cache.styles[sp.style as usize];
                match run {
                    Some((s, _)) if s == style => {}
                    Some((s, st)) => {
                        push(&mut job, s, st, pos);
                        run = Some((style, pos));
                    }
                    None => run = Some((style, pos)),
                }
                pos += sp.len as usize;
            }
            if pos < line_end {
                // Unstyled tail of a line.
                match run {
                    Some((s, _)) if s == plain => {}
                    Some((s, st)) => {
                        push(&mut job, s, st, pos);
                        run = Some((plain, pos));
                    }
                    None => run = Some((plain, pos)),
                }
                pos = line_end;
            }
            span_start = span_end as usize;
        }
        if let Some((s, st)) = run {
            push(&mut job, s, st, pos);
        }
        if pos < text.len() {
            push(&mut job, plain, pos, text.len());
        }
        job
    }

    /// Make sure lines `0..=upto` of `text` are highlighted, reusing earlier work:
    /// after an edit only lines from the closest checkpoint before the change are
    /// parsed again, and lines past `upto` wait until they are needed. Stops at
    /// `deadline` and returns false if it ran out of time (call again next frame).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &self,
        cache: &mut DocHighlight,
        syntax_name: &str,
        theme_name: &str,
        text: &str,
        index: &crate::code_view::Lines,
        upto: usize,
        deadline: Option<std::time::Instant>,
    ) -> bool {
        if text.len() > MAX_HIGHLIGHT_BYTES {
            if cache.key.is_some() {
                cache.clear();
                cache.key = None;
            }
            return true;
        }
        let key = (syntax_name.to_string(), theme_name.to_string());
        if cache.key.as_ref() != Some(&key) {
            cache.clear();
            cache.key = Some(key);
            cache.rev = 0;
        }
        let n = index.count();
        let line_of = |i: usize| -> &str {
            let a = index.line_byte(i);
            let b = if i + 1 < n { index.line_byte(i + 1) } else { text.len() };
            text.get(a..b).unwrap_or("")
        };
        if cache.rev != index.rev() {
            // First line that differs from what we highlighted before.
            let known = cache.lines.len().min(n);
            let first_changed = match index.first_changed_since(cache.rev) {
                Some(l) => l.min(known),
                None => (0..known).find(|&l| hash_of(line_of(l)) != cache.lines[l].0).unwrap_or(known),
            };
            if first_changed < cache.lines.len() {
                let cp = (first_changed / CHECKPOINT_EVERY).min(cache.checkpoints.len().saturating_sub(1));
                cache.state = cache.checkpoints.get(cp).cloned();
                cache.checkpoints.truncate(cp);
                cache.lines.truncate(cp * CHECKPOINT_EVERY);
                let keep_spans = cache.lines.last().map_or(0, |l| l.1 as usize);
                cache.spans.truncate(keep_spans);
            }
            cache.rev = index.rev();
        }
        let target = upto.min(n - 1);
        if cache.lines.len() > target {
            return true;
        }
        fill(&self.syntaxes, self.theme(theme_name), syntax_name, cache, text, index, target, deadline)
    }

    /// Highlight the rest of a big file on a background thread, so jumping far
    /// down doesn't have to wait for the UI thread to parse everything above.
    /// Call every frame; the result replaces the cache when it arrives (lines
    /// edited since are re-checked by their hashes). Starts work only when `idle`.
    #[allow(clippy::too_many_arguments)]
    pub fn background(
        &self,
        cache: &mut DocHighlight,
        syntax_name: &str,
        theme_name: &str,
        text: &str,
        index: &crate::code_view::Lines,
        idle: bool,
        ctx: &eframe::egui::Context,
    ) {
        if let Some(rx) = &cache.bg {
            match rx.try_recv() {
                Ok(full) => {
                    cache.bg = None;
                    if full.key == cache.key && full.lines.len() > cache.lines.len() {
                        *cache = full;
                        // Compare line hashes with the current text on the next prepare.
                        cache.rev = 0;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => cache.bg = None,
            }
        }
        let n = index.count();
        if !idle || text.len() > MAX_HIGHLIGHT_BYTES || cache.key.is_none() || cache.lines.len() >= n || n < BACKGROUND_LINES {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        cache.bg = Some(rx);
        let syntaxes = self.syntaxes.clone();
        let theme = self.theme(theme_name).clone();
        let syntax = syntax_name.to_string();
        let text = text.to_string();
        let key = cache.key.clone();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().name("polyglot-highlight".into()).spawn(move || {
            let lines = crate::code_view::Lines::new(&text);
            let mut c = DocHighlight { key, rev: lines.rev(), ..Default::default() };
            fill(&syntaxes, &theme, &syntax, &mut c, &text, &lines, usize::MAX, None);
            if tx.send(c).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}

/// Files with at least this many lines finish highlighting in the background.
const BACKGROUND_LINES: usize = 3000;

/// Highlight lines from where `cache` stops through `target`.
#[allow(clippy::too_many_arguments)]
fn fill(
    syntaxes: &SyntaxSet,
    theme: &Theme,
    syntax_name: &str,
    cache: &mut DocHighlight,
    text: &str,
    index: &crate::code_view::Lines,
    target: usize,
    deadline: Option<std::time::Instant>,
) -> bool {
    let n = index.count();
    let line_of = |i: usize| -> &str {
        let a = index.line_byte(i);
        let b = if i + 1 < n { index.line_byte(i + 1) } else { text.len() };
        text.get(a..b).unwrap_or("")
    };
    let target = target.min(n - 1);
    let syntax = syntaxes
        .find_syntax_by_name(syntax_name)
        .unwrap_or_else(|| syntaxes.find_syntax_plain_text());
    let hl = SynHighlighter::new(theme);
    let fallback = Fallback::new(theme, syntax);
    let mut raw: Vec<RawSpan> = Vec::new();
    let mut bare_from: Vec<(usize, bool)> = Vec::new(); // (byte offset, bare from here on)
    let mut state = match cache.state.take() {
        Some(s) if !cache.lines.is_empty() => s,
        _ => (ParseState::new(syntax), HighlightState::new(&hl, ScopeStack::new())),
    };

    for i in cache.lines.len()..=target {
        let line = line_of(i);
        if i % CHECKPOINT_EVERY == 0 {
            cache.checkpoints.push(state.clone());
        }
        let ops = state.0.parse_line(line, syntaxes).unwrap_or_default();
        // Where the scope stack is bare, so the fallback may color words.
        bare_from.clear();
        if fallback.is_some() {
            let mut path = state.1.path.clone();
            bare_from.push((0, is_bare(path.as_slice())));
            for (i, op) in &ops {
                let _ = path.apply(op);
                bare_from.push((*i, is_bare(path.as_slice())));
            }
        }
        let bare_at = |pos: usize| bare_from.iter().rev().find(|(i, _)| *i <= pos).is_some_and(|(_, b)| *b);
        raw.clear();
        for (style, _, range) in RangedHighlightIterator::new(&mut state.1, &ops, line, &hl) {
            let color = to_color(style.foreground);
            match &fallback {
                Some(fb) if color == fb.fg && style.font_style.is_empty() && bare_at(range.start) => {
                    fb.split(line, range.start, range.end, &mut raw)
                }
                _ => raw.push(RawSpan {
                    len: range.len(),
                    style: Style {
                        color,
                        italic: style.font_style.contains(FontStyle::ITALIC),
                        underline: style.font_style.contains(FontStyle::UNDERLINE),
                    },
                }),
            }
        }
        // Store compactly, merging neighbours that look the same.
        let mut last: Option<Style> = None;
        for r in &raw {
            if last == Some(r.style) {
                if let Some(prev) = cache.spans.last_mut() {
                    prev.len += r.len as u32;
                    continue;
                }
            }
            let id = cache.style_id(r.style);
            cache.spans.push(Span { len: r.len as u32, style: id });
            last = Some(r.style);
        }
        cache.lines.push((hash_of(line), cache.spans.len() as u32));
        if i % 16 == 15 && deadline.is_some_and(|d| std::time::Instant::now() > d) {
            cache.state = Some(state);
            return false;
        }
    }
    cache.state = Some(state);
    true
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

    fn same(a: &LayoutJob, b: &LayoutJob) -> bool {
        a.text == b.text
            && a.sections.len() == b.sections.len()
            && a.sections.iter().zip(&b.sections).all(|(x, y)| x.byte_range == y.byte_range && x.format.color == y.format.color)
    }

    #[test]
    fn edits_far_from_checkpoints_match_full_highlight() {
        let h = Highlighting::new();
        let font = FontId::monospace(14.0);
        let base: String = (0..500).map(|i| format!("fn f{i}() -> u32 {{ let s = \"x{i}\"; {i} }}\n")).collect();
        let mut c = DocHighlight::default();
        h.layout(&mut c, "Rust", "Nord", &base, font.clone(), f32::INFINITY);
        // Open a block comment in the middle: everything after it changes color.
        let mut lines: Vec<&str> = base.lines().collect();
        lines.insert(300, "/*");
        let edited = lines.join("\n") + "\n";
        for text in [&edited, &base, &(base.clone() + "let tail = 1;\n"), &base[..base.len() / 3].to_string(), &String::new()] {
            let inc = h.layout(&mut c, "Rust", "Nord", text, font.clone(), f32::INFINITY);
            let full = h.layout(&mut DocHighlight::default(), "Rust", "Nord", text, font.clone(), f32::INFINITY);
            assert_eq!(&inc.text, text);
            assert!(same(&inc, &full), "mismatch for text of {} bytes", text.len());
        }
    }
}
