//! Language Server Protocol client: completions, go to definition, hover and diagnostics.
//!
//! Servers are found on the machine (PATH plus the usual install folders) and started
//! lazily, the first time a file of their language is opened, one per (server, project
//! root). A server whose last file closes is shut down again, so memory stays low.
//!
//! Each server gets a reader and a writer thread; everything else happens on the UI
//! thread in [`Lsp::poll`], which never blocks.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};

use serde::Deserialize;
use serde_json::{json, Value};

/// Files bigger than this are not sent to language servers.
pub const MAX_LSP_BYTES: usize = 4 * 1024 * 1024;

// ------------------------------------------------------------------ positions

/// How the server counts columns (negotiated at startup; UTF-16 is the LSP default).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Enc {
    Utf8,
    Utf16,
    Utf32,
}

impl Enc {
    fn units(self, c: char) -> u32 {
        match self {
            Enc::Utf8 => c.len_utf8() as u32,
            Enc::Utf16 => c.len_utf16() as u32,
            Enc::Utf32 => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Pos {
    pub line: u32,
    pub character: u32,
}

impl Pos {
    fn from_json(v: &Value) -> Option<Pos> {
        Some(Pos { line: v.get("line")?.as_u64()? as u32, character: v.get("character")?.as_u64()? as u32 })
    }
    fn json(self) -> Value {
        json!({ "line": self.line, "character": self.character })
    }
}

pub type Range = (Pos, Pos);

fn range_from_json(v: &Value) -> Option<Range> {
    Some((Pos::from_json(v.get("start")?)?, Pos::from_json(v.get("end")?)?))
}

/// Line starts of a text, for converting between egui's char indices and LSP positions.
pub struct LineIndex {
    /// (byte offset, char offset) of each line start.
    starts: Vec<(usize, usize)>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![(0, 0)];
        let mut ci = 0;
        for (bi, c) in text.char_indices() {
            ci += 1;
            if c == '\n' {
                starts.push((bi + 1, ci));
            }
        }
        Self { starts }
    }

    /// Char index of an LSP position (clamped to the text).
    pub fn to_char(&self, text: &str, p: Pos, enc: Enc) -> usize {
        let line = (p.line as usize).min(self.starts.len() - 1);
        let (b0, c0) = self.starts[line];
        let b1 = self.starts.get(line + 1).map(|s| s.0 - 1).unwrap_or(text.len());
        let mut units = 0;
        let mut n = 0;
        for c in text[b0..b1].chars() {
            if units >= p.character {
                break;
            }
            units += enc.units(c);
            n += 1;
        }
        c0 + n
    }

    /// LSP position of a char index.
    pub fn to_pos(&self, text: &str, ci: usize, enc: Enc) -> Pos {
        let line = match self.starts.binary_search_by(|s| s.1.cmp(&ci)) {
            Ok(l) => l,
            Err(l) => l - 1,
        };
        let (b0, c0) = self.starts[line];
        let character = text[b0..].chars().take(ci - c0).map(|c| enc.units(c)).sum();
        Pos { line: line as u32, character }
    }

    /// Char index of the end of the line containing `ci` (before its newline).
    pub fn line_end(&self, ci: usize, total_chars: usize) -> usize {
        let line = match self.starts.binary_search_by(|s| s.1.cmp(&ci)) {
            Ok(l) => l,
            Err(l) => l - 1,
        };
        self.starts.get(line + 1).map(|s| s.1 - 1).unwrap_or(total_chars)
    }
}

// ------------------------------------------------------------------ URIs

pub fn path_to_uri(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !s.starts_with('/') {
        out.push('/'); // Windows drive letter
    }
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let mut s = String::from_utf8(out).ok()?;
    // file:///C:/x -> C:/x
    if s.len() > 3 && s.as_bytes()[0] == b'/' && s.as_bytes()[2] == b':' {
        s.remove(0);
    }
    Some(PathBuf::from(s))
}

// ------------------------------------------------------------------ languages and servers

/// LSP language id for a file, from its extension (or name), falling back to the syntax name.
pub fn language_id(path: &Path, syntax: &str) -> Option<&'static str> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name == "dockerfile" || name.starts_with("dockerfile.") {
        return Some("dockerfile");
    }
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let by_ext = match ext.as_str() {
        "rs" => "rust",
        "py" | "pyi" | "pyw" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "inl" => "cpp",
        "m" => "objective-c",
        "mm" => "objective-cpp",
        "swift" => "swift",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" | "rake" | "gemspec" => "ruby",
        "lua" => "lua",
        "zig" | "zon" => "zig",
        "hs" | "lhs" => "haskell",
        "cs" => "csharp",
        "php" => "php",
        "sh" | "bash" | "zsh" => "shellscript",
        "ex" | "exs" => "elixir",
        "ml" | "mli" => "ocaml",
        "dart" => "dart",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "json" => "json",
        "jsonc" => "jsonc",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "toml" => "toml",
        "tf" | "tfvars" => "terraform",
        "scala" | "sc" | "sbt" => "scala",
        "nix" => "nix",
        "vue" => "vue",
        "svelte" => "svelte",
        "gleam" => "gleam",
        "erl" | "hrl" => "erlang",
        "elm" => "elm",
        "clj" | "cljs" | "cljc" | "edn" => "clojure",
        "jl" => "julia",
        "r" => "r",
        "sql" => "sql",
        "tex" | "bib" => "latex",
        "typ" => "typst",
        "proto" => "proto",
        "cmake" => "cmake",
        "fs" | "fsx" | "fsi" => "fsharp",
        "v" | "sv" | "svh" => "verilog",
        "astro" => "astro",
        "odin" => "odin",
        "nim" => "nim",
        "cr" => "crystal",
        "graphql" | "gql" => "graphql",
        _ => "",
    };
    if !by_ext.is_empty() {
        return Some(by_ext);
    }
    if name == "cmakelists.txt" {
        return Some("cmake");
    }
    Some(match syntax {
        "Rust" => "rust",
        "Python" => "python",
        "Go" => "go",
        "C" => "c",
        "C++" => "cpp",
        "Swift" => "swift",
        "Ruby" => "ruby",
        "Bourne Again Shell (bash)" => "shellscript",
        _ => return None,
    })
}

struct Candidate {
    bin: &'static str,
    args: &'static [&'static str],
    /// Run `bin --version` first: rustup installs a `rust-analyzer` shim that fails
    /// when the component isn't installed.
    probe: bool,
}

