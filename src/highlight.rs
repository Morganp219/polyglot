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
                        let spans = RangedHighlightIterator::new(&mut state.1, &ops, line, &hl)
                            .map(|(style, _, range)| Span {
                                len: range.len(),
                                color: to_color(style.foreground),
                                italic: style.font_style.contains(FontStyle::ITALIC),
                                underline: style.font_style.contains(FontStyle::UNDERLINE),
                            })
                            .collect();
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
