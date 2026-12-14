//! Extensions: folders that add languages, grammars, color themes, snippets, language
//! servers and commands to Polyglot without changing Polyglot itself.
//!
//! Each extension is a folder in `~/.config/polyglot/extensions/<id>/` (or
//! `%APPDATA%\polyglot\extensions` on Windows) with an `extension.json` manifest:
//!
//! ```json
//! {
//!   "id": "gleam-tools",
//!   "name": "Gleam Tools",
//!   "version": "0.1.0",
//!   "description": "Gleam language support",
//!   "contributes": {
//!     "languages": [{ "id": "gleam", "name": "Gleam", "extensions": ["gleam"], "lineComment": "//" }],
//!     "grammars": ["syntaxes/gleam.sublime-syntax"],
//!     "themes": ["themes/Night.tmTheme"],
//!     "snippets": [{ "language": "gleam", "path": "snippets/gleam.json" }],
//!     "languageServers": [{ "languages": ["gleam"], "command": "gleam", "args": ["lsp"] }],
//!     "commands": [{ "title": "Gleam: Run", "run": "gleam run", "key": "Ctrl+Alt+R" }]
//!   }
//! }
//! ```
//!
//! Everything is declarative: Polyglot never loads code from an extension. Commands only
//! run when the user picks them (palette or shortcut), through the user's shell.

use eframe::egui::{Key, KeyboardShortcut, Modifiers};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, RwLock};

pub const MANIFEST: &str = "extension.json";