const fn c(bin: &'static str, args: &'static [&'static str]) -> Candidate {
    Candidate { bin, args, probe: false }
}

/// Known servers per language, best first.
fn candidates(lang: &str) -> &'static [Candidate] {
    const RUST: &[Candidate] = &[Candidate { bin: "rust-analyzer", args: &[], probe: true }];
    const PYTHON: &[Candidate] = &[
        c("basedpyright-langserver", &["--stdio"]),
        c("pyright-langserver", &["--stdio"]),
        c("pylsp", &[]),
        c("jedi-language-server", &[]),
        c("ruff", &["server"]),
    ];
    const TS: &[Candidate] = &[c("typescript-language-server", &["--stdio"]), c("vtsls", &["--stdio"]), c("deno", &["lsp"])];
    const GO: &[Candidate] = &[c("gopls", &[])];
    const CLANG: &[Candidate] = &[c("clangd", &[]), c("ccls", &[])];
    const SWIFT: &[Candidate] = &[c("sourcekit-lsp", &[])];
    const JAVA: &[Candidate] = &[c("jdtls", &[])];
    const KOTLIN: &[Candidate] = &[c("kotlin-lsp", &["--stdio"]), c("kotlin-language-server", &[])];
    const RUBY: &[Candidate] = &[c("ruby-lsp", &[]), c("solargraph", &["stdio"])];
    const LUA: &[Candidate] = &[c("lua-language-server", &[])];
    const ZIG: &[Candidate] = &[c("zls", &[])];
    const HASKELL: &[Candidate] = &[c("haskell-language-server-wrapper", &["--lsp"]), c("haskell-language-server", &["--lsp"])];
    const CSHARP: &[Candidate] = &[c("csharp-ls", &[]), c("OmniSharp", &["-lsp"]), c("omnisharp", &["-lsp"])];
    const PHP: &[Candidate] = &[c("intelephense", &["--stdio"]), c("phpactor", &["language-server"])];
    const SHELL: &[Candidate] = &[c("bash-language-server", &["start"])];
    const ELIXIR: &[Candidate] = &[c("elixir-ls", &[]), c("language_server.sh", &[]), c("lexical", &[])];
    const OCAML: &[Candidate] = &[c("ocamllsp", &[])];
    const DART: &[Candidate] = &[c("dart", &["language-server", "--protocol=lsp"])];
    const HTML: &[Candidate] = &[c("vscode-html-language-server", &["--stdio"])];
    const CSS: &[Candidate] = &[c("vscode-css-language-server", &["--stdio"])];
    const JSON: &[Candidate] = &[c("vscode-json-language-server", &["--stdio"])];
    const YAML: &[Candidate] = &[c("yaml-language-server", &["--stdio"])];
    const MARKDOWN: &[Candidate] = &[c("marksman", &["server"])];
    const TOML: &[Candidate] = &[c("taplo", &["lsp", "stdio"]), c("tombi", &["lsp"])];
    const TERRAFORM: &[Candidate] = &[c("terraform-ls", &["serve"])];
    const SCALA: &[Candidate] = &[c("metals", &[])];
    const NIX: &[Candidate] = &[c("nixd", &[]), c("nil", &[])];
    const DOCKER: &[Candidate] = &[c("docker-langserver", &["--stdio"])];
    const VUE: &[Candidate] = &[c("vue-language-server", &["--stdio"])];
    const SVELTE: &[Candidate] = &[c("svelteserver", &["--stdio"])];
    const GLEAM: &[Candidate] = &[c("gleam", &["lsp"])];
    const ERLANG: &[Candidate] = &[c("elp", &["server"]), c("erlang_ls", &[])];
    const ELM: &[Candidate] = &[c("elm-language-server", &[])];
    const CLOJURE: &[Candidate] = &[c("clojure-lsp", &[])];
    const LATEX: &[Candidate] = &[c("texlab", &[])];
    const TYPST: &[Candidate] = &[c("tinymist", &[])];
    const PROTO: &[Candidate] = &[c("buf", &["lsp", "serve"])];
    const CMAKE: &[Candidate] = &[c("neocmakelsp", &["--stdio"]), c("cmake-language-server", &[])];
    const FSHARP: &[Candidate] = &[c("fsautocomplete", &[])];
    const VERILOG: &[Candidate] = &[c("verible-verilog-ls", &[])];
    const ASTRO: &[Candidate] = &[c("astro-ls", &["--stdio"])];
    const ODIN: &[Candidate] = &[c("ols", &[])];
    const NIM: &[Candidate] = &[c("nimlangserver", &[])];
    const CRYSTAL: &[Candidate] = &[c("crystalline", &[])];
    const SQL: &[Candidate] = &[c("sqls", &[])];
    const GRAPHQL: &[Candidate] = &[c("graphql-lsp", &["server", "-m", "stream"])];
    const JULIA: &[Candidate] = &[];
    match lang {
        "rust" => RUST,
        "python" => PYTHON,
        "javascript" | "javascriptreact" | "typescript" | "typescriptreact" => TS,
        "go" => GO,
        "c" | "cpp" | "objective-c" | "objective-cpp" => CLANG,
        "swift" => SWIFT,
        "java" => JAVA,
        "kotlin" => KOTLIN,
        "ruby" => RUBY,
        "lua" => LUA,
        "zig" => ZIG,
        "haskell" => HASKELL,
        "csharp" => CSHARP,
        "php" => PHP,
        "shellscript" => SHELL,
        "elixir" => ELIXIR,
        "ocaml" => OCAML,
        "dart" => DART,
        "html" => HTML,
        "css" | "scss" | "less" => CSS,
        "json" | "jsonc" => JSON,
        "yaml" => YAML,
        "markdown" => MARKDOWN,
        "toml" => TOML,
        "terraform" => TERRAFORM,
        "scala" => SCALA,
        "nix" => NIX,
        "dockerfile" => DOCKER,
        "vue" => VUE,
        "svelte" => SVELTE,
        "gleam" => GLEAM,
        "erlang" => ERLANG,
        "elm" => ELM,
        "clojure" => CLOJURE,
        "latex" => LATEX,
        "typst" => TYPST,
        "proto" => PROTO,
        "cmake" => CMAKE,
        "fsharp" => FSHARP,
        "verilog" => VERILOG,
        "astro" => ASTRO,
        "odin" => ODIN,
        "nim" => NIM,
        "crystal" => CRYSTAL,
        "sql" => SQL,
        "graphql" => GRAPHQL,
        _ => JULIA,
    }
}

/// Files that mark a project root for a language.
fn root_markers(lang: &str) -> &'static [&'static str] {
    match lang {
        "rust" => &["Cargo.toml"],
        "python" => &["pyproject.toml", "setup.py", "setup.cfg", "pyrightconfig.json", "requirements.txt"],
        "javascript" | "javascriptreact" | "typescript" | "typescriptreact" | "vue" | "svelte" | "astro" => &["tsconfig.json", "jsconfig.json", "package.json"],
        "go" => &["go.work", "go.mod"],
        "c" | "cpp" | "objective-c" | "objective-cpp" => &["compile_commands.json", "compile_flags.txt", ".clangd", "CMakeLists.txt"],
        "swift" => &["Package.swift"],
        "java" | "kotlin" => &["pom.xml", "build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"],
        "ruby" => &["Gemfile"],
        "zig" => &["build.zig"],
        "haskell" => &["stack.yaml", "cabal.project", "package.yaml"],
        "elixir" => &["mix.exs"],
        "dart" => &["pubspec.yaml"],
        "scala" => &["build.sbt", "build.sc"],
        "gleam" => &["gleam.toml"],
        "ocaml" => &["dune-project"],
        "php" => &["composer.json"],
        "csharp" | "fsharp" => &[".sln", ".csproj", ".fsproj"],
        _ => &[],
    }
}

