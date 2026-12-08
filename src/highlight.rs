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
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};
use two_face::theme::LazyThemeSet;

/// Files bigger than this are shown without colors to keep editing smooth.
pub const MAX_HIGHLIGHT_BYTES: usize = 4 * 1024 * 1024;

pub struct Highlighting {
    pub syntaxes: SyntaxSet,
    themes: LazyThemeSet,
    pub theme_names: Vec<String>,
}

/// One colored run inside a line. Kept tiny because there is one per token.
#[derive(Clone, Copy)]
struct Span {
    len: u32,
    style: u16,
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
    text_hash: u64,
    /// Per line: hash of the line text and the end index of its spans in `spans`.
    lines: Vec<(u64, u32)>,
    spans: Vec<Span>,
    styles: Vec<Style>,
    checkpoints: Vec<(ParseState, HighlightState)>,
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
        self.text_hash = 0;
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
        let mut syntaxes = two_face::syntax::extra_newlines();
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
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;

        if text.len() > MAX_HIGHLIGHT_BYTES {
            cache.clear();
            cache.key = None;
            job.append(text, 0.0, TextFormat::simple(font, fg));
            return job;
        }

        let key = (syntax_name.to_string(), theme_name.to_string());
        if cache.key.as_ref() != Some(&key) {
            cache.clear();
            cache.key = Some(key);
        }
        let text_hash = hash_of(text);
        if cache.text_hash != text_hash || cache.lines.is_empty() != text.is_empty() {
            self.update_cache(cache, syntax_name, theme, text);
            cache.text_hash = text_hash;
        }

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

    /// Re-highlight the lines of `text` that changed since the cache was filled.
    fn update_cache(&self, cache: &mut DocHighlight, syntax_name: &str, theme: &Theme, text: &str) {
        let hashes: Vec<u64> = text.split_inclusive('\n').map(hash_of).collect();
        // First line that differs from what we highlighted last time.
        let first_changed = cache
            .lines
            .iter()
            .zip(&hashes)
            .position(|((old, _), new)| old != new)
            .unwrap_or(cache.lines.len().min(hashes.len()));
        if first_changed == hashes.len() && hashes.len() == cache.lines.len() {
            return;
        }

        let syntax = self
            .syntaxes
            .find_syntax_by_name(syntax_name)
            .unwrap_or_else(|| self.syntaxes.find_syntax_plain_text());
        let hl = SynHighlighter::new(theme);

        // Resume from the closest saved parser state at or before the change.
        let cp = (first_changed / CHECKPOINT_EVERY).min(cache.checkpoints.len().saturating_sub(1));
        let mut state = if cache.checkpoints.is_empty() {
            (ParseState::new(syntax), HighlightState::new(&hl, ScopeStack::new()))
        } else {
            cache.checkpoints[cp].clone()
        };
        let restart = if cache.checkpoints.is_empty() { 0 } else { cp * CHECKPOINT_EVERY };
        cache.checkpoints.truncate(cp);
        cache.lines.truncate(restart);
        let keep_spans = cache.lines.last().map_or(0, |l| l.1 as usize);
        cache.spans.truncate(keep_spans);

        for (i, line) in text.split_inclusive('\n').enumerate().skip(restart) {
            if i % CHECKPOINT_EVERY == 0 {
                cache.checkpoints.push(state.clone());
            }
            let ops = state.0.parse_line(line, &self.syntaxes).unwrap_or_default();
            let mut last: Option<Style> = None;
            for (style, _, range) in RangedHighlightIterator::new(&mut state.1, &ops, line, &hl) {
                let s = Style {
                    color: to_color(style.foreground),
                    italic: style.font_style.contains(FontStyle::ITALIC),
                    underline: style.font_style.contains(FontStyle::UNDERLINE),
                };
                if last == Some(s) {
                    if let Some(prev) = cache.spans.last_mut() {
                        prev.len += range.len() as u32;
                        continue;
                    }
                }
                let id = cache.style_id(s);
                cache.spans.push(Span { len: range.len() as u32, style: id });
                last = Some(s);
            }
            cache.lines.push((hashes[i], cache.spans.len() as u32));
        }
        cache.lines.shrink_to(cache.lines.len() + cache.lines.len() / 8 + 16);
        cache.spans.shrink_to(cache.spans.len() + cache.spans.len() / 8 + 64);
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