// ------------------------------------------------------------------ manifest

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub contributes: Contributes,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Contributes {
    pub languages: Vec<Language>,
    /// `.sublime-syntax` files, or folders of them, relative to the extension folder.
    pub grammars: Vec<String>,
    /// `.tmTheme` files, or folders of them.
    pub themes: Vec<String>,
    pub snippets: Vec<SnippetFile>,
    pub language_servers: Vec<Server>,
    pub commands: Vec<Command>,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Language {
    /// Language id used for language servers, snippets and commands (`"gleam"`).
    pub id: String,
    /// Name of the grammar that highlights it, as the grammar's `name:` says (`"Gleam"`).
    pub name: String,
    /// File extensions without the dot.
    pub extensions: Vec<String>,
    /// Whole file names (`"Justfile"`).
    pub filenames: Vec<String>,
    pub line_comment: Option<String>,
    pub block_comment: Option<(String, String)>,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct SnippetFile {
    /// Language id or grammar name, or `"*"` for every file.
    pub language: String,
    /// A snippets file in VS Code's format.
    pub path: String,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Server {
    /// Language ids this server handles.
    pub languages: Vec<String>,
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Deserialize, Clone, Copy, Default, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Output {
    /// Run in a new terminal tab.
    #[default]
    Terminal,
    /// Selection goes to stdin, stdout replaces it (whole file when nothing is selected).
    ReplaceSelection,
    /// The whole file goes to stdin, stdout replaces it (formatters).
    ReplaceDocument,
    /// Stdout is inserted at the cursor (stdin: selection, or the whole file).
    Insert,
    /// Stdout opens in a new untitled tab.
    NewFile,
    /// Stdout is shown in a message (stdin: selection, or the whole file).
    Message,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Command {
    pub title: String,
    /// Shell command line. `${file}`, `${fileDirname}`, `${fileBasename}`,
    /// `${fileBasenameNoExtension}`, `${fileExtname}`, `${workspaceFolder}`,
    /// `${lineNumber}`, `${selectedText}` and `${extensionPath}` are filled in.
    pub run: String,
    pub output: Output,
    /// `"workspace"` (default) or `"file"`: the folder the command runs in.
    pub cwd: String,
    /// Only offer the command for these languages (ids or grammar names).
    pub languages: Vec<String>,
    /// Keyboard shortcut such as `"Ctrl+Alt+R"` or `"Cmd+Shift+F"`.
    pub key: Option<String>,
    /// Save the file before running.
    pub save: bool,
}

// ------------------------------------------------------------------ loaded state

pub struct Extension {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub enabled: bool,
    /// Problems found while loading (bad JSON, missing files …), shown in the panel.
    pub problems: Vec<String>,
}

impl Extension {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    /// What it adds, for the panel (`"2 languages · 1 theme · 3 commands"`).
    pub fn summary(&self) -> String {
        let c = &self.manifest.contributes;
        let mut parts = vec![];
        let mut add = |n: usize, one: &str, many: &str| {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        };
        add(c.languages.len(), "language", "languages");
        add(c.grammars.len(), "grammar", "grammars");
        add(c.themes.len(), "theme", "themes");
        add(c.snippets.len(), "snippet file", "snippet files");
        add(c.language_servers.len(), "language server", "language servers");
        add(c.commands.len(), "command", "commands");
        if parts.is_empty() {
            "adds nothing yet".into()
        } else {
            parts.join(" · ")
        }
    }
}

#[derive(Clone, Debug)]
pub struct Snippet {
    pub name: String,
    pub prefix: String,
    pub body: String,
    pub description: String,
    /// Language id or grammar name, lowercase; `*` for all.
    pub language: String,
}

#[derive(Clone, Debug)]
pub struct ExtCommand {
    pub ext_name: String,
    pub ext_dir: PathBuf,
    pub cmd: Command,
    pub shortcut: Option<KeyboardShortcut>,
}

/// What other modules ask about while running (language detection, comments, servers).
/// Kept in a global so free functions like `lsp::language_id` can see it.
#[derive(Default)]
struct Index {
    by_ext: HashMap<String, usize>,
    by_filename: HashMap<String, usize>,
    by_grammar: HashMap<String, usize>,
    languages: Vec<LangInfo>,
    servers: HashMap<String, (String, Vec<String>)>,
}

struct LangInfo {
    id: &'static str,
    grammar: String,
    line: Option<&'static str>,
    block: Option<(&'static str, &'static str)>,
}

static INDEX: RwLock<Option<Arc<Index>>> = RwLock::new(None);

fn index() -> Option<Arc<Index>> {
    INDEX.read().ok().and_then(|g| g.clone())
}

/// Strings handed out as `&'static str` (language ids and comment tokens). Interned, so
/// reloading extensions doesn't leak a new copy each time.
fn intern(s: &str) -> &'static str {
    static POOL: RwLock<Vec<&'static str>> = RwLock::new(Vec::new());
    if let Some(found) = POOL.read().ok().and_then(|p| p.iter().find(|x| **x == s).copied()) {
        return found;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    if let Ok(mut p) = POOL.write() {
        p.push(leaked);
    }
    leaked
}

/// LSP language id and grammar name an extension gives this file, if any.
pub fn language_for(path: &Path) -> Option<(&'static str, String)> {
    let idx = index()?;
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let i = idx.by_filename.get(&name).or_else(|| {
        let ext = path.extension()?.to_string_lossy().to_lowercase();
        idx.by_ext.get(&ext)
    })?;
    let l = &idx.languages[*i];
    Some((l.id, l.grammar.clone()))
}

/// LSP language id for a grammar an extension declared.
pub fn language_for_grammar(grammar: &str) -> Option<&'static str> {
    let idx = index()?;
    idx.by_grammar.get(&grammar.to_lowercase()).map(|i| idx.languages[*i].id)
}

/// Comment tokens an extension declared for a grammar.
pub fn comments_for(grammar: &str) -> Option<(Option<&'static str>, Option<(&'static str, &'static str)>)> {
    let idx = index()?;
    let l = &idx.languages[*idx.by_grammar.get(&grammar.to_lowercase())?];
    if l.line.is_none() && l.block.is_none() {
        return None;
    }
    Some((l.line, l.block))
}

/// Language server an extension provides for a language id.
pub fn server_for(lang: &str) -> Option<(String, Vec<String>)> {
    index()?.servers.get(lang).cloned()
}

/// `~/.config/polyglot/extensions`.
pub fn extensions_dir() -> Option<PathBuf> {
    crate::highlight::user_syntax_dir().and_then(|d| d.parent().map(|p| p.join("extensions")))
}

#[derive(Default)]
pub struct Registry {
    pub list: Vec<Extension>,
    pub snippets: Vec<Snippet>,
    pub commands: Vec<ExtCommand>,
    /// Grammar files from enabled extensions.
    pub grammar_files: Vec<PathBuf>,
    /// Theme files from enabled extensions.
    pub theme_files: Vec<PathBuf>,
}

impl Registry {
    /// Read every extension in the extensions folder.
    pub fn load(disabled: &[String]) -> Self {
        match extensions_dir() {
            Some(dir) => Self::load_from(&dir, disabled),
            None => Self::default(),
        }
    }

    pub fn load_from(dir: &Path, disabled: &[String]) -> Self {
        let mut reg = Registry::default();
        let mut folders: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect())
            .unwrap_or_default();
        folders.retain(|p| !p.file_name().map(|n| n.to_string_lossy().starts_with('.')).unwrap_or(true));
        folders.sort();
        let mut idx = Index::default();
        for folder in folders {
            let mut ext = read_extension(&folder);
            if reg.list.iter().any(|e| e.id() == ext.id()) {
                ext.problems.push(format!("Another extension already uses the id \"{}\"; this one is skipped.", ext.id()));
                ext.enabled = false;
            } else {
                ext.enabled = ext.enabled && !disabled.iter().any(|d| d == ext.id());
            }
            if ext.enabled {
                reg.collect(&mut ext, &mut idx);
            }
            reg.list.push(ext);
        }
        reg.list.sort_by_key(|e| e.manifest.name.to_lowercase());
        if let Ok(mut g) = INDEX.write() {
            *g = Some(Arc::new(idx));
        }
        reg
    }

    /// Gather an enabled extension's contributions.
    fn collect(&mut self, ext: &mut Extension, idx: &mut Index) {
        let c = ext.manifest.contributes.clone();
        for l in &c.languages {
            if l.id.trim().is_empty() {
                ext.problems.push("A language has no \"id\".".into());
                continue;
            }
            let i = idx.languages.len();
            let grammar = if l.name.is_empty() { l.id.clone() } else { l.name.clone() };
            for e in &l.extensions {
                idx.by_ext.insert(e.trim_start_matches('.').to_lowercase(), i);
            }
            for f in &l.filenames {
                idx.by_filename.insert(f.to_lowercase(), i);
            }
            idx.by_grammar.insert(grammar.to_lowercase(), i);
            idx.languages.push(LangInfo {
                id: intern(&l.id),
                grammar,
                line: l.line_comment.as_deref().map(intern),
                block: l.block_comment.as_ref().map(|(a, b)| (intern(a), intern(b))),
            });
        }
        for g in &c.grammars {
            match files_with(&ext.dir.join(g), "sublime-syntax") {
                Ok(v) => self.grammar_files.extend(v),
                Err(e) => ext.problems.push(format!("Grammar {g}: {e}")),
            }
        }
        for t in &c.themes {
            match files_with(&ext.dir.join(t), "tmTheme") {
                Ok(v) => self.theme_files.extend(v),
                Err(e) => ext.problems.push(format!("Theme {t}: {e}")),
            }
        }
        for s in &c.snippets {
            match read_snippets(&ext.dir.join(&s.path), &s.language) {
                Ok(v) => self.snippets.extend(v),
                Err(e) => ext.problems.push(format!("Snippets {}: {e}", s.path)),
            }
        }
        for s in &c.language_servers {
            if s.command.trim().is_empty() {
                ext.problems.push("A language server has no \"command\".".into());
                continue;
            }
            for l in &s.languages {
                idx.servers.entry(l.clone()).or_insert_with(|| (resolve_command(&ext.dir, &s.command), s.args.clone()));
            }
        }
        for cmd in &c.commands {
            if cmd.title.trim().is_empty() || cmd.run.trim().is_empty() {
                ext.problems.push("A command needs a \"title\" and a \"run\".".into());
                continue;
            }
            let shortcut = match cmd.key.as_deref().map(parse_shortcut) {
                None => None,
                Some(Ok(s)) => Some(s),
                Some(Err(e)) => {
                    ext.problems.push(format!("Command \"{}\": {e}", cmd.title));
                    None
                }
            };
            self.commands.push(ExtCommand { ext_name: ext.manifest.name.clone(), ext_dir: ext.dir.clone(), cmd: cmd.clone(), shortcut });
        }
    }

    /// Snippets for a file, by its grammar name and LSP language id.
    pub fn snippets_for(&self, grammar: &str, lang: Option<&str>) -> Vec<&Snippet> {
        let g = grammar.to_lowercase();
        let l = lang.map(|l| l.to_lowercase());
        self.snippets.iter().filter(|s| s.language == "*" || s.language == g || Some(&s.language) == l.as_ref()).collect()
    }

    /// Whether a command applies to a file with this grammar / language id.
    pub fn applies(cmd: &Command, grammar: &str, lang: Option<&str>) -> bool {
        cmd.languages.is_empty()
            || cmd.languages.iter().any(|x| x.eq_ignore_ascii_case(grammar) || Some(x.as_str()) == lang || x == "*")
    }

    pub fn problem_count(&self) -> usize {
        self.list.iter().map(|e| e.problems.len()).sum()
    }
}

/// A server command given relative to the extension (`"./bin/server"`) points into its folder.
fn resolve_command(dir: &Path, cmd: &str) -> String {
    if cmd.starts_with("./") || cmd.starts_with(".\\") {
        dir.join(&cmd[2..]).to_string_lossy().into_owned()
    } else {
        cmd.to_string()
    }
}

fn read_extension(dir: &Path) -> Extension {
    let folder_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut ext = Extension { dir: dir.to_path_buf(), manifest: Manifest::default(), enabled: true, problems: vec![] };
    match std::fs::read_to_string(dir.join(MANIFEST)) {
        Err(_) => {
            ext.problems.push(format!("No {MANIFEST} in this folder."));
            ext.enabled = false;
        }
        Ok(s) => match serde_json::from_str::<Manifest>(&s) {
            Ok(m) => ext.manifest = m,
            Err(e) => {
                ext.problems.push(format!("{MANIFEST}: {e}"));
                ext.enabled = false;
            }
        },
    }
    if ext.manifest.id.trim().is_empty() {
        ext.manifest.id = folder_name.clone();
    }
    if ext.manifest.name.trim().is_empty() {
        ext.manifest.name = ext.manifest.id.clone();
    }
    ext
}

/// One file, or every file with that extension in a folder (recursively).
fn files_with(p: &Path, ext: &str) -> Result<Vec<PathBuf>, String> {
    if p.is_file() {
        return Ok(vec![p.to_path_buf()]);
    }
    if !p.is_dir() {
        return Err("file not found".into());
    }
    let mut out = vec![];
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).map_err(|e| e.to_string())?.filter_map(Result::ok) {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().map(|x| x.eq_ignore_ascii_case(ext)).unwrap_or(false) {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}
impl OneOrMany {
    fn list(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
struct RawSnippet {
    prefix: OneOrMany,
    body: OneOrMany,
    #[serde(default)]
    description: String,
}

/// A VS Code style snippets file: `{ "Name": { "prefix": "x", "body": ["…"], "description": "…" } }`.
pub fn read_snippets(path: &Path, language: &str) -> Result<Vec<Snippet>, String> {
    let s = std::fs::read_to_string(path).map_err(|_| "file not found".to_string())?;
    parse_snippets(&s, language)
}

pub fn parse_snippets(json: &str, language: &str) -> Result<Vec<Snippet>, String> {
    let raw: indexmap_like::Ordered<RawSnippet> = serde_json::from_str(&strip_json_comments(json)).map_err(|e| e.to_string())?;
    let mut out = vec![];
    for (name, r) in raw.0 {
        let body = r.body.list().join("\n");
        for prefix in r.prefix.list() {
            out.push(Snippet { name: name.clone(), prefix, body: body.clone(), description: r.description.clone(), language: language.to_lowercase() });
        }
    }
    Ok(out)
}

/// Keeps the order of a JSON object's keys (serde_json's map sorts them).
mod indexmap_like {
    use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
    pub struct Ordered<T>(pub Vec<(String, T)>);
    impl<'de, T: Deserialize<'de>> Deserialize<'de> for Ordered<T> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V<T>(std::marker::PhantomData<T>);
            impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
                type Value = Ordered<T>;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object of snippets")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
                    let mut v = vec![];
                    while let Some((k, x)) = m.next_entry::<String, T>()? {
                        v.push((k, x));
                    }
                    Ok(Ordered(v))
                }
            }
            d.deserialize_map(V(std::marker::PhantomData))
        }
    }
}

/// VS Code's snippet files are JSON with comments: drop `//` and `/* */` outside strings.
pub fn strip_json_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_str = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// `"Ctrl+Alt+R"`, `"Cmd+Shift+F"`, `"F5"`. `Cmd` means Cmd on macOS and Ctrl elsewhere.
pub fn parse_shortcut(s: &str) -> Result<KeyboardShortcut, String> {
    let mut m = Modifiers::NONE;
    let mut key = None;
    for part in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_lowercase().as_str() {
            "cmd" | "command" | "mod" | "super" | "meta" => m = m | Modifiers::COMMAND,
            "ctrl" | "control" => m = m | Modifiers::CTRL,
            "alt" | "option" | "opt" => m = m | Modifiers::ALT,
            "shift" => m = m | Modifiers::SHIFT,
            other => {
                let k = Key::from_name(part)
                    .or_else(|| Key::from_name(&other.to_uppercase()))
                    .or_else(|| {
                        let mut c = other.chars();
                        let first = c.next()?.to_uppercase().collect::<String>();
                        Key::from_name(&(first + c.as_str()))
                    });
                key = Some(k.ok_or_else(|| format!("unknown key \"{part}\" in shortcut \"{s}\""))?);
            }
        }
    }
    let key = key.ok_or_else(|| format!("shortcut \"{s}\" has no key"))?;
    Ok(KeyboardShortcut::new(m, key))
}

// ------------------------------------------------------------------ running commands

/// What a command is run with.
#[derive(Default, Clone)]
pub struct Vars {
    pub file: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub line: usize,
    pub selected: String,
}

/// Fill `${…}` variables into a command line.
pub fn expand(run: &str, v: &Vars, ext_dir: &Path) -> String {
    let s = |p: Option<&Path>| p.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let file = v.file.as_deref();
    let pairs: [(&str, String); 9] = [
        ("${file}", s(file)),
        ("${fileDirname}", s(file.and_then(|f| f.parent()))),
        ("${fileBasename}", file.and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
        ("${fileBasenameNoExtension}", file.and_then(|f| f.file_stem()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
        ("${fileExtname}", file.and_then(|f| f.extension()).map(|n| format!(".{}", n.to_string_lossy())).unwrap_or_default()),
        ("${workspaceFolder}", s(v.workspace.as_deref())),
        ("${lineNumber}", v.line.to_string()),
        ("${selectedText}", v.selected.clone()),
        ("${extensionPath}", s(Some(ext_dir))),
    ];
    let mut out = run.to_string();
    for (k, val) in pairs {
        out = out.replace(k, &val);
    }
    out
}

/// Folder a command runs in.
pub fn cwd_for(cmd: &Command, v: &Vars) -> Option<PathBuf> {
    let file_dir = v.file.as_deref().and_then(|f| f.parent()).map(Path::to_path_buf);
    if cmd.cwd == "file" {
        file_dir.or_else(|| v.workspace.clone())
    } else {
        v.workspace.clone().or(file_dir)
    }
}

pub struct JobResult {
    pub title: String,
    pub output: Output,
    pub result: Result<String, String>,
}

/// Run a command line through the shell on a background thread, with `input` on stdin.
pub fn run_captured(title: String, line: String, cwd: Option<PathBuf>, input: String, output: Output, ctx: eframe::egui::Context) -> Receiver<JobResult> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        use std::io::Write;
        use std::process::{Command as Proc, Stdio};
        let mut p = if cfg!(windows) {
            let mut c = Proc::new("cmd");
            c.args(["/C", &line]);
            c
        } else {
            let mut c = Proc::new(std::env::var("SHELL").unwrap_or_else(|_| "sh".into()));
            c.args(["-c", &line]);
            c
        };
        if let Some(d) = &cwd {
            p.current_dir(d);
        }
        p.env("PATH", std::env::join_paths(crate::lsp::search_dirs()).unwrap_or_default());
        let result = p
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Couldn't run the command: {e}"))
            .and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    // Write on another thread so a command that doesn't read stdin can't block us.
                    std::thread::spawn(move || {
                        let _ = stdin.write_all(input.as_bytes());
                    });
                }
                let out = child.wait_with_output().map_err(|e| e.to_string())?;
                if out.status.success() {
                    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                } else {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let code = out.status.code().map(|c| format!("exit code {c}")).unwrap_or_else(|| "stopped".into());
                    Err(if err.is_empty() { format!("Command failed ({code})") } else { format!("Command failed ({code}):\n{err}") })
                }
            });
        let _ = tx.send(JobResult { title, output, result });
        ctx.request_repaint();
    });
    rx
}