/// Project root for a file: the outermost folder inside the workspace with a project
/// marker; the workspace itself; or, for loose files, the nearest marker or the folder.
fn find_root(path: &Path, lang: &str, workspace: Option<&Path>) -> PathBuf {
    let markers = root_markers(lang);
    let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    // ".sln", ".csproj" etc. mean "any file with that extension".
    let is_ext = |m: &str| m == ".sln" || (m.starts_with('.') && m.ends_with("proj"));
    let has_marker = |d: &Path| markers.iter().any(|m| if is_ext(m) { dir_has_ext(d, &m[1..]) } else { d.join(m).exists() });
    if let Some(ws) = workspace.filter(|ws| path.starts_with(ws)) {
        let mut best = None;
        let mut d = Some(dir.as_path());
        while let Some(p) = d {
            if !p.starts_with(ws) {
                break;
            }
            if has_marker(p) {
                best = Some(p.to_path_buf());
            }
            d = p.parent();
        }
        return best.unwrap_or_else(|| ws.to_path_buf());
    }
    let mut d = Some(dir.as_path());
    while let Some(p) = d {
        if has_marker(p) || p.join(".git").exists() {
            return p.to_path_buf();
        }
        d = p.parent();
    }
    dir
}

fn dir_has_ext(d: &Path, ext: &str) -> bool {
    std::fs::read_dir(d)
        .map(|rd| rd.filter_map(Result::ok).any(|e| e.path().extension().map(|x| x == ext).unwrap_or(false)))
        .unwrap_or(false)
}

/// Folders searched for servers: PATH plus where package managers usually put them,
/// because apps started from the Finder don't get the shell's PATH.
pub fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for sub in [
            ".cargo/bin", ".local/bin", "go/bin", ".npm-global/bin", ".bun/bin", ".deno/bin", ".volta/bin",
            ".ghcup/bin", ".dotnet/tools", ".nix-profile/bin", ".local/share/pnpm", "Library/pnpm", ".yarn/bin",
            ".config/yarn/global/node_modules/.bin", ".pub-cache/bin", ".rbenv/shims", ".asdf/shims",
            ".local/share/mise/shims", ".juliaup/bin", ".elan/bin", "bin",
        ] {
            dirs.push(home.join(sub));
        }
        // nvm: every installed node version
        if let Ok(rd) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            for e in rd.filter_map(Result::ok) {
                dirs.push(e.path().join("bin"));
            }
        }
    }
    for d in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin", "/opt/local/bin", "/usr/bin", "/bin", "/snap/bin", "/opt/homebrew/opt/llvm/bin", "/usr/local/opt/llvm/bin"] {
        dirs.push(PathBuf::from(d));
    }
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

