//! Debugger: a Debug Adapter Protocol (DAP) client, the protocol VS Code uses.
//!
//! One adapter per language family, found on the machine:
//! - Python: `debugpy` (pip, or the copy bundled with VS Code's Python Debugger extension)
//! - Rust, C, C++, Objective-C, Swift, Zig: `lldb-dap` (Xcode / LLVM), CodeLLDB, or `gdb -i dap` (GDB 14+)
//! - Go: Delve (`dlv dap`)
//!
//! Debug configurations come from `.vscode/launch.json` or `.polyglot/launch.json`
//! (VS Code's format, comments allowed). Without one, "Debug current file" picks a
//! sensible configuration for the file (Cargo for Rust, `cc -g` for a C file).
//!
//! Everything that can be slow (finding adapters, building, connecting) runs on a
//! background thread; the UI thread only reads channels in `poll`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};

use serde_json::{json, Map, Value};

use crate::lsp::{read_message, search_dirs, which};

// ------------------------------------------------------------------ breakpoints

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Breakpoint {
    /// 0-based line.
    pub line: usize,
    /// Only stop when this expression is true (empty: always).
    pub condition: String,
    /// Log this message instead of stopping (a logpoint; `{expr}` is interpolated by the adapter).
    pub log: String,
    pub enabled: bool,
    /// Set by the adapter: None = not sent yet, Some(false) = could not be bound.
    #[serde(skip)]
    pub verified: Option<bool>,
    #[serde(skip)]
    pub message: Option<String>,
}

// ------------------------------------------------------------------ data shown in the panel

#[derive(Clone, Debug)]
pub struct Frame {
    pub id: i64,
    pub name: String,
    pub path: Option<PathBuf>,
    /// 1-based.
    pub line: usize,
    #[allow(dead_code)]
    pub column: usize,
}

#[derive(Clone, Debug)]
pub struct Scope {
    pub name: String,
    pub reference: i64,
    pub expensive: bool,
}