// ------------------------------------------------------------------ install, remove, create

/// Make a folder name or id safe for the file system.
pub fn slug(s: &str) -> String {
    let mut out: String = s
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' { c } else { '-' })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    out.trim_matches(|c| c == '-' || c == '.').to_string()
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.filter_map(Result::ok) {
        let name = e.file_name();
        if name == ".git" {
            continue;
        }
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_dir(&e.path(), &to.join(&name))?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), to.join(&name))?;
        }
    }
    Ok(())
}

/// Move a downloaded or copied extension (in `staged`) to its final folder, named by its id.
/// An installed extension with the same id is replaced (that's how updates work).
fn finish_install(staged: &Path, root: &Path) -> Result<String, String> {
    let ext = read_extension(staged);
    if !staged.join(MANIFEST).is_file() {
        let _ = std::fs::remove_dir_all(staged);
        return Err(format!("That isn't a Polyglot extension: there is no {MANIFEST} at its top level."));
    }
    if let Some(p) = ext.problems.first().filter(|_| !ext.enabled) {
        let _ = std::fs::remove_dir_all(staged);
        return Err(p.clone());
    }
    let id = slug(&ext.manifest.id);
    if id.is_empty() {
        let _ = std::fs::remove_dir_all(staged);
        return Err("The extension's id is empty.".into());
    }
    let dest = root.join(&id);
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|e| format!("Couldn't replace the installed version: {e}"))?;
    }
    std::fs::rename(staged, &dest).map_err(|e| e.to_string())?;
    Ok(ext.manifest.name)
}