fn which(bin: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) { vec![format!("{bin}.exe"), format!("{bin}.cmd"), bin.to_string()] } else { vec![bin.to_string()] };
    for d in dirs {
        for n in &names {
            let p = d.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct ServerSpec {
    pub name: String,
    pub cmd: PathBuf,
    pub args: Vec<String>,
}

/// One entry of `~/.config/polyglot/lsp.json`, e.g.
/// `{ "python": { "command": "pylsp" }, "markdown": false }`.
#[derive(Deserialize)]
#[serde(untagged)]
enum UserEntry {
    Off(bool),
    Server { command: String, #[serde(default)] args: Vec<String> },
}

pub fn config_path() -> Option<PathBuf> {
    crate::highlight::user_syntax_dir().and_then(|d| d.parent().map(|p| p.join("lsp.json")))
}

fn load_user_config() -> HashMap<String, Option<(String, Vec<String>)>> {
    let Some(p) = config_path() else { return HashMap::new() };
    let Ok(s) = std::fs::read_to_string(p) else { return HashMap::new() };
    let raw: HashMap<String, UserEntry> = serde_json::from_str(&s).unwrap_or_default();
    raw.into_iter()
        .filter_map(|(k, v)| match v {
            UserEntry::Off(true) => None, // "rust": true just means "use the default"
            UserEntry::Off(false) => Some((k, None)),
            UserEntry::Server { command, args } => Some((k, Some((command, args)))),
        })
        .collect()
}

// ------------------------------------------------------------------ results handed to the UI

#[derive(Clone, Debug)]
pub struct Diag {
    pub range: Range,
    /// 1 error, 2 warning, 3 info, 4 hint
    pub severity: u8,
    pub message: String,
    pub source: String,
}

#[derive(Clone, Debug)]
pub struct CompletionItem {
    pub label: String,
    pub detail: String,
    pub kind: u8,
    pub filter: String,
    pub sort: String,
    pub insert: String,
    pub snippet: bool,
    pub edit: Option<(Range, String)>,
    pub additional: Vec<(Range, String)>,
    pub preselect: bool,
}

pub enum Event {
    Completion { path: PathBuf, at: usize, items: Vec<CompletionItem>, incomplete: bool, enc: Enc },
    Definition { locations: Vec<(PathBuf, Pos)>, enc: Enc },
    Hover { path: PathBuf, at: usize, text: String },
    Message(String),
}

enum Req {
    Initialize,
    Completion { path: PathBuf, at: usize },
    Definition,
    Hover { path: PathBuf, at: usize },
}

enum Incoming {
    Msg(usize, Value),
    Exit(usize),
}

// ------------------------------------------------------------------ servers

struct Server {
    spec: ServerSpec,
    root: PathBuf,
    child: Option<Child>,
    out: Sender<Vec<u8>>,
    next_id: i64,
    ready: bool,
    queue: Vec<Value>,
    enc: Enc,
    triggers: Vec<char>,
    progress: HashMap<String, String>,
    has_hover: bool,
    has_definition: bool,
    has_completion: bool,
}

impl Server {
    fn write(&mut self, msg: Value) {
        if !self.ready && msg.get("method").and_then(|m| m.as_str()) != Some("initialize") && msg.get("result").is_none() {
            self.queue.push(msg);
            return;
        }
        let _ = self.out.send(serde_json::to_vec(&msg).unwrap_or_default());
    }
}

struct OpenDoc {
    server: usize,
    lang: &'static str,
    version: i32,
    hash: u64,
}

pub struct Lsp {
    ctx: eframe::egui::Context,
    tx: Sender<Incoming>,
    rx: Receiver<Incoming>,
    servers: HashMap<usize, Server>,
    next_server: usize,
    docs: HashMap<PathBuf, OpenDoc>,
    pending: HashMap<(usize, i64), Req>,
    detected: HashMap<&'static str, Option<ServerSpec>>,
    failed: HashSet<(PathBuf, PathBuf)>,
    dirs: Vec<PathBuf>,
    user: HashMap<String, Option<(String, Vec<String>)>>,
    pub diags: HashMap<PathBuf, Vec<Diag>>,
    pub diag_epoch: u64,
}

impl Drop for Lsp {
    fn drop(&mut self) {
        for (_, s) in self.servers.drain() {
            if let Some(mut c) = s.child {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

impl Lsp {
    pub fn new(ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = channel();
        Self {
            ctx,
            tx,
            rx,
            servers: HashMap::new(),
            next_server: 1,
            docs: HashMap::new(),
            pending: HashMap::new(),
            detected: HashMap::new(),
            failed: HashSet::new(),
            dirs: search_dirs(),
            user: load_user_config(),
            diags: HashMap::new(),
            diag_epoch: 0,
        }
    }

    /// The server that would handle a language, if one is installed (cached).
    pub fn spec_for(&mut self, lang: &'static str) -> Option<ServerSpec> {
        if let Some(s) = self.detected.get(lang) {
            return s.clone();
        }
        let found = self.detect(lang);
        self.detected.insert(lang, found.clone());
        found
    }

    fn detect(&self, lang: &str) -> Option<ServerSpec> {
        if let Some(entry) = self.user.get(lang) {
            let (cmd, args) = entry.as_ref()?;
            let path = if Path::new(cmd).is_absolute() { Some(PathBuf::from(cmd)) } else { which(cmd, &self.dirs) };
            return path.map(|p| ServerSpec { name: cmd.rsplit('/').next().unwrap_or(cmd).to_string(), cmd: p, args: args.clone() });
        }
        for cand in candidates(lang) {
            let mut path = which(cand.bin, &self.dirs);
            if path.is_none() && cand.bin == "sourcekit-lsp" && cfg!(target_os = "macos") {
                path = Command::new("xcrun").args(["--find", "sourcekit-lsp"]).stderr(Stdio::null()).output().ok()
                    .filter(|o| o.status.success())
                    .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string()))
                    .filter(|p| p.is_file());
            }
            let Some(path) = path else { continue };
            if cand.probe {
                let ok = Command::new(&path).arg("--version").env("PATH", self.path_env()).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
                if !ok {
                    continue;
                }
            }
            return Some(ServerSpec { name: cand.bin.to_string(), cmd: path, args: cand.args.iter().map(|s| s.to_string()).collect() });
        }
        None
    }

    fn path_env(&self) -> std::ffi::OsString {
        std::env::join_paths(&self.dirs).unwrap_or_default()
    }

    /// Every language Polyglot knows a server for, with what was found on this machine.
    pub fn report(&mut self) -> Vec<(&'static str, Option<ServerSpec>, Vec<&'static str>)> {
        const LANGS: &[&str] = &[
            "rust", "python", "typescript", "go", "c", "swift", "java", "kotlin", "ruby", "lua", "zig", "haskell", "csharp",
            "php", "shellscript", "elixir", "ocaml", "dart", "html", "css", "json", "yaml", "markdown", "toml", "terraform",
            "scala", "nix", "dockerfile", "vue", "svelte", "gleam", "erlang", "elm", "clojure", "latex", "typst", "proto",
            "cmake", "fsharp", "verilog", "astro", "odin", "nim", "crystal", "sql", "graphql",
        ];
        LANGS.iter().map(|l| (*l, self.spec_for(l), candidates(l).iter().map(|c| c.bin).collect())).collect()
    }

    pub fn running(&self) -> Vec<(String, PathBuf)> {
        self.servers.values().map(|s| (s.spec.name.clone(), s.root.clone())).collect()
    }

    fn spawn(&mut self, spec: ServerSpec, root: PathBuf) -> Option<usize> {
        let mut child = match Command::new(&spec.cmd)
            .args(&spec.args)
            .current_dir(&root)
            .env("PATH", self.path_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                self.failed.insert((spec.cmd.clone(), root.clone()));
                self.ctx.request_repaint();
                eprintln!("polyglot: could not start {}: {e}", spec.name);
                return None;
            }
        };
        let sid = self.next_server;
        self.next_server += 1;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let (out_tx, out_rx) = channel::<Vec<u8>>();
        std::thread::Builder::new().name(format!("lsp-write-{}", spec.name)).spawn(move || {
            let mut w = std::io::BufWriter::new(stdin);
            while let Ok(body) = out_rx.recv() {
                if write!(w, "Content-Length: {}\r\n\r\n", body.len()).is_err() || w.write_all(&body).is_err() || w.flush().is_err() {
                    break;
                }
            }
        }).ok()?;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::Builder::new().name(format!("lsp-read-{}", spec.name)).spawn(move || {
            let mut r = BufReader::new(stdout);
            loop {
                match read_message(&mut r) {
                    Some(v) => {
                        if tx.send(Incoming::Msg(sid, v)).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                    None => {
                        let _ = tx.send(Incoming::Exit(sid));
                        ctx.request_repaint();
                        break;
                    }
                }
            }
        }).ok()?;
        let mut s = Server {
            spec,
            root: root.clone(),
            child: Some(child),
            out: out_tx,
            next_id: 1,
            ready: false,
            queue: vec![],
            enc: Enc::Utf16,
            triggers: vec![],
            progress: HashMap::new(),
            has_hover: true,
            has_definition: true,
            has_completion: true,
        };
        let root_uri = path_to_uri(&root);
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "Polyglot", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root_uri,
            "rootPath": root.to_string_lossy(),
            "workspaceFolders": [{ "uri": root_uri, "name": name }],
            "capabilities": {
                "general": { "positionEncodings": ["utf-8", "utf-16"] },
                "window": { "workDoneProgress": true, "showMessage": {} },
                "workspace": { "configuration": true, "workspaceFolders": true, "applyEdit": false },
                "textDocument": {
                    "synchronization": { "didSave": true, "willSave": false, "dynamicRegistration": false },
                    "completion": {
                        "contextSupport": true,
                        "completionItem": {
                            "snippetSupport": true,
                            "insertReplaceSupport": false,
                            "labelDetailsSupport": true,
                            "deprecatedSupport": true,
                            "documentationFormat": ["markdown", "plaintext"]
                        },
                        "completionItemKind": { "valueSet": (1..=25).collect::<Vec<u32>>() }
                    },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "publishDiagnostics": { "relatedInformation": false }
                }
            }
        });
        let id = s.next_id;
        s.next_id += 1;
        s.write(json!({ "jsonrpc": "2.0", "id": id, "method": "initialize", "params": params }));
        self.pending.insert((sid, id), Req::Initialize);
        self.servers.insert(sid, s);
        Some(sid)
    }

    fn request(&mut self, sid: usize, method: &str, params: Value, req: Req) {
        let Some(s) = self.servers.get_mut(&sid) else { return };
        let id = s.next_id;
        s.next_id += 1;
        s.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.pending.insert((sid, id), req);
    }

    fn notify(&mut self, sid: usize, method: &str, params: Value) {
        if let Some(s) = self.servers.get_mut(&sid) {
            s.write(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
        }
    }

    /// Keep the server's copy of a document in step. Call every frame for the visible
    /// document; it opens it (starting a server if needed) or sends changes.
    pub fn sync(&mut self, path: &Path, syntax: &str, text: &str, hash: u64, workspace: Option<&Path>) {
        // Language servers run locally and can't see files on another machine.
        if text.len() > MAX_LSP_BYTES || crate::remote::is_remote(path) {
            return;
        }
        let lang = language_id(path, syntax);
        if let Some(d) = self.docs.get_mut(path) {
            if Some(d.lang) == lang {
                if d.hash != hash {
                    d.hash = hash;
                    d.version += 1;
                    let (sid, v) = (d.server, d.version);
                    self.notify(sid, "textDocument/didChange", json!({
                        "textDocument": { "uri": path_to_uri(path), "version": v },
                        "contentChanges": [{ "text": text }]
                    }));
                }
                return;
            }
            self.close(path);
        }
        let Some(lang) = lang else { return };
        let Some(spec) = self.spec_for(lang) else { return };
        let root = find_root(path, lang, workspace);
        if self.failed.contains(&(spec.cmd.clone(), root.clone())) {
            return;
        }
        let sid = match self.servers.iter().find(|(_, s)| s.spec.cmd == spec.cmd && s.root == root) {
            Some((sid, _)) => *sid,
            None => match self.spawn(spec, root) {
                Some(sid) => sid,
                None => return,
            },
        };
        self.notify(sid, "textDocument/didOpen", json!({
            "textDocument": { "uri": path_to_uri(path), "languageId": lang, "version": 1, "text": text }
        }));
        self.docs.insert(path.to_path_buf(), OpenDoc { server: sid, lang, version: 1, hash });
    }

    pub fn saved(&mut self, path: &Path) {
        if let Some(d) = self.docs.get(path) {
            let sid = d.server;
            self.notify(sid, "textDocument/didSave", json!({ "textDocument": { "uri": path_to_uri(path) } }));
        }
    }

    /// Forget a document; a server left without documents is shut down.
    pub fn close(&mut self, path: &Path) {
        let Some(d) = self.docs.remove(path) else { return };
        self.diags.remove(path);
        self.diag_epoch += 1;
        self.notify(d.server, "textDocument/didClose", json!({ "textDocument": { "uri": path_to_uri(path) } }));
        if !self.docs.values().any(|o| o.server == d.server) {
            self.stop(d.server);
        }
    }

    fn stop(&mut self, sid: usize) {
        let Some(mut s) = self.servers.remove(&sid) else { return };
        self.pending.retain(|k, _| k.0 != sid);
        if s.ready {
            let id = s.next_id;
            s.write(json!({ "jsonrpc": "2.0", "id": id, "method": "shutdown", "params": null }));
            s.write(json!({ "jsonrpc": "2.0", "method": "exit", "params": null }));
        }
        // Diagnostics for files only that server knew about go away with it.
        let open: HashSet<PathBuf> = self.docs.keys().cloned().collect();
        self.diags.retain(|p, _| open.contains(p));
        self.diag_epoch += 1;
        if let Some(mut child) = s.child.take() {
            drop(s);
            std::thread::spawn(move || {
                for _ in 0..30 {
                    if let Ok(Some(_)) = child.try_wait() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }

    /// Stop every server and look for installed servers again.
    pub fn restart(&mut self) {
        let ids: Vec<usize> = self.servers.keys().copied().collect();
        for sid in ids {
            self.stop(sid);
        }
        self.docs.clear();
        self.diags.clear();
        self.diag_epoch += 1;
        self.failed.clear();
        self.detected.clear();
        self.dirs = search_dirs();
        self.user = load_user_config();
    }

    pub fn stop_all(&mut self) {
        self.restart();
    }

    fn doc_server(&self, path: &Path) -> Option<(usize, &Server)> {
        let d = self.docs.get(path)?;
        Some((d.server, self.servers.get(&d.server)?))
    }

    /// Name and state ("starting", "ready", or a progress message) of a file's server.
    pub fn status(&self, path: &Path) -> Option<(String, String)> {
        let (_, s) = self.doc_server(path)?;
        let state = if !s.ready {
            "starting…".to_string()
        } else if let Some(p) = s.progress.values().next() {
            p.clone()
        } else {
            "ready".to_string()
        };
        Some((s.spec.name.clone(), state))
    }

    pub fn encoding(&self, path: &Path) -> Enc {
        self.doc_server(path).map(|(_, s)| s.enc).unwrap_or(Enc::Utf16)
    }

    pub fn trigger_chars(&self, path: &Path) -> &[char] {
        self.doc_server(path).map(|(_, s)| s.triggers.as_slice()).unwrap_or(&[])
    }

    pub fn attached(&self, path: &Path) -> bool {
        self.doc_server(path).is_some()
    }

    fn position_params(&self, path: &Path, text: &str, at: usize) -> Option<(usize, Value)> {
        let (sid, s) = self.doc_server(path)?;
        let pos = LineIndex::new(text).to_pos(text, at, s.enc);
        Some((sid, json!({ "textDocument": { "uri": path_to_uri(path) }, "position": pos.json() })))
    }

    pub fn completion(&mut self, path: &Path, text: &str, at: usize, trigger: Option<char>) -> bool {
        let Some((sid, mut params)) = self.position_params(path, text, at) else { return false };
        if !self.servers[&sid].has_completion {
            return false;
        }
        params["context"] = match trigger {
            Some(c) => json!({ "triggerKind": 2, "triggerCharacter": c.to_string() }),
            None => json!({ "triggerKind": 1 }),
        };
        self.request(sid, "textDocument/completion", params, Req::Completion { path: path.to_path_buf(), at });
        true
    }

    pub fn definition(&mut self, path: &Path, text: &str, at: usize) -> bool {
        let Some((sid, params)) = self.position_params(path, text, at) else { return false };
        if !self.servers[&sid].has_definition {
            return false;
        }
        self.request(sid, "textDocument/definition", params, Req::Definition);
        true
    }

    pub fn hover(&mut self, path: &Path, text: &str, at: usize) -> bool {
        let Some((sid, params)) = self.position_params(path, text, at) else { return false };
        if !self.servers[&sid].has_hover {
            return false;
        }
        self.request(sid, "textDocument/hover", params, Req::Hover { path: path.to_path_buf(), at });
        true
    }

    /// Handle everything the servers sent since the last frame.
    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = vec![];
        while let Ok(inc) = self.rx.try_recv() {
            match inc {
                Incoming::Exit(sid) => {
                    if let Some(s) = self.servers.remove(&sid) {
                        // It quit on its own: don't keep restarting it.
                        self.failed.insert((s.spec.cmd.clone(), s.root.clone()));
                        self.docs.retain(|_, d| d.server != sid);
                        self.pending.retain(|k, _| k.0 != sid);
                        events.push(Event::Message(format!("{} stopped. Run “Language Servers: Restart” to try again.", s.spec.name)));
                        if let Some(mut c) = s.child {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                    }
                }
                Incoming::Msg(sid, v) => self.handle(sid, v, &mut events),
            }
        }
        events
    }

    fn handle(&mut self, sid: usize, v: Value, events: &mut Vec<Event>) {
        let method = v.get("method").and_then(|m| m.as_str()).map(str::to_string);
        let id = v.get("id").cloned();
        match (method, id) {
            // A request from the server: answer so it doesn't wait forever.
            (Some(m), Some(id)) => {
                let result = match m.as_str() {
                    "workspace/configuration" => {
                        let n = v["params"]["items"].as_array().map(|a| a.len()).unwrap_or(0);
                        Value::Array(vec![Value::Null; n])
                    }
                    "workspace/workspaceFolders" => {
                        let root = self.servers.get(&sid).map(|s| s.root.clone()).unwrap_or_default();
                        json!([{ "uri": path_to_uri(&root), "name": root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() }])
                    }
                    "workspace/applyEdit" => json!({ "applied": false }),
                    _ => Value::Null,
                };
                if let Some(s) = self.servers.get_mut(&sid) {
                    s.write(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                }
            }
            (Some(m), None) => self.notification(sid, &m, &v["params"], events),
            (None, Some(id)) => {
                let Some(id) = id.as_i64() else { return };
                let Some(req) = self.pending.remove(&(sid, id)) else { return };
                let result = &v["result"];
                if v.get("error").is_some() && !matches!(req, Req::Initialize) {
                    return;
                }
                let enc = self.servers.get(&sid).map(|s| s.enc).unwrap_or(Enc::Utf16);
                match req {
                    Req::Initialize => self.initialized(sid, &v, events),
                    Req::Completion { path, at } => {
                        let (list, incomplete) = match result {
                            Value::Array(a) => (a.clone(), false),
                            Value::Object(o) => (
                                o.get("items").and_then(|i| i.as_array()).cloned().unwrap_or_default(),
                                o.get("isIncomplete").and_then(|b| b.as_bool()).unwrap_or(false),
                            ),
                            _ => (vec![], false),
                        };
                        let defaults = result.get("itemDefaults");
                        let items = list.iter().filter_map(|i| parse_completion(i, defaults)).collect();
                        events.push(Event::Completion { path, at, items, incomplete, enc });
                    }
                    Req::Definition => {
                        let mut locations = vec![];
                        let list = match result {
                            Value::Array(a) => a.clone(),
                            Value::Null => vec![],
                            other => vec![other.clone()],
                        };
                        for l in list {
                            let uri = l.get("targetUri").or_else(|| l.get("uri")).and_then(|u| u.as_str());
                            let range = l.get("targetSelectionRange").or_else(|| l.get("range"));
                            if let (Some(p), Some(r)) = (uri.and_then(uri_to_path), range.and_then(range_from_json)) {
                                locations.push((p, r.0));
                            }
                        }
                        events.push(Event::Definition { locations, enc });
                    }
                    Req::Hover { path, at } => {
                        let text = hover_text(&result["contents"]);
                        events.push(Event::Hover { path, at, text });
                    }
                }
            }
            _ => {}
        }
    }

    fn initialized(&mut self, sid: usize, v: &Value, events: &mut Vec<Event>) {
        if let Some(err) = v.get("error") {
            let name = self.servers.get(&sid).map(|s| s.spec.name.clone()).unwrap_or_default();
            events.push(Event::Message(format!("{name} failed to start: {}", err["message"].as_str().unwrap_or("unknown error"))));
            if let Some(s) = self.servers.get(&sid) {
                self.failed.insert((s.spec.cmd.clone(), s.root.clone()));
            }
            self.docs.retain(|_, d| d.server != sid);
            self.stop(sid);
            return;
        }
        let caps = &v["result"]["capabilities"];
        let Some(s) = self.servers.get_mut(&sid) else { return };
        s.enc = match caps["positionEncoding"].as_str() {
            Some("utf-8") => Enc::Utf8,
            Some("utf-32") => Enc::Utf32,
            _ => Enc::Utf16,
        };
        s.triggers = caps["completionProvider"]["triggerCharacters"]
            .as_array()
            .map(|a| a.iter().filter_map(|c| c.as_str()?.chars().next()).collect())
            .unwrap_or_default();
        let on = |v: &Value| !v.is_null() && v.as_bool() != Some(false);
        s.has_completion = on(&caps["completionProvider"]);
        s.has_hover = on(&caps["hoverProvider"]);
        s.has_definition = on(&caps["definitionProvider"]);
        s.ready = true;
        let _ = s.out.send(serde_json::to_vec(&json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })).unwrap_or_default());
        for m in std::mem::take(&mut s.queue) {
            let _ = s.out.send(serde_json::to_vec(&m).unwrap_or_default());
        }
    }

    fn notification(&mut self, sid: usize, method: &str, p: &Value, events: &mut Vec<Event>) {
        match method {
            "textDocument/publishDiagnostics" => {
                let Some(path) = p["uri"].as_str().and_then(uri_to_path) else { return };
                let list: Vec<Diag> = p["diagnostics"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|d| {
                                Some(Diag {
                                    range: range_from_json(&d["range"])?,
                                    severity: d["severity"].as_u64().unwrap_or(1).clamp(1, 4) as u8,
                                    message: d["message"].as_str()?.to_string(),
                                    source: d["source"].as_str().unwrap_or_default().to_string(),
                                })
                            })
                            .take(2000)
                            .collect()
                    })
                    .unwrap_or_default();
                if list.is_empty() {
                    self.diags.remove(&path);
                } else {
                    self.diags.insert(path, list);
                }
                self.diag_epoch += 1;
            }
            "$/progress" => {
                let Some(s) = self.servers.get_mut(&sid) else { return };
                let token = match &p["token"] {
                    Value::String(t) => t.clone(),
                    other => other.to_string(),
                };
                let val = &p["value"];
                match val["kind"].as_str() {
                    Some("begin") | Some("report") => {
                        let prev = s.progress.get(&token).cloned().unwrap_or_default();
                        let title = val["title"].as_str().map(str::to_string).unwrap_or_else(|| prev.split(" · ").next().unwrap_or("").to_string());
                        let mut msg = title.clone();
                        if let Some(m) = val["message"].as_str() {
                            msg = format!("{title} · {m}");
                        }
                        if let Some(pc) = val["percentage"].as_u64() {
                            msg = format!("{msg} {pc}%");
                        }
                        s.progress.insert(token, msg);
                    }
                    Some("end") => {
                        s.progress.remove(&token);
                    }
                    _ => {}
                }
            }
            "window/showMessage" => {
                if p["type"].as_u64() == Some(1) {
                    if let Some(m) = p["message"].as_str() {
                        events.push(Event::Message(m.lines().next().unwrap_or(m).to_string()));
                    }
                }
            }
            _ => {}
        }
    }
}

fn read_message(r: &mut impl BufRead) -> Option<Value> {
    loop {
        let mut len = None;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(v) = line.strip_prefix("Content-Length:").or_else(|| line.strip_prefix("content-length:")) {
                len = v.trim().parse::<usize>().ok();
            }
        }
        let Some(len) = len else { continue };
        let mut body = vec![0; len];
        r.read_exact(&mut body).ok()?;
        if let Ok(v) = serde_json::from_slice(&body) {
            return Some(v);
        }
    }
}

fn parse_completion(i: &Value, defaults: Option<&Value>) -> Option<CompletionItem> {
    let label = i["label"].as_str()?.to_string();
    let mut detail = i["labelDetails"]["detail"].as_str().map(str::to_string).unwrap_or_default();
    if let Some(d) = i["labelDetails"]["description"].as_str().or_else(|| i["detail"].as_str()) {
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str(d);
    }
    let detail = detail.lines().next().unwrap_or("").to_string();
    let fmt = i["insertTextFormat"].as_u64().or_else(|| defaults.and_then(|d| d["insertTextFormat"].as_u64()));
    let edit = match i.get("textEdit") {
        Some(te) => {
            let range = te.get("range").or_else(|| te.get("insert")).and_then(range_from_json);
            range.map(|r| (r, te["newText"].as_str().unwrap_or("").to_string()))
        }
        None => defaults
            .and_then(|d| d.get("editRange"))
            .and_then(|r| range_from_json(r).or_else(|| r.get("insert").and_then(range_from_json)))
            .map(|r| (r, i["textEditText"].as_str().or(i["insertText"].as_str()).unwrap_or(&label).to_string())),
    };
    let additional = i["additionalTextEdits"]
        .as_array()
        .map(|a| a.iter().filter_map(|e| Some((range_from_json(&e["range"])?, e["newText"].as_str()?.to_string()))).collect())
        .unwrap_or_default();
    Some(CompletionItem {
        detail,
        kind: i["kind"].as_u64().unwrap_or(0) as u8,
        filter: i["filterText"].as_str().unwrap_or(&label).to_string(),
        sort: i["sortText"].as_str().unwrap_or(&label).to_string(),
        insert: i["insertText"].as_str().unwrap_or(&label).to_string(),
        snippet: fmt == Some(2),
        edit,
        additional,
        preselect: i["preselect"].as_bool().unwrap_or(false),
        label,
    })
}

/// Markdown text of a hover result (MarkupContent, MarkedString or a list of them).
fn hover_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(hover_text).filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("\n\n---\n\n"),
        Value::Object(o) => {
            let value = o.get("value").and_then(|v| v.as_str()).unwrap_or("");
            match o.get("language").and_then(|l| l.as_str()) {
                Some(lang) => format!("```{lang}\n{value}\n```"),
                None => value.to_string(),
            }
        }
        _ => String::new(),
    }
}

// ------------------------------------------------------------------ snippets

/// Expand an LSP snippet to plain text. Returns the text and the selection to place
/// (the first tab stop or placeholder, else `$0`, else the end), in chars.
pub fn expand_snippet(s: &str) -> (String, (usize, usize)) {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut stops: Vec<(u32, usize, usize)> = vec![];
    let mut i = 0;
    parse_snippet(&chars, &mut i, &mut out, &mut stops, false);
    let n = out.chars().count();
    let sel = stops
        .iter()
        .filter(|s| s.0 > 0)
        .min_by_key(|s| s.0)
        .or_else(|| stops.iter().find(|s| s.0 == 0))
        .map(|s| (s.1, s.2))
        .unwrap_or((n, n));
    (out, sel)
}

fn parse_snippet(c: &[char], i: &mut usize, out: &mut String, stops: &mut Vec<(u32, usize, usize)>, nested: bool) {
    let count = |s: &String| s.chars().count();
    while *i < c.len() {
        let ch = c[*i];
        if ch == '\\' && *i + 1 < c.len() && matches!(c[*i + 1], '$' | '}' | '\\' | ',' | '|') {
            out.push(c[*i + 1]);
            *i += 2;
        } else if nested && ch == '}' {
            *i += 1;
            return;
        } else if ch == '$' && *i + 1 < c.len() && c[*i + 1].is_ascii_digit() {
            *i += 1;
            let mut n = 0u32;
            while *i < c.len() && c[*i].is_ascii_digit() {
                n = n * 10 + c[*i].to_digit(10).unwrap();
                *i += 1;
            }
            let at = count(out);
            stops.push((n, at, at));
        } else if ch == '$' && *i + 1 < c.len() && c[*i + 1] == '{' {
            *i += 2;
            let mut n = None;
            let mut num = 0u32;
            while *i < c.len() && c[*i].is_ascii_digit() {
                num = num * 10 + c[*i].to_digit(10).unwrap();
                n = Some(num);
                *i += 1;
            }
            if n.is_none() {
                // ${VARIABLE} or ${VARIABLE:default}
                while *i < c.len() && (c[*i].is_ascii_alphanumeric() || c[*i] == '_') {
                    *i += 1;
                }
            }
            let start = count(out);
            match c.get(*i) {
                Some(':') => {
                    *i += 1;
                    parse_snippet(c, i, out, stops, true);
                }
                Some('|') => {
                    // ${1|one,two|}: take the first choice
                    *i += 1;
                    let mut first = true;
                    while *i < c.len() && c[*i] != '|' {
                        if c[*i] == ',' {
                            first = false;
                        } else if c[*i] == '\\' && *i + 1 < c.len() {
                            *i += 1;
                            if first {
                                out.push(c[*i]);
                            }
                        } else if first {
                            out.push(c[*i]);
                        }
                        *i += 1;
                    }
                    *i += 1; // '|'
                    if c.get(*i) == Some(&'}') {
                        *i += 1;
                    }
                }
                Some('}') => *i += 1,
                _ => {
                    // Unknown transform etc.: skip to the closing brace.
                    let mut depth = 1;
                    while *i < c.len() && depth > 0 {
                        if c[*i] == '{' {
                            depth += 1;
                        } else if c[*i] == '}' {
                            depth -= 1;
                        }
                        *i += 1;
                    }
                }
            }
            if let Some(n) = n {
                stops.push((n, start, count(out)));
            }
        } else {
            out.push(ch);
            *i += 1;
        }
    }
}

// ------------------------------------------------------------------ applying a completion

/// Insert a completion item into `text`. `cursor` is where the cursor is now and `anchor`
/// the start of the word being completed (both chars). Returns the new text and the
/// selection to place.
pub fn apply_completion(text: &str, item: &CompletionItem, cursor: usize, anchor: usize, enc: Enc) -> (String, (usize, usize)) {
    let li = LineIndex::new(text);
    let (start, end, new) = match &item.edit {
        // The range was computed when the list was requested; stretch it over what was typed since.
        Some((r, t)) => (li.to_char(text, r.0, enc).min(cursor), li.to_char(text, r.1, enc).max(cursor), t.clone()),
        None => (anchor.min(cursor), cursor, item.insert.clone()),
    };
    let (new, rel) = if item.snippet {
        expand_snippet(&new)
    } else {
        let n = new.chars().count();
        (new, (n, n))
    };
    // (start, end, text, is_main)
    let mut edits = vec![(start, end, new, true)];
    for (r, t) in &item.additional {
        let (s, e) = (li.to_char(text, r.0, enc), li.to_char(text, r.1, enc));
        if e <= start || s >= end {
            edits.push((s, e.max(s), t.clone(), false));
        }
    }
    edits.sort_by(|a, b| b.0.cmp(&a.0).then(b.3.cmp(&a.3)));
    let mut out = text.to_string();
    let mut shift: isize = 0;
    for (s, e, t, main) in edits {
        let bs = crate::edit_ops::char_to_byte(&out, s);
        let be = crate::edit_ops::char_to_byte(&out, e);
        out.replace_range(bs..be, &t);
        if !main && s <= start {
            shift += t.chars().count() as isize - (e - s) as isize;
        }
    }
    let base = (start as isize + shift).max(0) as usize;
    (out, (base + rel.0, base + rel.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets() {
        assert_eq!(expand_snippet("foo($0)"), ("foo()".into(), (4, 4)));
        assert_eq!(expand_snippet("foo(${1:a}, ${2:b})$0"), ("foo(a, b)".into(), (4, 5)));
        assert_eq!(expand_snippet("if ${1:cond} {\n\t$0\n}"), ("if cond {\n\t\n}".into(), (3, 7)));
        assert_eq!(expand_snippet("${1|one,two|} x"), ("one x".into(), (0, 3)));
        assert_eq!(expand_snippet("a\\$b"), ("a$b".into(), (3, 3)));
        assert_eq!(expand_snippet("${1:outer ${2:inner}}"), ("outer inner".into(), (0, 11)));
        assert_eq!(expand_snippet("plain"), ("plain".into(), (5, 5)));
    }

    #[test]
    fn positions() {
        let t = "héllo\n😀x\nend";
        let li = LineIndex::new(t);
        // 😀 is 2 UTF-16 units, 4 UTF-8 bytes, 1 char
        assert_eq!(li.to_char(t, Pos { line: 1, character: 2 }, Enc::Utf16), 7);
        assert_eq!(li.to_char(t, Pos { line: 1, character: 4 }, Enc::Utf8), 7);
        assert_eq!(li.to_char(t, Pos { line: 0, character: 99 }, Enc::Utf16), 5);
        assert_eq!(li.to_char(t, Pos { line: 9, character: 0 }, Enc::Utf16), 9);
        assert_eq!(li.to_pos(t, 7, Enc::Utf16), Pos { line: 1, character: 2 });
        assert_eq!(li.to_pos(t, 2, Enc::Utf8), Pos { line: 0, character: 3 });
        assert_eq!(li.to_pos(t, 9, Enc::Utf16), Pos { line: 2, character: 0 });
        assert_eq!(li.line_end(6, t.chars().count()), 8);
    }

    #[test]
    fn uris() {
        let p = Path::new("/Users/me/My Project/a#b.rs");
        let u = path_to_uri(p);
        assert_eq!(u, "file:///Users/me/My%20Project/a%23b.rs");
        assert_eq!(uri_to_path(&u).unwrap(), p);
        assert_eq!(uri_to_path("file:///c%3A/x/y.rs").unwrap(), PathBuf::from("c:/x/y.rs"));
    }

    fn item(insert: &str) -> CompletionItem {
        CompletionItem {
            label: insert.into(), detail: String::new(), kind: 3, filter: insert.into(), sort: String::new(),
            insert: insert.into(), snippet: false, edit: None, additional: vec![], preselect: false,
        }
    }

    #[test]
    fn completions() {
        // Plain insert replaces the typed prefix
        let (t, sel) = apply_completion("let x = pri", &item("println"), 11, 8, Enc::Utf16);
        assert_eq!((t.as_str(), sel), ("let x = println", (15, 15)));
        // Snippet with a text edit computed at "pr", user typed one more char since
        let mut it = item("");
        it.snippet = true;
        it.edit = Some(((Pos { line: 0, character: 8 }, Pos { line: 0, character: 10 }), "println!(${1:fmt})$0".into()));
        let (t, sel) = apply_completion("let x = pri", &it, 11, 8, Enc::Utf16);
        assert_eq!((t.as_str(), sel), ("let x = println!(fmt)", (17, 20)));
        // An auto-import above shifts the cursor
        let mut it = item("HashMap");
        it.additional = vec![((Pos { line: 0, character: 0 }, Pos { line: 0, character: 0 }), "use std::collections::HashMap;\n".into())];
        let (t, sel) = apply_completion("fn main() {\n    Has\n}", &it, 19, 16, Enc::Utf16);
        assert_eq!(t, "use std::collections::HashMap;\nfn main() {\n    HashMap\n}");
        assert_eq!(sel, (54, 54));
    }

    #[test]
    fn languages() {
        assert_eq!(language_id(Path::new("a/main.rs"), ""), Some("rust"));
        assert_eq!(language_id(Path::new("App.tsx"), ""), Some("typescriptreact"));
        assert_eq!(language_id(Path::new("Dockerfile"), ""), Some("dockerfile"));
        assert_eq!(language_id(Path::new("script"), "Python"), Some("python"));
        assert_eq!(language_id(Path::new("notes.txt"), "Plain Text"), None);
    }

    /// Talks to real servers when they are installed: `cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn live_servers() {
        let dir = std::env::temp_dir().join(format!("polyglot-lsp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        let cases = [
            ("src/main.rs", "fn helper() -> i32 { 1 }\nfn main() {\n    let v: i32 = \"no\";\n    helper();\n    let s = String::new();\n    s.\n}\n", "s.", "helper();"),
            ("app.py", "import os\ndef helper():\n    return 1\nx: int = \"no\"\nhelper()\nos.\n", "os.", "helper()"),
        ];
        let mut lsp = Lsp::new(eframe::egui::Context::default());
        for (file, text, dot, call) in cases {
            let path = dir.join(file);
            std::fs::write(&path, text).unwrap();
            let lang = language_id(&path, "").unwrap();
            let Some(spec) = lsp.spec_for(lang) else {
                eprintln!("skip {lang}: no server");
                continue;
            };
            eprintln!("{lang}: {}", spec.cmd.display());
            lsp.sync(&path, "", text, 1, Some(&dir));
            let wait = |lsp: &mut Lsp, secs: u64, mut f: Box<dyn FnMut(&mut Lsp, &Event) -> bool + '_>| -> bool {
                let t0 = std::time::Instant::now();
                while t0.elapsed().as_secs() < secs {
                    for ev in lsp.poll() {
                        if f(lsp, &ev) {
                            return true;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                false
            };
            // Diagnostics
            let p2 = path.clone();
            let t0 = std::time::Instant::now();
            let has_error = |l: &Lsp| l.diags.get(&path).map(|d| d.iter().any(|d| d.severity == 1)).unwrap_or(false);
            while t0.elapsed().as_secs() < 120 && !has_error(&lsp) {
                lsp.poll();
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let got = has_error(&lsp);
            eprintln!("  diagnostics: {:?}", lsp.diags.get(&path).map(|d| d.iter().map(|d| (d.severity, d.message.lines().next().unwrap_or("").to_string())).collect::<Vec<_>>()));
            assert!(got, "{lang}: no diagnostics");
            // Completion after "x."
            let at = text.find(dot).unwrap() + dot.len();
            assert!(lsp.completion(&path, text, at, Some('.')));
            let mut items = vec![];
            wait(&mut lsp, 30, Box::new(|_, ev| if let Event::Completion { items: i, .. } = ev { items = i.clone(); true } else { false }));
            eprintln!("  completion: {} items, e.g. {:?}", items.len(), items.iter().take(5).map(|i| &i.label).collect::<Vec<_>>());
            assert!(!items.is_empty(), "{lang}: no completions");
            // Hover and definition on the call
            let at = text.find(call).unwrap() + 2;
            assert!(lsp.hover(&path, text, at));
            let mut hover = String::new();
            wait(&mut lsp, 30, Box::new(|_, ev| if let Event::Hover { text, .. } = ev { hover = text.clone(); true } else { false }));
            eprintln!("  hover: {:?}", hover.chars().take(80).collect::<String>());
            assert!(!hover.is_empty(), "{lang}: no hover");
            assert!(lsp.definition(&path, text, at));
            let mut locs = vec![];
            wait(&mut lsp, 30, Box::new(|_, ev| if let Event::Definition { locations, .. } = ev { locs = locations.clone(); true } else { false }));
            eprintln!("  definition: {:?}", locs);
            assert_eq!(locs.first().map(|l| l.1.line), Some(if lang == "rust" { 0 } else { 1 }), "{lang}: definition");
            lsp.close(&path);
            assert!(lsp.running().is_empty(), "{lang}: server not stopped");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