#[derive(Clone, Debug)]
pub struct Var {
    pub name: String,
    pub value: String,
    pub ty: String,
    pub reference: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutKind {
    Info,
    Stdout,
    Stderr,
    Input,
    Result,
    Error,
}

#[derive(Clone, Debug, Default)]
pub struct Watch {
    pub expr: String,
    pub value: Option<Result<String, String>>,
    pub reference: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    /// Finding the adapter, building, connecting.
    Preparing,
    Starting,
    Running,
    Stopped,
}

#[derive(Clone, Debug)]
pub struct ExceptionFilter {
    pub id: String,
    pub label: String,
    pub on: bool,
}

/// What the editor should do after `poll`.
#[derive(Debug)]
pub enum Event {
    /// Show this file at this 0-based line (execution stopped there).
    Show(PathBuf, usize),
    Message(String),
    /// The session ended.
    Ended,
}

// ------------------------------------------------------------------ adapters

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Family {
    Python,
    Native,
    Go,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NativeKind {
    LldbDap,
    CodeLldb,
    Gdb,
}

#[derive(Clone, Debug)]
pub struct Adapter {
    pub name: String,
    pub cmd: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The adapter listens on a TCP port (`{port}` in args) instead of talking over stdio.
    pub tcp: bool,
    pub id: &'static str,
    pub native: Option<NativeKind>,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

fn path_env() -> std::ffi::OsString {
    std::env::join_paths(search_dirs()).unwrap_or_default()
}

fn command(cmd: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(cmd);
    c.env("PATH", path_env());
    c
}

/// Newest matching VS Code extension folder, e.g. `vadimcn.vscode-lldb-1.11.0`.
fn vscode_extension(prefix: &str) -> Option<PathBuf> {
    let h = home()?;
    let mut found: Vec<PathBuf> = vec![];
    for base in [".vscode/extensions", ".vscode-insiders/extensions", ".cursor/extensions", ".vscode-oss/extensions", ".windsurf/extensions"] {
        if let Ok(rd) = std::fs::read_dir(h.join(base)) {
            for e in rd.filter_map(Result::ok) {
                if e.file_name().to_string_lossy().starts_with(prefix) {
                    found.push(e.path());
                }
            }
        }
    }
    found.sort();
    found.pop()
}

/// The Python that runs the program: the project's virtualenv if it has one.
fn project_python(root: Option<&Path>) -> Option<PathBuf> {
    let bin = if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" };
    if let Some(r) = root {
        for v in [".venv", "venv", "env", ".env"] {
            let p = r.join(v).join(bin);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(v) = std::env::var_os("VIRTUAL_ENV") {
        let p = PathBuf::from(v).join(bin);
        if p.is_file() {
            return Some(p);
        }
    }
    let dirs = search_dirs();
    which("python3", &dirs).or_else(|| which("python", &dirs))
}

fn has_debugpy(python: &Path) -> bool {
    command(python).args(["-c", "import debugpy"]).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

pub fn python_adapter(program_python: Option<&Path>) -> Result<Adapter, String> {
    let dirs = search_dirs();
    let mut pythons: Vec<PathBuf> = program_python.map(Path::to_path_buf).into_iter().collect();
    pythons.extend(which("python3", &dirs));
    pythons.extend(which("python", &dirs));
    for py in &pythons {
        if has_debugpy(py) {
            return Ok(Adapter { name: "debugpy".into(), cmd: py.clone(), args: vec!["-m".into(), "debugpy.adapter".into()], env: vec![], tcp: false, id: "debugpy", native: None });
        }
    }
    // VS Code's Python Debugger extension ships its own copy.
    if let (Some(ext), Some(py)) = (vscode_extension("ms-python.debugpy-"), pythons.first()) {
        let libs = ext.join("bundled/libs");
        if libs.join("debugpy").is_dir() {
            return Ok(Adapter {
                name: "debugpy (VS Code)".into(),
                cmd: py.clone(),
                args: vec!["-m".into(), "debugpy.adapter".into()],
                env: vec![("PYTHONPATH".into(), libs.to_string_lossy().into_owned())],
                tcp: false,
                id: "debugpy",
                native: None,
            });
        }
    }
    if pythons.is_empty() {
        return Err("Python isn't installed (no python3 found).".into());
    }
    Err("Python debugging needs debugpy. Install it with: python3 -m pip install debugpy".into())
}

fn gdb_has_dap(gdb: &Path) -> bool {
    let out = command(gdb).arg("--version").output();
    let Ok(out) = out else { return false };
    let s = String::from_utf8_lossy(&out.stdout);
    // "GNU gdb (GDB) 14.2" / "GNU gdb (Ubuntu 15.1-1ubuntu1) 15.1": DAP arrived in 14.
    s.lines().next().and_then(|l| l.split_whitespace().last()).and_then(|v| v.split('.').next()).and_then(|m| m.parse::<u32>().ok()).map(|m| m >= 14).unwrap_or(false)
}

fn lldb_dap_path() -> Option<PathBuf> {
    let dirs = search_dirs();
    for n in ["lldb-dap", "lldb-vscode"] {
        if let Some(p) = which(n, &dirs) {
            return Some(p);
        }
    }
    for v in (14..=24).rev() {
        for n in [format!("lldb-dap-{v}"), format!("lldb-vscode-{v}")] {
            if let Some(p) = which(&n, &dirs) {
                return Some(p);
            }
        }
    }
    if cfg!(target_os = "macos") {
        if let Ok(out) = Command::new("/usr/bin/xcrun").args(["--find", "lldb-dap"]).stderr(Stdio::null()).output() {
            let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if out.status.success() && p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn codelldb_path() -> Option<PathBuf> {
    let ext = vscode_extension("vadimcn.vscode-lldb-")?;
    let p = ext.join("adapter").join(if cfg!(windows) { "codelldb.exe" } else { "codelldb" });
    p.is_file().then_some(p)
}

pub fn native_adapter(prefer: Option<NativeKind>) -> Result<Adapter, String> {
    let mut order = vec![NativeKind::LldbDap, NativeKind::CodeLldb, NativeKind::Gdb];
    if let Some(p) = prefer {
        order.retain(|k| *k != p);
        order.insert(0, p);
    }
    for k in order {
        match k {
            NativeKind::LldbDap => {
                if let Some(p) = lldb_dap_path() {
                    return Ok(Adapter { name: "lldb-dap".into(), cmd: p, args: vec![], env: vec![], tcp: false, id: "lldb-dap", native: Some(k) });
                }
            }
            NativeKind::CodeLldb => {
                if let Some(p) = codelldb_path() {
                    return Ok(Adapter { name: "CodeLLDB".into(), cmd: p, args: vec!["--port".into(), "{port}".into()], env: vec![], tcp: true, id: "lldb", native: Some(k) });
                }
            }
            NativeKind::Gdb => {
                if let Some(p) = which("gdb", &search_dirs()) {
                    if gdb_has_dap(&p) {
                        return Ok(Adapter { name: "GDB".into(), cmd: p, args: vec!["-i".into(), "dap".into(), "-q".into()], env: vec![], tcp: false, id: "gdb", native: Some(k) });
                    }
                }
            }
        }
    }
    Err(if cfg!(target_os = "macos") {
        "No native debugger found. Install the Xcode command line tools (xcode-select --install) for lldb-dap.".into()
    } else {
        "No native debugger found. Install lldb (for lldb-dap) or GDB 14 or newer.".into()
    })
}

pub fn go_adapter() -> Result<Adapter, String> {
    match which("dlv", &search_dirs()) {
        Some(p) => Ok(Adapter { name: "Delve".into(), cmd: p, args: vec!["dap".into(), "--listen".into(), "127.0.0.1:{port}".into()], env: vec![], tcp: true, id: "go", native: None }),
        None => Err("Go debugging needs Delve. Install it with: go install github.com/go-delve/delve/cmd/dlv@latest".into()),
    }
}

/// Which adapters are installed, for the "Show installed debuggers" list.
pub fn report() -> Vec<(&'static str, Result<String, String>)> {
    vec![
        ("Python", python_adapter(project_python(None).as_deref()).map(|a| format!("{} ({})", a.name, a.cmd.display()))),
        ("Rust, C, C++, Swift, Zig", native_adapter(None).map(|a| format!("{} ({})", a.name, a.cmd.display()))),
        ("Go", go_adapter().map(|a| format!("{} ({})", a.name, a.cmd.display()))),
    ]
}

// ------------------------------------------------------------------ launch configurations

/// Debug configurations from `.polyglot/launch.json` and `.vscode/launch.json`.
pub fn load_configs(root: &Path) -> (Vec<Value>, Option<String>) {
    let mut out = vec![];
    let mut err = None;
    for f in [".polyglot/launch.json", ".vscode/launch.json"] {
        let p = root.join(f);
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        match serde_json::from_str::<Value>(&strip_jsonc(&text)) {
            Ok(v) => {
                for c in v.get("configurations").and_then(Value::as_array).into_iter().flatten() {
                    if c.get("name").and_then(Value::as_str).is_some() {
                        out.push(c.clone());
                    }
                }
            }
            Err(e) => err = Some(format!("{f}: {e}")),
        }
    }
    (out, err)
}

/// JSON with comments and trailing commas (VS Code's launch.json) to plain JSON.
pub fn strip_jsonc(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '"' => {
                out.push('"');
                i += 1;
                while i < c.len() {
                    out.push(c[i]);
                    if c[i] == '\\' && i + 1 < c.len() {
                        out.push(c[i + 1]);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    if c[i - 1] == '"' {
                        break;
                    }
                }
            }
            '/' if c.get(i + 1) == Some(&'/') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '/' if c.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            ',' => {
                let mut j = i + 1;
                // Skip whitespace and comments to see what follows.
                loop {
                    while j < c.len() && c[j].is_whitespace() {
                        j += 1;
                    }
                    if c.get(j) == Some(&'/') && c.get(j + 1) == Some(&'/') {
                        while j < c.len() && c[j] != '\n' {
                            j += 1;
                        }
                    } else if c.get(j) == Some(&'/') && c.get(j + 1) == Some(&'*') {
                        j += 2;
                        while j + 1 < c.len() && !(c[j] == '*' && c[j + 1] == '/') {
                            j += 1;
                        }
                        j += 2;
                    } else {
                        break;
                    }
                }
                if !matches!(c.get(j), Some('}') | Some(']')) {
                    out.push(',');
                }
                i += 1;
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

/// Values for `${workspaceFolder}`, `${file}` and friends.
#[derive(Clone, Debug, Default)]
pub struct Vars {
    pub workspace: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub line: usize,
    pub selected: String,
}

impl Vars {
    pub fn substitute(&self, s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find("${") {
            out.push_str(&rest[..i]);
            let Some(j) = rest[i..].find('}') else {
                out.push_str(&rest[i..]);
                return out;
            };
            let name = &rest[i + 2..i + j];
            out.push_str(&self.value(name).unwrap_or_else(|| format!("${{{name}}}")));
            rest = &rest[i + j + 1..];
        }
        out.push_str(rest);
        out
    }

    fn value(&self, name: &str) -> Option<String> {
        let ws = self.workspace.as_ref().or(self.file.as_ref().and_then(|f| f.parent().map(|_| f)));
        let ws_dir = self.workspace.clone().or_else(|| self.file.as_ref().and_then(|f| f.parent().map(Path::to_path_buf)));
        let file = self.file.as_ref();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        Some(match name {
            "workspaceFolder" | "workspaceRoot" | "cwd" => s(ws_dir.as_ref()?),
            "workspaceFolderBasename" => ws_dir.as_ref()?.file_name()?.to_string_lossy().into_owned(),
            "file" => s(file?),
            "fileDirname" => s(file?.parent()?),
            "fileBasename" => file?.file_name()?.to_string_lossy().into_owned(),
            "fileBasenameNoExtension" => file?.file_stem()?.to_string_lossy().into_owned(),
            "fileExtname" => file?.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default(),
            "relativeFile" => s(file?.strip_prefix(ws_dir.as_ref()?).ok()?),
            "relativeFileDirname" => s(file?.parent()?.strip_prefix(ws_dir.as_ref()?).ok()?),
            "lineNumber" => self.line.to_string(),
            "selectedText" => self.selected.clone(),
            "pathSeparator" | "/" => std::path::MAIN_SEPARATOR.to_string(),
            "userHome" => s(&home()?),
            n if n.starts_with("env:") => std::env::var(&n[4..]).unwrap_or_default(),
            _ => {
                let _ = ws;
                return None;
            }
        })
    }

    pub fn substitute_all(&self, v: &mut Value) {
        match v {
            Value::String(s) => *s = self.substitute(s),
            Value::Array(a) => a.iter_mut().for_each(|x| self.substitute_all(x)),
            Value::Object(o) => o.values_mut().for_each(|x| self.substitute_all(x)),
            _ => {}
        }
    }
}

/// The language family of a file, by extension.
pub fn family_of(path: &Path) -> Option<Family> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    Some(match ext.as_str() {
        "py" | "pyw" => Family::Python,
        "go" => Family::Go,
        "rs" | "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "m" | "mm" | "zig" | "swift" => Family::Native,
        _ => return None,
    })
}

fn find_up(start: &Path, marker: &str) -> Option<PathBuf> {
    let mut d = if start.is_dir() { Some(start) } else { start.parent() };
    while let Some(dir) = d {
        if dir.join(marker).is_file() {
            return Some(dir.to_path_buf());
        }
        d = dir.parent();
    }
    None
}

/// A configuration that debugs the given file, VS Code style.
pub fn current_file_config(file: &Path) -> Result<Value, String> {
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = file.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match family_of(file) {
        Some(Family::Python) => Ok(json!({ "name": format!("Python: {name}"), "type": "debugpy", "request": "launch", "program": "${file}", "cwd": "${workspaceFolder}" })),
        Some(Family::Go) => Ok(json!({ "name": format!("Go: {name}"), "type": "go", "request": "launch", "mode": "debug", "program": "${fileDirname}" })),
        Some(Family::Native) if ext == "rs" => {
            let Some(krate) = find_up(file, "Cargo.toml") else {
                return Ok(json!({ "name": format!("Rust: {name}"), "type": "native", "request": "launch", "compile": "${file}", "cwd": "${fileDirname}" }));
            };
            let mut args = vec!["build".to_string()];
            // src/bin/foo.rs or examples/foo.rs: build that target.
            let rel = file.strip_prefix(&krate).ok().map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            if rel.starts_with("src/bin/") {
                let bin = rel.trim_start_matches("src/bin/").split('/').next().unwrap_or("").trim_end_matches(".rs").to_string();
                args.extend(["--bin".into(), bin]);
            } else if rel.starts_with("examples/") {
                args.extend(["--example".into(), stem]);
            }
            Ok(json!({ "name": format!("Rust: {}", krate.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()), "type": "native", "request": "launch", "cargo": { "args": args }, "cwd": krate.to_string_lossy() }))
        }
        Some(Family::Native) if matches!(ext.as_str(), "c" | "cc" | "cpp" | "cxx" | "c++" | "m" | "mm") => {
            Ok(json!({ "name": format!("Build and debug {name}"), "type": "native", "request": "launch", "compile": "${file}", "cwd": "${fileDirname}" }))
        }
        Some(Family::Native) => Err(format!("Add a launch.json configuration to debug {name} (Polyglot can't build it on its own yet).")),
        None => Err(format!("Polyglot has no debugger for {name} yet. Python, Go, Rust, C and C++ are supported.")),
    }
}

/// A launch configuration turned into an adapter to run and the arguments for `launch`/`attach`.
#[derive(Debug)]
pub struct Plan {
    pub adapter: Adapter,
    pub request: String,
    pub args: Value,
    pub cwd: Option<PathBuf>,
}

enum PrepMsg {
    Output(OutKind, String),
    Ready(Plan, Connection),
    Failed(String),
}

/// Turn a launch.json entry into a running adapter. Runs on a background thread.
fn prepare(mut cfg: Value, vars: &Vars, out: &Sender<PrepMsg>) -> Result<Plan, String> {
    vars.substitute_all(&mut cfg);
    let obj = cfg.as_object_mut().ok_or("A debug configuration must be an object")?;
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let request = obj.get("request").and_then(Value::as_str).unwrap_or("launch").to_string();
    let cwd = obj.get("cwd").and_then(Value::as_str).map(PathBuf::from).or_else(|| vars.workspace.clone());
    if let Some(c) = &cwd {
        obj.insert("cwd".into(), json!(c.to_string_lossy()));
    }
    let say = |s: String| {
        let _ = out.send(PrepMsg::Output(OutKind::Info, s));
    };
    let (family, prefer) = match ty.as_str() {
        "python" | "debugpy" => (Family::Python, None),
        "go" | "dlv" => (Family::Go, None),
        "lldb" | "codelldb" => (Family::Native, Some(NativeKind::CodeLldb)),
        "lldb-dap" | "lldb-vscode" => (Family::Native, Some(NativeKind::LldbDap)),
        "gdb" => (Family::Native, Some(NativeKind::Gdb)),
        "cppdbg" => {
            let mi = obj.get("MIMode").and_then(Value::as_str).unwrap_or("");
            (Family::Native, Some(if mi == "gdb" { NativeKind::Gdb } else { NativeKind::LldbDap }))
        }
        "native" | "cppvsdbg" => (Family::Native, None),
        "node" | "pwa-node" | "chrome" | "pwa-chrome" | "msedge" => return Err(format!("JavaScript debugging (\"{ty}\") isn't supported yet.")),
        "" => return Err("This configuration has no \"type\".".into()),
        _ => return Err(format!("Polyglot can't run \"{ty}\" debug configurations yet. Supported: debugpy/python, lldb, lldb-dap, cppdbg, gdb, go.")),
    };
    let adapter = match family {
        Family::Python => {
            let py = obj.get("python").and_then(Value::as_str).map(PathBuf::from).or_else(|| project_python(vars.workspace.as_deref()));
            let a = python_adapter(py.as_deref())?;
            if let Some(py) = py {
                obj.entry("python").or_insert(json!(py.to_string_lossy()));
            }
            // Output comes back as output events; Polyglot has no terminal for the program.
            obj.insert("console".into(), json!("internalConsole"));
            obj.entry("justMyCode").or_insert(json!(true));
            obj.insert("type".into(), json!("debugpy"));
            a
        }
        Family::Go => {
            let a = go_adapter()?;
            obj.entry("mode").or_insert(json!("debug"));
            obj.entry("outputMode").or_insert(json!("remote"));
            a
        }
        Family::Native => {
            let a = native_adapter(prefer)?;
            if request == "launch" {
                if let Some(cargo) = obj.remove("cargo") {
                    let program = cargo_build(&cargo, cwd.as_deref(), &say)?;
                    obj.insert("program".into(), json!(program.to_string_lossy()));
                } else if let Some(src) = obj.remove("compile").and_then(|v| v.as_str().map(PathBuf::from)) {
                    let program = compile_file(&src, &say)?;
                    obj.insert("program".into(), json!(program.to_string_lossy()));
                }
                if obj.get("program").and_then(Value::as_str).map(str::is_empty).unwrap_or(true) {
                    return Err("This configuration has no \"program\" to debug.".into());
                }
            }
            normalize_native(obj, a.native.unwrap_or(NativeKind::LldbDap));
            a
        }
    };
    say(format!("Starting {} …", adapter.name));
    Ok(Plan { adapter, request, args: cfg, cwd })
}

/// cppdbg / CodeLLDB style keys to what each native adapter understands.
fn normalize_native(obj: &mut Map<String, Value>, kind: NativeKind) {
    // cppdbg: "environment": [{ "name", "value" }]
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    if let Some(Value::Array(list)) = obj.remove("environment") {
        for e in list {
            if let (Some(n), Some(v)) = (e.get("name").and_then(Value::as_str), e.get("value").and_then(Value::as_str)) {
                env.insert(n.into(), v.into());
            }
        }
    }
    match obj.remove("env") {
        Some(Value::Object(m)) => env.extend(m.into_iter().map(|(k, v)| (k, v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))),
        Some(Value::Array(a)) => {
            for s in a.iter().filter_map(Value::as_str) {
                if let Some((k, v)) = s.split_once('=') {
                    env.insert(k.into(), v.into());
                }
            }
        }
        _ => {}
    }
    if !env.is_empty() {
        obj.insert(
            "env".into(),
            match kind {
                NativeKind::LldbDap => json!(env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>()),
                _ => json!(env),
            },
        );
    }
    if let Some(Value::String(s)) = obj.get("args").cloned() {
        obj.insert("args".into(), json!(s.split_whitespace().collect::<Vec<_>>()));
    }
    if kind == NativeKind::Gdb {
        // GDB starts the program as soon as it gets `launch`, which can race past breakpoints
        // sent after `initialized`. So it always stops at main, and Polyglot continues from
        // there unless the user asked to stop on entry (see `Session::auto_continue`).
        let stop = obj.remove("stopOnEntry").and_then(|v| v.as_bool()).unwrap_or(false);
        obj.insert("stopAtBeginningOfMainSubprogram".into(), json!(true));
        obj.insert("polyglotAutoContinue".into(), json!(!stop));
    }
    for k in ["MIMode", "miDebuggerPath", "setupCommands", "externalConsole", "preLaunchTask", "postDebugTask"] {
        obj.remove(k);
    }
}

fn pipe_lines(r: impl Read + Send + 'static, say: Sender<String>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for l in BufReader::new(r).lines().map_while(Result::ok) {
            let _ = say.send(l);
        }
    })
}

/// `cargo build --message-format=json` and pick the executable it made.
fn cargo_build(cargo: &Value, cwd: Option<&Path>, say: &dyn Fn(String)) -> Result<PathBuf, String> {
    let mut args: Vec<String> = cargo.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_else(|| vec!["build".into()]);
    args.push("--message-format=json-render-diagnostics".into());
    let filter_name = cargo.pointer("/filter/name").and_then(Value::as_str).map(str::to_string);
    let filter_kind = cargo.pointer("/filter/kind").and_then(Value::as_str).map(str::to_string);
    say(format!("> cargo {}", args.join(" ")));
    let cargo_bin = which("cargo", &search_dirs()).unwrap_or_else(|| PathBuf::from("cargo"));
    let mut cmd = command(cargo_bin);
    cmd.args(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    let mut child = cmd.spawn().map_err(|e| format!("Could not run cargo: {e}"))?;
    let (tx, rx) = channel::<String>();
    let t = pipe_lines(child.stderr.take().unwrap(), tx);
    let stdout = child.stdout.take().unwrap();
    let mut exes: Vec<(String, Vec<String>, PathBuf)> = vec![];
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        while let Ok(l) = rx.try_recv() {
            say(l);
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v.get("reason").and_then(Value::as_str) == Some("compiler-artifact") {
            if let Some(exe) = v.get("executable").and_then(Value::as_str) {
                let name = v.pointer("/target/name").and_then(Value::as_str).unwrap_or("").to_string();
                let kinds = v.pointer("/target/kind").and_then(Value::as_array).map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect()).unwrap_or_default();
                exes.push((name, kinds, PathBuf::from(exe)));
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let _ = t.join();
    while let Ok(l) = rx.try_recv() {
        say(l);
    }
    if !status.success() {
        return Err("cargo build failed (see the output above).".into());
    }
    exes.retain(|(n, k, _)| filter_name.as_ref().map(|f| f == n).unwrap_or(true) && filter_kind.as_ref().map(|f| k.contains(f)).unwrap_or(true));
    match exes.len() {
        0 => Err("cargo built no executable to debug. Add \"filter\" or a --bin to \"cargo\".\"args\".".into()),
        1 => Ok(exes.remove(0).2),
        _ => {
            // Several binaries: prefer the one named like the crate folder.
            let dir = cwd.and_then(|c| c.file_name()).map(|n| n.to_string_lossy().replace('-', "_")).unwrap_or_default();
            let i = exes.iter().position(|(n, _, _)| n.replace('-', "_") == dir).unwrap_or(0);
            say(format!("Several executables were built; debugging {}. Use \"cargo\": {{\"filter\": {{\"name\": …}}}} to choose.", exes[i].0));
            Ok(exes.remove(i).2)
        }
    }
}

/// Compile one C/C++/Objective-C (or a single Rust file) with debug info into a temp folder.
fn compile_file(src: &Path, say: &dyn Fn(String)) -> Result<PathBuf, String> {
    let ext = src.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let dirs = search_dirs();
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "program".into());
    // One folder per source file, so two main.c files don't overwrite each other's program.
    let tag = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        src.hash(&mut h);
        h.finish() & 0xffff_ffff
    };
    let out_dir = std::env::temp_dir().join("polyglot-debug").join(format!("{tag:08x}"));
    let _ = std::fs::create_dir_all(&out_dir);
    let out = out_dir.join(if cfg!(windows) { format!("{stem}.exe") } else { stem });
    let pick = |names: &[&str]| names.iter().find_map(|n| which(n, &dirs));
    let (compiler, mut args): (PathBuf, Vec<String>) = match ext.as_str() {
        "rs" => (pick(&["rustc"]).ok_or("rustc isn't installed")?, vec!["-g".into(), "-C".into(), "opt-level=0".into()]),
        "c" => (pick(&["cc", "clang", "gcc"]).ok_or("No C compiler found (cc, clang or gcc)")?, vec!["-g".into(), "-O0".into()]),
        "m" => (pick(&["clang", "cc"]).ok_or("No Objective-C compiler found (clang)")?, vec!["-g".into(), "-O0".into(), "-framework".into(), "Foundation".into()]),
        _ => (pick(&["c++", "clang++", "g++"]).ok_or("No C++ compiler found (c++, clang++ or g++)")?, vec!["-g".into(), "-O0".into(), "-std=c++17".into()]),
    };
    args.push("-o".into());
    args.push(out.to_string_lossy().into_owned());
    args.push(src.to_string_lossy().into_owned());
    say(format!("> {} {}", compiler.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), args.join(" ")));
    let o = command(&compiler).args(&args).current_dir(src.parent().unwrap_or(Path::new("."))).output().map_err(|e| format!("Could not run {}: {e}", compiler.display()))?;
    for l in String::from_utf8_lossy(&o.stdout).lines().chain(String::from_utf8_lossy(&o.stderr).lines()) {
        say(l.to_string());
    }
    if !o.status.success() {
        return Err("The build failed (see the output above).".into());
    }
    Ok(out)
}

// ------------------------------------------------------------------ connection

pub struct Connection {
    child: Option<Child>,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
}

fn free_port() -> Option<u16> {
    std::net::TcpListener::bind("127.0.0.1:0").ok()?.local_addr().ok().map(|a| a.port())
}

fn connect(plan: &Plan, out: &Sender<PrepMsg>) -> Result<Connection, String> {
    let a = &plan.adapter;
    let port = if a.tcp { free_port().ok_or("No free TCP port")? } else { 0 };
    let args: Vec<String> = a.args.iter().map(|s| s.replace("{port}", &port.to_string())).collect();
    let mut cmd = command(&a.cmd);
    cmd.args(&args).envs(a.env.iter().cloned()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(c) = plan.cwd.as_ref().filter(|c| c.is_dir()) {
        cmd.current_dir(c);
    }
    let mut child = cmd.spawn().map_err(|e| format!("Could not start {}: {e}", a.name))?;
    // The adapter's own complaints go to the debug console.
    if let Some(err) = child.stderr.take() {
        let out = out.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(err).lines().map_while(Result::ok) {
                if out.send(PrepMsg::Output(OutKind::Stderr, l)).is_err() {
                    break;
                }
            }
        });
    }
    if !a.tcp {
        let reader = Box::new(child.stdout.take().ok_or("no stdout")?);
        let writer = Box::new(child.stdin.take().ok_or("no stdin")?);
        return Ok(Connection { child: Some(child), reader, writer });
    }
    if let Some(o) = child.stdout.take() {
        let out = out.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(o).lines().map_while(Result::ok) {
                if out.send(PrepMsg::Output(OutKind::Info, l)).is_err() {
                    break;
                }
            }
        });
    }
    let t0 = std::time::Instant::now();
    loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                let w = s.try_clone().map_err(|e| e.to_string())?;
                return Ok(Connection { child: Some(child), reader: Box::new(s), writer: Box::new(w) });
            }
            Err(e) => {
                if let Ok(Some(st)) = child.try_wait() {
                    return Err(format!("{} exited ({st}) before it accepted a connection.", a.name));
                }
                if t0.elapsed() > std::time::Duration::from_secs(15) {
                    let _ = child.kill();
                    return Err(format!("Could not connect to {}: {e}", a.name));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

// ------------------------------------------------------------------ session

enum Incoming {
    Msg(Value),
    Closed,
}

#[derive(Debug, Clone)]
enum Req {
    Initialize,
    Launch,
    SetBreakpoints(PathBuf, Vec<usize>),
    ExceptionBreakpoints,
    ConfigurationDone,
    Threads,
    Stack(u64),
    Scopes(u64),
    Variables(u64, i64),
    Evaluate(u64, Option<usize>),
    Repl,
    SetVariable(u64, i64, String),
    Disconnect,
    Other,
}

pub struct Session {
    pub name: String,
    pub adapter: String,
    pub state: State,
    child: Option<Child>,
    out: Option<Sender<Vec<u8>>>,
    rx: Receiver<Incoming>,
    seq: i64,
    pending: HashMap<i64, Req>,
    caps: Value,
    request: String,
    args: Value,
    configured: bool,
    /// Bumped on every stop and continue; answers for an older stop are dropped.
    generation: u64,
    pub threads: Vec<(i64, String)>,
    pub thread: Option<i64>,
    pub frames: Vec<Frame>,
    pub frame: usize,
    pub scopes: Vec<Scope>,
    pub vars: HashMap<i64, Vec<Var>>,
    requested: HashSet<i64>,
    pub stop_reason: String,
    pub stop_text: Option<String>,
    disconnecting: Option<std::time::Instant>,
    /// Continue from the first stop (GDB's stop at main), unless it is at a breakpoint.
    auto_continue: bool,
}

impl Session {
    fn send(&mut self, command: &str, arguments: Value, req: Req) -> i64 {
        self.seq += 1;
        let seq = self.seq;
        let msg = json!({ "seq": seq, "type": "request", "command": command, "arguments": arguments });
        if trace() {
            eprintln!("dap → {msg}");
        }
        if let Some(out) = &self.out {
            let _ = out.send(serde_json::to_vec(&msg).unwrap_or_default());
        }
        self.pending.insert(seq, req);
        seq
    }

    fn respond(&mut self, request: &Value, success: bool, body: Value) {
        self.seq += 1;
        let msg = json!({
            "seq": self.seq, "type": "response", "request_seq": request.get("seq").cloned().unwrap_or(json!(0)),
            "command": request.get("command").cloned().unwrap_or(json!("")), "success": success, "body": body,
            "message": if success { Value::Null } else { json!("not supported by Polyglot") },
        });
        if let Some(out) = &self.out {
            let _ = out.send(serde_json::to_vec(&msg).unwrap_or_default());
        }
    }

    fn cap(&self, name: &str) -> bool {
        self.caps.get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn current_frame(&self) -> Option<&Frame> {
        self.frames.get(self.frame)
    }

    fn clear_stop(&mut self) {
        self.generation += 1;
        self.frames.clear();
        self.scopes.clear();
        self.vars.clear();
        self.requested.clear();
        self.stop_text = None;
    }
}

pub struct Debugger {
    ctx: Option<eframe::egui::Context>,
    pub breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    pub session: Option<Session>,
    prep: Option<(String, Receiver<PrepMsg>)>,
    pub console: Vec<(OutKind, String)>,
    /// A partial line of program output, waiting for its newline.
    partial: Option<(OutKind, String)>,
    pub watches: Vec<Watch>,
    pub exception_filters: Vec<ExceptionFilter>,
    /// The last configuration started, for Restart.
    pub last: Option<(Value, Vars)>,
    /// Bumped when the console changes, so the panel can scroll to the end.
    pub console_version: u64,
}

const CONSOLE_MAX: usize = 5000;

impl Debugger {
    pub fn new(ctx: Option<eframe::egui::Context>) -> Self {
        Self { ctx, breakpoints: BTreeMap::new(), session: None, prep: None, console: vec![], partial: None, watches: vec![], exception_filters: vec![], last: None, console_version: 0 }
    }

    fn repaint(&self) {
        if let Some(c) = &self.ctx {
            c.request_repaint();
        }
    }

    pub fn state(&self) -> Option<State> {
        if self.prep.is_some() {
            return Some(State::Preparing);
        }
        self.session.as_ref().map(|s| s.state)
    }

    pub fn active(&self) -> bool {
        self.state().is_some()
    }

    pub fn session_name(&self) -> Option<String> {
        self.prep.as_ref().map(|p| p.0.clone()).or_else(|| self.session.as_ref().map(|s| s.name.clone()))
    }

    pub fn log(&mut self, kind: OutKind, text: impl Into<String>) {
        let text = text.into();
        if matches!(kind, OutKind::Stdout | OutKind::Stderr) {
            // Program output arrives in chunks: join them into lines.
            let mut buf = match self.partial.take() {
                Some((k, s)) if k == kind => s,
                Some((k, s)) => {
                    self.console.push((k, s));
                    String::new()
                }
                None => String::new(),
            };
            buf.push_str(&text);
            let mut parts: Vec<&str> = buf.split('\n').collect();
            let last = parts.pop().unwrap_or("");
            for p in parts {
                self.console.push((kind, p.trim_end_matches('\r').to_string()));
            }
            if !last.is_empty() {
                self.partial = Some((kind, last.to_string()));
            }
        } else {
            if let Some(p) = self.partial.take() {
                self.console.push(p);
            }
            for l in text.trim_end_matches('\n').split('\n') {
                self.console.push((kind, l.trim_end_matches('\r').to_string()));
            }
        }
        if self.console.len() > CONSOLE_MAX {
            self.console.drain(..self.console.len() - CONSOLE_MAX);
        }
        self.console_version += 1;
    }

    /// Lines shown in the console, including a partial last line.
    pub fn console_lines(&self) -> impl Iterator<Item = &(OutKind, String)> {
        self.console.iter().chain(self.partial.iter())
    }

    pub fn clear_console(&mut self) {
        self.console.clear();
        self.partial = None;
        self.console_version += 1;
    }

    // ---- breakpoints

    pub fn breakpoint(&self, path: &Path, line: usize) -> Option<&Breakpoint> {
        self.breakpoints.get(path)?.iter().find(|b| b.line == line)
    }

    pub fn toggle_breakpoint(&mut self, path: &Path, line: usize) {
        let list = self.breakpoints.entry(path.to_path_buf()).or_default();
        if let Some(i) = list.iter().position(|b| b.line == line) {
            list.remove(i);
        } else {
            list.push(Breakpoint { line, enabled: true, ..Default::default() });
            list.sort_by_key(|b| b.line);
        }
        if list.is_empty() {
            self.breakpoints.remove(path);
        }
        self.sync_file(path);
    }

    pub fn edit_breakpoint(&mut self, path: &Path, line: usize, f: impl FnOnce(&mut Breakpoint)) {
        let list = self.breakpoints.entry(path.to_path_buf()).or_default();
        if !list.iter().any(|b| b.line == line) {
            list.push(Breakpoint { line, enabled: true, ..Default::default() });
            list.sort_by_key(|b| b.line);
        }
        if let Some(b) = list.iter_mut().find(|b| b.line == line) {
            f(b);
        }
        self.sync_file(path);
    }

    pub fn remove_all_breakpoints(&mut self) {
        let files: Vec<PathBuf> = self.breakpoints.keys().cloned().collect();
        self.breakpoints.clear();
        for f in files {
            self.sync_file(&f);
        }
    }

    /// Keep breakpoints on their lines after an edit: `old` and `new` are the text before and after.
    pub fn shift_for_edit(&mut self, path: &Path, old: &str, new: &str) {
        let (old_lines, new_lines) = (old.matches('\n').count() + 1, new.matches('\n').count() + 1);
        if old_lines == new_lines {
            return;
        }
        let p = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
        let p = (0..=p).rev().find(|&i| old.is_char_boundary(i)).unwrap_or(0);
        let line = old[..p].matches('\n').count();
        // An edit at the very start of a line moves that line too.
        let at_line_start = p == 0 || old.as_bytes()[p - 1] == b'\n';
        let first = if at_line_start { line } else { line + 1 };
        self.shift(path, first, new_lines as isize - old_lines as isize, new_lines);
    }

    /// Move breakpoints on lines `first..` (0-based) by `delta` lines.
    pub fn shift(&mut self, path: &Path, first: usize, delta: isize, new_lines: usize) {
        let Some(list) = self.breakpoints.get_mut(path) else { return };
        for b in list.iter_mut() {
            if b.line >= first {
                b.line = (b.line as isize + delta).max(first as isize) as usize;
            }
        }
        list.sort_by_key(|b| b.line);
        list.dedup_by_key(|b| b.line);
        list.retain(|b| b.line < new_lines);
    }

    /// Send a file's breakpoints to the running adapter (after a toggle, or on save).
    pub fn sync_file(&mut self, path: &Path) {
        let Some(s) = self.session.as_mut().filter(|s| s.configured) else { return };
        let list: Vec<Breakpoint> = self.breakpoints.get(path).cloned().unwrap_or_default();
        send_breakpoints(s, path, &list);
    }

    pub fn set_exception_filter(&mut self, id: &str, on: bool) {
        if let Some(f) = self.exception_filters.iter_mut().find(|f| f.id == id) {
            f.on = on;
        }
        let filters: Vec<String> = self.exception_filters.iter().filter(|f| f.on).map(|f| f.id.clone()).collect();
        if let Some(s) = self.session.as_mut().filter(|s| s.configured) {
            s.send("setExceptionBreakpoints", json!({ "filters": filters }), Req::ExceptionBreakpoints);
        }
    }

    // ---- starting and stopping

    pub fn start(&mut self, config: Value, vars: Vars) {
        if self.active() {
            self.stop();
            self.reap();
        }
        let name = config.get("name").and_then(Value::as_str).unwrap_or("Debug").to_string();
        self.last = Some((config.clone(), vars.clone()));
        self.clear_console();
        self.log(OutKind::Info, format!("● {name}"));
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::Builder::new()
            .name("debug-prepare".into())
            .spawn(move || {
                let msg = match prepare(config, &vars, &tx) {
                    Ok(plan) => match connect(&plan, &tx) {
                        Ok(c) => PrepMsg::Ready(plan, c),
                        Err(e) => PrepMsg::Failed(e),
                    },
                    Err(e) => PrepMsg::Failed(e),
                };
                let _ = tx.send(msg);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .ok();
        self.prep = Some((name, rx));
    }

    pub fn restart(&mut self) {
        if let Some((c, v)) = self.last.clone() {
            self.start(c, v);
        }
    }

    /// End the session (terminating a launched program).
    pub fn stop(&mut self) {
        if self.prep.take().is_some() {
            self.log(OutKind::Info, "Cancelled.");
        }
        let Some(s) = self.session.as_mut() else { return };
        if s.disconnecting.is_some() {
            // Second press: don't wait for the adapter.
            if let Some(mut c) = s.child.take() {
                let _ = c.kill();
            }
            return;
        }
        let terminate = s.request == "launch";
        s.send("disconnect", json!({ "restart": false, "terminateDebuggee": terminate }), Req::Disconnect);
        s.disconnecting = Some(std::time::Instant::now());
    }

    /// Kill a session that is going away (used before a restart and on quit).
    fn reap(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.out = None;
            if let Some(mut c) = s.child.take() {
                let t0 = std::time::Instant::now();
                while t0.elapsed() < std::time::Duration::from_millis(300) {
                    if let Ok(Some(_)) = c.try_wait() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn running_thread(&self) -> Option<(i64, &Session)> {
        let s = self.session.as_ref()?;
        let t = s.thread.or_else(|| s.threads.first().map(|t| t.0)).unwrap_or(1);
        Some((t, s))
    }

    fn step(&mut self, command: &str) {
        let Some((t, _)) = self.running_thread() else { return };
        let Some(s) = self.session.as_mut().filter(|s| s.state == State::Stopped) else { return };
        s.send(command, json!({ "threadId": t }), Req::Other);
        s.state = State::Running;
        s.clear_stop();
        self.repaint();
    }

    pub fn continue_(&mut self) {
        self.step("continue");
    }
    pub fn step_over(&mut self) {
        self.step("next");
    }
    pub fn step_in(&mut self) {
        self.step("stepIn");
    }
    pub fn step_out(&mut self) {
        self.step("stepOut");
    }

    pub fn pause(&mut self) {
        let Some((t, _)) = self.running_thread() else { return };
        if let Some(s) = self.session.as_mut().filter(|s| s.state == State::Running) {
            s.send("pause", json!({ "threadId": t }), Req::Other);
        }
    }

    /// Show another frame of the call stack: its variables, and its line in the editor.
    pub fn select_frame(&mut self, i: usize) -> Option<(PathBuf, usize)> {
        let s = self.session.as_mut()?;
        let f = s.frames.get(i)?.clone();
        s.frame = i;
        s.scopes.clear();
        s.vars.clear();
        s.requested.clear();
        let g = s.generation;
        s.send("scopes", json!({ "frameId": f.id }), Req::Scopes(g));
        self.evaluate_watches();
        f.path.map(|p| (p, f.line.saturating_sub(1)))
    }

    pub fn select_thread(&mut self, id: i64) {
        let Some(s) = self.session.as_mut() else { return };
        s.thread = Some(id);
        if s.state == State::Stopped {
            s.clear_stop();
            let g = s.generation;
            s.send("stackTrace", json!({ "threadId": id, "startFrame": 0, "levels": 200 }), Req::Stack(g));
        }
    }

    /// Children of a variable (or scope), asked for on first use.
    pub fn children(&mut self, reference: i64) -> Option<&Vec<Var>> {
        let s = self.session.as_mut()?;
        if reference > 0 && !s.vars.contains_key(&reference) && s.requested.insert(reference) {
            let g = s.generation;
            s.send("variables", json!({ "variablesReference": reference }), Req::Variables(g, reference));
        }
        self.session.as_ref()?.vars.get(&reference)
    }

    pub fn can_set_variable(&self) -> bool {
        self.session.as_ref().map(|s| s.cap("supportsSetVariable")).unwrap_or(false)
    }

    pub fn set_variable(&mut self, parent: i64, name: &str, value: &str) {
        let Some(s) = self.session.as_mut().filter(|s| s.state == State::Stopped) else { return };
        let g = s.generation;
        s.send("setVariable", json!({ "variablesReference": parent, "name": name, "value": value }), Req::SetVariable(g, parent, name.into()));
    }

    /// Evaluate an expression typed in the debug console.
    pub fn repl(&mut self, expr: &str) {
        self.log(OutKind::Input, format!("› {expr}"));
        let Some(s) = self.session.as_mut() else {
            self.log(OutKind::Error, "No debug session is running.");
            return;
        };
        let frame = s.current_frame().map(|f| f.id);
        // GDB treats console input as GDB commands; like lldb-dap, Polyglot evaluates it as an
        // expression and runs it as a command only with a leading backtick.
        let (expr, context) = match (s.adapter.as_str(), expr.strip_prefix('`')) {
            ("GDB", Some(cmd)) => (cmd, "repl"),
            ("GDB", None) => (expr, "watch"),
            _ => (expr, "repl"),
        };
        let mut args = json!({ "expression": expr, "context": context });
        if let Some(f) = frame {
            args["frameId"] = json!(f);
        }
        s.send("evaluate", args, Req::Repl);
    }

    pub fn add_watch(&mut self, expr: String) {
        self.watches.push(Watch { expr, ..Default::default() });
        self.evaluate_watches();
    }

    pub fn evaluate_watches(&mut self) {
        let Some(s) = self.session.as_mut().filter(|s| s.state == State::Stopped) else {
            for w in &mut self.watches {
                w.value = None;
                w.reference = 0;
            }
            return;
        };
        let frame = s.current_frame().map(|f| f.id);
        let g = s.generation;
        for (i, w) in self.watches.iter().enumerate() {
            let mut args = json!({ "expression": w.expr, "context": "watch" });
            if let Some(f) = frame {
                args["frameId"] = json!(f);
            }
            s.send("evaluate", args, Req::Evaluate(g, Some(i)));
        }
    }

    /// Where execution is stopped in this file (0-based line), and whether it's the top frame.
    pub fn stop_line(&self, path: &Path) -> Option<(usize, bool)> {
        let s = self.session.as_ref().filter(|s| s.state == State::Stopped)?;
        let f = s.current_frame()?;
        (f.path.as_deref() == Some(path)).then(|| (f.line.saturating_sub(1), s.frame == 0))
    }

    // ---- the message loop

    pub fn poll(&mut self) -> Vec<Event> {
        let mut events = vec![];
        if let Some((_, rx)) = &self.prep {
            let mut msgs = vec![];
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
            for m in msgs {
                match m {
                    PrepMsg::Output(k, s) => self.log(k, s),
                    PrepMsg::Failed(e) => {
                        self.prep = None;
                        self.log(OutKind::Error, e.clone());
                        events.push(Event::Message(e));
                        events.push(Event::Ended);
                    }
                    PrepMsg::Ready(plan, conn) => {
                        let name = self.prep.take().map(|p| p.0).unwrap_or_default();
                        self.begin(name, plan, conn);
                    }
                }
            }
        }
        let mut msgs = vec![];
        let mut closed = false;
        if let Some(s) = &self.session {
            while let Ok(m) = s.rx.try_recv() {
                match m {
                    Incoming::Msg(v) => msgs.push(v),
                    Incoming::Closed => closed = true,
                }
            }
        }
        for v in msgs {
            self.handle(v, &mut events);
        }
        // A disconnect that the adapter never answered.
        let overdue = self.session.as_ref().and_then(|s| s.disconnecting).map(|t| t.elapsed() > std::time::Duration::from_secs(3)).unwrap_or(false);
        if closed || overdue {
            self.end(&mut events);
        } else if self.session.as_ref().map(|s| s.disconnecting.is_some()).unwrap_or(false) {
            if let Some(c) = &self.ctx {
                c.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
        events
    }

    fn end(&mut self, events: &mut Vec<Event>) {
        if self.session.is_none() {
            return;
        }
        self.reap();
        self.log(OutKind::Info, "Debugging ended.");
        for w in &mut self.watches {
            w.value = None;
        }
        for list in self.breakpoints.values_mut() {
            for b in list {
                b.verified = None;
                b.message = None;
            }
        }
        events.push(Event::Ended);
    }

    fn begin(&mut self, name: String, plan: Plan, conn: Connection) {
        let Connection { child, reader, writer } = conn;
        let (out_tx, out_rx) = channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("dap-write".into())
            .spawn(move || {
                let mut w = std::io::BufWriter::new(writer);
                while let Ok(body) = out_rx.recv() {
                    if write!(w, "Content-Length: {}\r\n\r\n", body.len()).is_err() || w.write_all(&body).is_err() || w.flush().is_err() {
                        break;
                    }
                }
            })
            .ok();
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::Builder::new()
            .name("dap-read".into())
            .spawn(move || {
                let mut r = BufReader::new(reader);
                loop {
                    let m = read_message(&mut r);
                    let done = m.is_none();
                    if tx.send(m.map(Incoming::Msg).unwrap_or(Incoming::Closed)).is_err() || done {
                        if let Some(c) = &ctx {
                            c.request_repaint();
                        }
                        break;
                    }
                    if let Some(c) = &ctx {
                        c.request_repaint();
                    }
                }
            })
            .ok();
        let mut s = Session {
            name,
            adapter: plan.adapter.name.clone(),
            state: State::Starting,
            child,
            out: Some(out_tx),
            rx,
            seq: 0,
            pending: HashMap::new(),
            caps: json!({}),
            request: plan.request.clone(),
            args: plan.args,
            configured: false,
            generation: 0,
            threads: vec![],
            thread: None,
            frames: vec![],
            frame: 0,
            scopes: vec![],
            vars: HashMap::new(),
            requested: HashSet::new(),
            stop_reason: String::new(),
            stop_text: None,
            disconnecting: None,
            auto_continue: false,
        };
        if let Some(o) = s.args.as_object_mut() {
            s.auto_continue = o.remove("polyglotAutoContinue").and_then(|v| v.as_bool()).unwrap_or(false);
        }
        s.send(
            "initialize",
            json!({
                "clientID": "polyglot", "clientName": "Polyglot", "adapterID": plan.adapter.id, "locale": "en",
                "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path",
                "supportsVariableType": true, "supportsVariablePaging": false, "supportsRunInTerminalRequest": false,
                "supportsMemoryReferences": false, "supportsProgressReporting": false, "supportsInvalidatedEvent": true,
                "supportsStartDebuggingRequest": false,
            }),
            Req::Initialize,
        );
        self.session = Some(s);
    }

    fn handle(&mut self, v: Value, events: &mut Vec<Event>) {
        if trace() {
            eprintln!("dap ← {v}");
        }
        match v.get("type").and_then(Value::as_str) {
            Some("response") => self.on_response(v, events),
            Some("event") => self.on_event(v, events),
            Some("request") => {
                // Reverse requests (runInTerminal, startDebugging): not supported, say so.
                if let Some(s) = self.session.as_mut() {
                    s.respond(&v, false, json!({}));
                }
            }
            _ => {}
        }
    }

    fn on_response(&mut self, v: Value, events: &mut Vec<Event>) {
        let Some(s) = self.session.as_mut() else { return };
        let seq = v.get("request_seq").and_then(Value::as_i64).unwrap_or(-1);
        let Some(req) = s.pending.remove(&seq) else { return };
        let ok = v.get("success").and_then(Value::as_bool).unwrap_or(false);
        let body = v.get("body").cloned().unwrap_or(Value::Null);
        let error = || {
            v.pointer("/body/error/format").and_then(Value::as_str).or_else(|| v.get("message").and_then(Value::as_str)).unwrap_or("failed").to_string()
        };
        let current = |g: u64, s: &Session| g == s.generation;
        match req {
            Req::Initialize => {
                if !ok {
                    let e = format!("The debug adapter refused to start: {}", error());
                    self.log(OutKind::Error, e.clone());
                    events.push(Event::Message(e));
                    self.stop();
                    return;
                }
                s.caps = body.clone();
                let filters: Vec<ExceptionFilter> = body
                    .get("exceptionBreakpointFilters")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|f| {
                                Some(ExceptionFilter { id: f.get("filter")?.as_str()?.into(), label: f.get("label").and_then(Value::as_str).unwrap_or("").into(), on: f.get("default").and_then(Value::as_bool).unwrap_or(false) })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                // Keep the user's choices for filters seen before.
                let old = std::mem::take(&mut self.exception_filters);
                self.exception_filters = filters.into_iter().map(|mut f| {
                    if let Some(o) = old.iter().find(|o| o.id == f.id) {
                        f.on = o.on;
                    }
                    f
                }).collect();
                let s = self.session.as_mut().unwrap();
                let (cmd, args) = (s.request.clone(), s.args.clone());
                s.send(&cmd, args, Req::Launch);
            }
            Req::Launch => {
                if !ok {
                    let e = error();
                    self.log(OutKind::Error, e.clone());
                    events.push(Event::Message(e));
                    self.stop();
                } else if s.state == State::Starting {
                    s.state = State::Running;
                }
            }
            Req::SetBreakpoints(path, lines) => {
                let results = body.get("breakpoints").and_then(Value::as_array).cloned().unwrap_or_default();
                if let Some(list) = self.breakpoints.get_mut(&path) {
                    for (k, line) in lines.iter().enumerate() {
                        let Some(b) = list.iter_mut().find(|b| b.line == *line) else { continue };
                        let r = results.get(k);
                        b.verified = Some(ok && r.and_then(|r| r.get("verified")).and_then(Value::as_bool).unwrap_or(ok));
                        b.message = r.and_then(|r| r.get("message")).and_then(Value::as_str).map(str::to_string);
                        // The adapter may move a breakpoint to the next line with code.
                        if let Some(nl) = r.and_then(|r| r.get("line")).and_then(Value::as_u64) {
                            let nl = (nl as usize).saturating_sub(1);
                            if nl != b.line && !lines.contains(&nl) {
                                b.line = nl;
                            }
                        }
                    }
                    list.sort_by_key(|b| b.line);
                    list.dedup_by_key(|b| b.line);
                }
            }
            Req::ConfigurationDone | Req::ExceptionBreakpoints => {}
            Req::Other => {
                if !ok {
                    self.log(OutKind::Error, error());
                }
            }
            Req::Disconnect => {
                self.end(events);
            }
            Req::Threads => {
                s.threads = body.get("threads").and_then(Value::as_array).map(|a| {
                    a.iter().filter_map(|t| Some((t.get("id")?.as_i64()?, t.get("name").and_then(Value::as_str).unwrap_or("").to_string()))).collect()
                }).unwrap_or_default();
                if s.thread.is_none() {
                    s.thread = s.threads.first().map(|t| t.0);
                }
            }
            Req::Stack(g) => {
                if !current(g, s) {
                    return;
                }
                s.frames = body.get("stackFrames").and_then(Value::as_array).map(|a| {
                    a.iter().filter_map(|f| {
                        Some(Frame {
                            id: f.get("id")?.as_i64()?,
                            name: f.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                            path: f.pointer("/source/path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p))),
                            line: f.get("line").and_then(Value::as_u64).unwrap_or(0) as usize,
                            column: f.get("column").and_then(Value::as_u64).unwrap_or(0) as usize,
                        })
                    }).collect()
                }).unwrap_or_default();
                if std::mem::take(&mut s.auto_continue) {
                    let top = s.frames.first().cloned();
                    let at_bp = top.as_ref().and_then(|f| Some((f.path.clone()?, f.line.checked_sub(1)?))).map(|(p, l)| self.breakpoints.get(&p).map(|list| list.iter().any(|b| b.enabled && b.line == l)).unwrap_or(false)).unwrap_or(false);
                    if !at_bp {
                        self.continue_();
                        return;
                    }
                }
                let Some(s) = self.session.as_mut() else { return };
                // Show the first frame that has source code (skip runtime internals).
                s.frame = s.frames.iter().position(|f| f.path.as_ref().map(|p| p.is_file()).unwrap_or(false)).unwrap_or(0);
                if let Some(f) = s.frames.get(s.frame).cloned() {
                    if let Some(p) = f.path {
                        events.push(Event::Show(p, f.line.saturating_sub(1)));
                    }
                    s.send("scopes", json!({ "frameId": f.id }), Req::Scopes(g));
                }
                self.evaluate_watches();
            }
            Req::Scopes(g) => {
                if !current(g, s) {
                    return;
                }
                s.scopes = body.get("scopes").and_then(Value::as_array).map(|a| {
                    a.iter().filter_map(|sc| {
                        Some(Scope {
                            name: sc.get("name")?.as_str()?.to_string(),
                            reference: sc.get("variablesReference")?.as_i64()?,
                            expensive: sc.get("expensive").and_then(Value::as_bool).unwrap_or(false),
                        })
                    }).collect()
                }).unwrap_or_default();
                let wanted: Vec<i64> = s.scopes.iter().filter(|sc| !sc.expensive).map(|sc| sc.reference).collect();
                for r in wanted {
                    self.children(r);
                }
            }
            Req::Variables(g, r) => {
                if !current(g, s) {
                    return;
                }
                let vars = body.get("variables").and_then(Value::as_array).map(|a| a.iter().filter_map(parse_var).collect()).unwrap_or_default();
                s.vars.insert(r, vars);
            }
            Req::SetVariable(g, parent, name) => {
                if !ok {
                    self.log(OutKind::Error, format!("Could not set {name}: {}", error()));
                } else if current(g, s) {
                    if let Some(v) = s.vars.get_mut(&parent).and_then(|l| l.iter_mut().find(|v| v.name == name)) {
                        v.value = body.get("value").and_then(Value::as_str).unwrap_or("").to_string();
                        v.reference = body.get("variablesReference").and_then(Value::as_i64).unwrap_or(0);
                    }
                    self.evaluate_watches();
                }
            }
            Req::Evaluate(g, Some(i)) => {
                if !current(g, s) {
                    return;
                }
                if let Some(w) = self.watches.get_mut(i) {
                    if ok {
                        w.value = Some(Ok(body.get("result").and_then(Value::as_str).unwrap_or("").to_string()));
                        w.reference = body.get("variablesReference").and_then(Value::as_i64).unwrap_or(0);
                    } else {
                        w.value = Some(Err(error()));
                        w.reference = 0;
                    }
                }
            }
            Req::Evaluate(_, None) => {}
            Req::Repl => {
                if ok {
                    let r = body.get("result").and_then(Value::as_str).unwrap_or("").to_string();
                    if !r.is_empty() {
                        self.log(OutKind::Result, r);
                    }
                } else {
                    self.log(OutKind::Error, error());
                }
            }
        }
    }

    fn on_event(&mut self, v: Value, _events: &mut Vec<Event>) {
        let ev = v.get("event").and_then(Value::as_str).unwrap_or("").to_string();
        let body = v.get("body").cloned().unwrap_or(Value::Null);
        match ev.as_str() {
            "initialized" => {
                let Some(s) = self.session.as_mut() else { return };
                s.configured = true;
                let files: Vec<(PathBuf, Vec<Breakpoint>)> = self.breakpoints.iter().map(|(p, l)| (p.clone(), l.clone())).collect();
                for (p, list) in files {
                    send_breakpoints(s, &p, &list);
                }
                if !self.exception_filters.is_empty() {
                    let filters: Vec<String> = self.exception_filters.iter().filter(|f| f.on).map(|f| f.id.clone()).collect();
                    s.send("setExceptionBreakpoints", json!({ "filters": filters }), Req::ExceptionBreakpoints);
                }
                if s.cap("supportsConfigurationDoneRequest") {
                    s.send("configurationDone", json!({}), Req::ConfigurationDone);
                }
            }
            "output" => {
                let cat = body.get("category").and_then(Value::as_str).unwrap_or("console");
                let text = body.get("output").and_then(Value::as_str).unwrap_or("").to_string();
                let kind = match cat {
                    "stdout" => OutKind::Stdout,
                    "stderr" => OutKind::Stderr,
                    "telemetry" => return,
                    "important" => OutKind::Error,
                    _ => OutKind::Info,
                };
                self.log(kind, text);
            }
            "stopped" => {
                let Some(s) = self.session.as_mut() else { return };
                s.state = State::Stopped;
                s.clear_stop();
                s.stop_reason = body.get("reason").and_then(Value::as_str).unwrap_or("paused").to_string();
                s.stop_text = body.get("text").and_then(Value::as_str).or_else(|| body.get("description").and_then(Value::as_str)).map(str::to_string);
                if let Some(t) = body.get("threadId").and_then(Value::as_i64) {
                    s.thread = Some(t);
                }
                s.send("threads", json!({}), Req::Threads);
                let t = s.thread.unwrap_or(1);
                let g = s.generation;
                s.send("stackTrace", json!({ "threadId": t, "startFrame": 0, "levels": 200 }), Req::Stack(g));
                if s.stop_reason == "exception" {
                    let what = s.stop_text.clone().unwrap_or_else(|| "Exception".into());
                    self.log(OutKind::Error, format!("Paused on exception: {what}"));
                }
            }
            "continued" => {
                if let Some(s) = self.session.as_mut() {
                    if s.state == State::Stopped {
                        s.state = State::Running;
                        s.clear_stop();
                    }
                }
                self.evaluate_watches();
            }
            "thread" => {
                if let Some(s) = self.session.as_mut() {
                    let id = body.get("threadId").and_then(Value::as_i64).unwrap_or(0);
                    if body.get("reason").and_then(Value::as_str) == Some("exited") {
                        s.threads.retain(|t| t.0 != id);
                        if s.thread == Some(id) {
                            s.thread = s.threads.first().map(|t| t.0);
                        }
                    } else if !s.threads.iter().any(|t| t.0 == id) {
                        s.threads.push((id, format!("Thread {id}")));
                        s.thread.get_or_insert(id);
                    }
                }
            }
            "breakpoint" => {
                let Some(bp) = body.get("breakpoint") else { return };
                let (Some(path), Some(line)) = (bp.pointer("/source/path").and_then(Value::as_str), bp.get("line").and_then(Value::as_u64)) else { return };
                let verified = bp.get("verified").and_then(Value::as_bool);
                if let Some(b) = self.breakpoints.get_mut(Path::new(path)).and_then(|l| l.iter_mut().find(|b| b.line + 1 == line as usize)) {
                    b.verified = verified.or(b.verified);
                }
            }
            "exited" => {
                let code = body.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
                self.log(OutKind::Info, format!("Program exited with code {code}."));
            }
            "terminated" => {
                if let Some(s) = self.session.as_mut() {
                    if s.disconnecting.is_none() {
                        s.send("disconnect", json!({ "restart": false }), Req::Disconnect);
                        s.disconnecting = Some(std::time::Instant::now());
                    }
                }
            }
            "invalidated" => {
                if let Some(s) = self.session.as_mut().filter(|s| s.state == State::Stopped) {
                    let t = s.thread.unwrap_or(1);
                    s.clear_stop();
                    let g = s.generation;
                    s.send("stackTrace", json!({ "threadId": t, "startFrame": 0, "levels": 200 }), Req::Stack(g));
                }
            }
            _ => {}
        }
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        if let Some(s) = self.session.as_mut() {
            if let Some(c) = s.child.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// `POLYGLOT_DAP_TRACE=1` prints every protocol message to stderr.
fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("POLYGLOT_DAP_TRACE").is_some())
}

fn send_breakpoints(s: &mut Session, path: &Path, list: &[Breakpoint]) {
    let enabled: Vec<&Breakpoint> = list.iter().filter(|b| b.enabled).collect();
    let bps: Vec<Value> = enabled
        .iter()
        .map(|b| {
            let mut o = json!({ "line": b.line + 1 });
            if !b.condition.trim().is_empty() {
                o["condition"] = json!(b.condition.trim());
            }
            if !b.log.trim().is_empty() {
                o["logMessage"] = json!(b.log.trim());
            }
            o
        })
        .collect();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    s.send(
        "setBreakpoints",
        json!({ "source": { "name": name, "path": path.to_string_lossy() }, "breakpoints": bps, "lines": enabled.iter().map(|b| b.line + 1).collect::<Vec<_>>(), "sourceModified": false }),
        Req::SetBreakpoints(path.to_path_buf(), enabled.iter().map(|b| b.line).collect()),
    );
}

fn parse_var(v: &Value) -> Option<Var> {
    Some(Var {
        name: v.get("name")?.as_str()?.to_string(),
        value: v.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
        ty: v.get("type").and_then(Value::as_str).unwrap_or("").to_string(),
        reference: v.get("variablesReference").and_then(Value::as_i64).unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc() {
        let s = r#"{
            // Use IntelliSense to learn about possible attributes.
            "version": "0.2.0", /* block */
            "configurations": [
                { "name": "a // not a comment", "type": "python", "args": ["x",], },
            ],
        }"#;
        let v: Value = serde_json::from_str(&strip_jsonc(s)).unwrap();
        assert_eq!(v["configurations"][0]["name"], "a // not a comment");
        assert_eq!(v["configurations"][0]["args"][0], "x");
        let s2 = r#"{"a": "q\"uote, }", "b": [1, 2, /* c */ ]}"#;
        let v: Value = serde_json::from_str(&strip_jsonc(s2)).unwrap();
        assert_eq!(v["a"], "q\"uote, }");
        assert_eq!(v["b"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn variables() {
        let vars = Vars { workspace: Some(PathBuf::from("/w/proj")), file: Some(PathBuf::from("/w/proj/src/app.py")), line: 3, selected: String::new() };
        assert_eq!(vars.substitute("${workspaceFolder}/x"), "/w/proj/x");
        assert_eq!(vars.substitute("${fileBasenameNoExtension}${fileExtname}"), "app.py");
        assert_eq!(vars.substitute("${relativeFile}:${lineNumber}"), "src/app.py:3");
        assert_eq!(vars.substitute("${unknown} ${"), "${unknown} ${");
        let mut v = json!({ "program": "${file}", "args": ["${fileDirname}"] });
        vars.substitute_all(&mut v);
        assert_eq!(v["args"][0], "/w/proj/src");
    }

    #[test]
    fn normalize() {
        let mut o = json!({ "type": "cppdbg", "MIMode": "gdb", "environment": [{ "name": "A", "value": "1" }], "stopOnEntry": true, "args": "a b" });
        normalize_native(o.as_object_mut().unwrap(), NativeKind::Gdb);
        assert_eq!(o["env"]["A"], "1");
        assert_eq!(o["stopAtBeginningOfMainSubprogram"], true);
        assert_eq!(o["args"][1], "b");
        assert!(o.get("MIMode").is_none());
        let mut o = json!({ "env": { "A": "1" } });
        normalize_native(o.as_object_mut().unwrap(), NativeKind::LldbDap);
        assert_eq!(o["env"][0], "A=1");
    }

    #[test]
    fn shift_breakpoints() {
        let mut d = Debugger::new(None);
        let p = PathBuf::from("/x.py");
        let lines = |d: &Debugger| d.breakpoints[&p].iter().map(|b| b.line).collect::<Vec<_>>();
        d.toggle_breakpoint(&p, 3);
        d.toggle_breakpoint(&p, 1);
        let t0 = "a\nb\nc\nd\ne";
        // Enter at the start of line 3 (0-based) moves it down.
        let t1 = "a\nb\nc\n\nd\ne";
        d.shift_for_edit(&p, t0, t1);
        assert_eq!(lines(&d), vec![1, 4]);
        // Undo moves it back.
        d.shift_for_edit(&p, t1, t0);
        assert_eq!(lines(&d), vec![1, 3]);
        // Enter at the end of line 1 keeps line 1, moves line 3.
        d.shift_for_edit(&p, t0, "a\nb\n\nc\nd\ne");
        assert_eq!(lines(&d), vec![1, 4]);
        // Deleting lines 2..=4 pulls the breakpoint up to the join.
        d.shift_for_edit(&p, "a\nb\n\nc\nd\ne", "a\nb\ne");
        assert_eq!(lines(&d), vec![1, 2]);
        d.toggle_breakpoint(&p, 1);
        d.toggle_breakpoint(&p, 2);
        assert!(d.breakpoints.is_empty());
    }

    /// Drive a session until `done` says so or time runs out.
    fn run_until(d: &mut Debugger, secs: u64, mut done: impl FnMut(&mut Debugger, &[Event]) -> bool) -> bool {
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(secs) {
            let ev = d.poll();
            if done(d, &ev) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    fn scenario(dir: &Path, file: &Path, bp_line: usize, expect_var: &str, expect_value: &str) {
        scenario_with(dir, file, bp_line, expect_var, expect_value, current_file_config(file).unwrap());
    }

    fn scenario_with(dir: &Path, file: &Path, bp_line: usize, expect_var: &str, expect_value: &str, cfg: Value) {
        let mut d = Debugger::new(None);
        d.toggle_breakpoint(file, bp_line);
        d.start(cfg, Vars { workspace: Some(dir.to_path_buf()), file: Some(file.to_path_buf()), ..Default::default() });
        let stopped = run_until(&mut d, 120, |d, ev| {
            for e in ev {
                if let Event::Message(m) = e {
                    panic!("{m}\n{:#?}", d.console);
                }
            }
            d.state() == Some(State::Stopped) && !d.session.as_ref().unwrap().frames.is_empty()
        });
        assert!(stopped, "never stopped: {:#?}", d.console);
        let s = d.session.as_ref().unwrap();
        let f = s.current_frame().unwrap();
        assert_eq!(f.line, bp_line + 1, "{:?}", s.frames);
        assert_eq!(d.breakpoints[file][0].verified, Some(true));
        // Locals arrive.
        let found = run_until(&mut d, 20, |d, _| {
            let s = d.session.as_ref().unwrap();
            s.scopes.first().and_then(|sc| s.vars.get(&sc.reference)).map(|v| v.iter().any(|v| v.name == expect_var && v.value.contains(expect_value))).unwrap_or(false)
        });
        assert!(found, "no {expect_var}: {:#?}", d.session.as_ref().unwrap().vars);
        // Step over moves one line.
        d.step_over();
        assert!(run_until(&mut d, 20, |d, _| d.state() == Some(State::Stopped) && d.session.as_ref().unwrap().current_frame().map(|f| f.line == bp_line + 2).unwrap_or(false)), "step: {:#?}", d.console);
        d.repl(expect_var);
        assert!(run_until(&mut d, 20, |d, _| d.console.iter().any(|(k, l)| *k == OutKind::Result && l.contains("41"))), "repl: {:#?}", d.console);
        d.continue_();
        assert!(run_until(&mut d, 30, |d, _| !d.active()), "did not end: {:#?}", d.console);
        assert!(d.console.iter().any(|(k, l)| *k == OutKind::Stdout && l.contains("done")), "{:#?}", d.console);
    }

    /// `cargo test --release -- --ignored debug_` with debugpy installed.
    #[test]
    #[ignore]
    fn debug_python() {
        let dir = std::env::temp_dir().join("polyglot-dap-py");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("app.py");
        std::fs::write(&file, "def f(n):\n    total = n * 2\n    total += 1\n    return total\n\nprint('done', f(20))\n").unwrap();
        scenario(&dir, &file, 2, "total", "40");
    }

    /// Needs lldb-dap or GDB 14+ and a C compiler.
    #[test]
    #[ignore]
    fn debug_c() {
        let dir = std::env::temp_dir().join("polyglot-dap-c");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.c");
        std::fs::write(&file, "#include <stdio.h>\nint main(void) {\n    int total = 40;\n    total += 1;\n    printf(\"done %d\\n\", total);\n    return 0;\n}\n").unwrap();
        scenario(&dir, &file, 3, "total", "40");
    }

    /// The same through GDB's built-in adapter (GDB 14+).
    #[test]
    #[ignore]
    fn debug_c_gdb() {
        let dir = std::env::temp_dir().join("polyglot-dap-gdb");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.c");
        std::fs::write(&file, "#include <stdio.h>\nint main(void) {\n    int total = 40;\n    total += 1;\n    printf(\"done %d\\n\", total);\n    return 0;\n}\n").unwrap();
        let cfg = json!({ "name": "gdb", "type": "cppdbg", "MIMode": "gdb", "request": "launch", "compile": "${file}", "cwd": "${fileDirname}" });
        scenario_with(&dir, &file, 3, "total", "40", cfg);
    }

    /// Needs Delve (dlv) and Go.
    #[test]
    #[ignore]
    fn debug_go() {
        let dir = std::env::temp_dir().join("polyglot-dap-go");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("go.mod"), "module example.com/demo\n\ngo 1.21\n").unwrap();
        let file = dir.join("main.go");
        std::fs::write(&file, "package main\n\nimport \"fmt\"\n\nfunc main() {\n\ttotal := 40\n\ttotal++\n\tfmt.Println(\"done\", total)\n}\n").unwrap();
        scenario(&dir, &file, 6, "total", "40");
    }

    /// Needs a native adapter and cargo.
    #[test]
    #[ignore]
    fn debug_rust() {
        let dir = std::env::temp_dir().join("polyglot-dap-rs");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n").unwrap();
        let file = dir.join("src/main.rs");
        std::fs::write(&file, "fn main() {\n    let mut total = 40;\n    total += 1;\n    let x = total;\n    println!(\"done {x}\");\n}\n").unwrap();
        scenario(&dir, &file, 2, "total", "40");
    }
}