fn staging_dir(root: &Path) -> PathBuf {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    root.join(format!(".installing-{n}"))
}

/// Copy an extension folder into the extensions folder.
pub fn install_from_folder(src: &Path) -> Result<String, String> {
    let root = extensions_dir().ok_or("No config folder on this system")?;
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    if src.starts_with(&root) {
        return Err("That folder is already in the extensions folder.".into());
    }
    let staged = staging_dir(&root);
    copy_dir(src, &staged).map_err(|e| {
        let _ = std::fs::remove_dir_all(&staged);
        format!("Couldn't copy the folder: {e}")
    })?;
    finish_install(&staged, &root)
}

/// Clone a Git repository into the extensions folder, on a background thread.
pub fn install_from_git(url: String, ctx: eframe::egui::Context) -> Receiver<Result<String, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let res = (|| {
            let root = extensions_dir().ok_or("No config folder on this system")?;
            std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
            let staged = staging_dir(&root);
            let out = std::process::Command::new("git")
                .args(["clone", "--depth", "1", "--quiet", "--", &url])
                .arg(&staged)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .map_err(|e| format!("Couldn't run git: {e}"))?;
            if !out.status.success() {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(format!("git clone failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            let _ = std::fs::remove_dir_all(staged.join(".git"));
            finish_install(&staged, &root)
        })();
        let _ = tx.send(res);
        ctx.request_repaint();
    });
    rx
}

pub fn uninstall(dir: &Path) -> Result<(), String> {
    let root = extensions_dir().ok_or("No config folder on this system")?;
    if !dir.starts_with(&root) || dir == root {
        return Err("Not in the extensions folder".into());
    }
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

/// Start a new extension from a template, with one example of each kind. Returns its manifest.
pub fn scaffold(name: &str) -> Result<PathBuf, String> {
    let root = extensions_dir().ok_or("No config folder on this system")?;
    let id = slug(name);
    if id.is_empty() {
        return Err("Give the extension a name.".into());
    }
    let dir = root.join(&id);
    if dir.exists() {
        return Err(format!("An extension folder named \"{id}\" already exists."));
    }
    std::fs::create_dir_all(dir.join("snippets")).map_err(|e| e.to_string())?;
    let manifest = serde_json::json!({
        "id": id,
        "name": name.trim(),
        "version": "0.1.0",
        "description": "Describe what this extension adds.",
        "author": "",
        "contributes": {
            "languages": [],
            "grammars": [],
            "themes": [],
            "snippets": [{ "language": "*", "path": "snippets/all.json" }],
            "languageServers": [],
            "commands": [
                { "title": format!("{}: Say Hello", name.trim()), "run": "echo Hello from ${fileBasename}", "output": "message" },
                { "title": format!("{}: Sort Lines", name.trim()), "run": "sort", "output": "replaceSelection" }
            ]
        }
    });
    let text = serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n";
    std::fs::write(dir.join(MANIFEST), text).map_err(|e| e.to_string())?;
    let snippets = r#"{
  // Type the prefix and pick the suggestion. $1, $2 are tab stops, $0 is where the cursor ends.
  "TODO comment": {
    "prefix": "todo",
    "body": "TODO(${1:name}): $0",
    "description": "A TODO note"
  }
}
"#;
    std::fs::write(dir.join("snippets/all.json"), snippets).map_err(|e| e.to_string())?;
    let readme = format!(
        "# {}\n\nA Polyglot extension. Edit `extension.json`, then run **Extensions: Reload** from the command palette.\n\nSee `docs/extensions.md` in the Polyglot repository for every field.\n",
        name.trim()
    );
    std::fs::write(dir.join("README.md"), readme).map_err(|e| e.to_string())?;
    Ok(dir.join(MANIFEST))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("polyglot-ext-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn shortcuts_parse() {
        let s = parse_shortcut("Ctrl+Alt+R").unwrap();
        assert_eq!(s.logical_key, Key::R);
        assert!(s.modifiers.ctrl && s.modifiers.alt && !s.modifiers.shift);
        assert_eq!(parse_shortcut("cmd+shift+f").unwrap().modifiers, Modifiers::COMMAND | Modifiers::SHIFT);
        assert_eq!(parse_shortcut("F5").unwrap().logical_key, Key::F5);
        assert!(parse_shortcut("Ctrl+Nope").is_err());
        assert!(parse_shortcut("Ctrl").is_err());
    }

    #[test]
    fn snippets_parse_with_comments_and_order() {
        let json = r#"{
            // a comment
            "Main": { "prefix": ["main", "fnmain"], "body": ["fn main() {", "\t$0", "}"], "description": "entry // not a comment" },
            /* block */
            "Print": { "prefix": "pr", "body": "println!(\"$1\");" }
        }"#;
        let v = parse_snippets(json, "Rust").unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].prefix, "main");
        assert_eq!(v[1].prefix, "fnmain");
        assert_eq!(v[0].body, "fn main() {\n\t$0\n}");
        assert_eq!(v[0].description, "entry // not a comment");
        assert_eq!(v[2].name, "Print");
        assert_eq!(v[2].language, "rust");
    }

    #[test]
    fn expands_variables() {
        let v = Vars { file: Some(PathBuf::from("/w/src/main.rs")), workspace: Some(PathBuf::from("/w")), line: 7, selected: "x".into() };
        let out = expand("cd ${workspaceFolder} && run ${file} ${fileBasenameNoExtension}${fileExtname} ${lineNumber} ${selectedText} ${fileDirname}", &v, Path::new("/e"));
        assert_eq!(out, "cd /w && run /w/src/main.rs main.rs 7 x /w/src");
        let c = Command { cwd: "file".into(), ..Default::default() };
        assert_eq!(cwd_for(&c, &v), Some(PathBuf::from("/w/src")));
        assert_eq!(cwd_for(&Command::default(), &v), Some(PathBuf::from("/w")));
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("  My Cool Ext!! "), "my-cool-ext");
        assert_eq!(slug("acme.tools"), "acme.tools");
    }

    /// Loading sets the global index, so tests that load run one at a time.
    static LOAD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn example_extensions_load_and_highlight() {
        let _g = LOAD.lock().unwrap_or_else(|e| e.into_inner());
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/extensions");
        let reg = Registry::load_from(&root, &[]);
        for e in &reg.list {
            assert!(e.enabled && e.problems.is_empty(), "{}: {:?}", e.id(), e.problems);
        }
        assert!(reg.commands.iter().any(|c| c.cmd.title == "Gleam: Run Project" && c.shortcut.is_some()));
        assert_eq!(reg.snippets_for("Plain Text", None).len(), 2); // text-tools' "*" snippets
        let h = crate::highlight::Highlighting::with_extensions(&reg.grammar_files, &reg.theme_files);
        assert!(h.problems.is_empty(), "{:?}", h.problems);
        assert_eq!(h.detect(Some(Path::new("src/app.gleam")), ""), "Gleam");
        assert_eq!(crate::lsp::language_id(Path::new("src/app.gleam"), "Gleam"), Some("gleam"));
        assert_eq!(server_for("gleam").map(|s| s.0), Some("gleam".to_string()));
    }

    #[test]
    fn loads_a_folder_of_extensions() {
        let _g = LOAD.lock().unwrap_or_else(|e| e.into_inner());
        let root = tmp("load");
        let a = root.join("gleam");
        std::fs::create_dir_all(a.join("snippets")).unwrap();
        std::fs::create_dir_all(a.join("syntaxes")).unwrap();
        std::fs::write(a.join("syntaxes/gleam.sublime-syntax"), "%YAML 1.2\n---\nname: Gleam\nfile_extensions: [gleam]\nscope: source.gleam\ncontexts:\n  main: []\n").unwrap();
        std::fs::write(a.join("snippets/g.json"), r#"{"Fn": {"prefix": "fn", "body": "fn $1() {\n  $0\n}"}}"#).unwrap();
        std::fs::write(
            a.join(MANIFEST),
            r#"{
              "id": "gleam", "name": "Gleam Tools", "version": "1.0.0",
              "contributes": {
                "languages": [{ "id": "gleam", "name": "Gleam", "extensions": ["gleam"], "lineComment": "//" }],
                "grammars": ["syntaxes"],
                "snippets": [{ "language": "gleam", "path": "snippets/g.json" }],
                "languageServers": [{ "languages": ["gleam"], "command": "gleam", "args": ["lsp"] }],
                "commands": [{ "title": "Gleam: Run", "run": "gleam run", "key": "Ctrl+Alt+R" }, { "title": "Broken", "run": "x", "key": "Ctrl+Zap" }]
              }
            }"#,
        )
        .unwrap();
        // A folder that isn't an extension, one that's broken, and one that's turned off.
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::create_dir_all(root.join("bad")).unwrap();
        std::fs::write(root.join("bad").join(MANIFEST), "{ nope").unwrap();
        std::fs::create_dir_all(root.join("off")).unwrap();
        std::fs::write(root.join("off").join(MANIFEST), r#"{"id":"off","contributes":{"commands":[{"title":"Off","run":"x"}]}}"#).unwrap();

        let reg = Registry::load_from(&root, &["off".to_string()]);
        assert_eq!(reg.list.len(), 4);
        let g = reg.list.iter().find(|e| e.id() == "gleam").unwrap();
        assert!(g.enabled);
        assert_eq!(g.problems.len(), 1, "{:?}", g.problems); // the bad shortcut
        assert!(!reg.list.iter().find(|e| e.id() == "bad").unwrap().enabled);
        assert!(!reg.list.iter().find(|e| e.id() == "empty").unwrap().enabled);
        assert!(!reg.list.iter().find(|e| e.id() == "off").unwrap().enabled);
        assert_eq!(reg.commands.len(), 2);
        assert!(reg.commands[0].shortcut.is_some());
        assert_eq!(reg.grammar_files.len(), 1);
        assert_eq!(reg.snippets_for("Gleam", Some("gleam")).len(), 1);
        assert_eq!(reg.snippets_for("Rust", Some("rust")).len(), 0);

        assert_eq!(language_for(Path::new("/x/app.gleam")), Some(("gleam", "Gleam".to_string())));
        assert_eq!(language_for_grammar("gleam"), Some("gleam"));
        assert_eq!(comments_for("Gleam"), Some((Some("//"), None)));
        assert_eq!(server_for("gleam"), Some(("gleam".to_string(), vec!["lsp".to_string()])));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn captured_commands_get_stdin() {
        if cfg!(windows) {
            return;
        }
        let ctx = eframe::egui::Context::default();
        let rx = run_captured("t".into(), "tr a-z A-Z".into(), None, "hello".into(), Output::ReplaceSelection, ctx.clone());
        assert_eq!(rx.recv().unwrap().result.unwrap(), "HELLO");
        let rx = run_captured("t".into(), "echo oops >&2; exit 3".into(), None, String::new(), Output::Message, ctx);
        let err = rx.recv().unwrap().result.unwrap_err();
        assert!(err.contains("exit code 3") && err.contains("oops"), "{err}");
    }
}
