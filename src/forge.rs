//! "Build a feature": describe a feature in plain words and Polyglot builds it into itself.
//!
//! The pipeline, all on a background thread:
//! 1. Check Polyglot's own source checkout is a clean Git repository.
//! 2. Make a new branch `feature/<slug>` from where the checkout is.
//! 3. Run Claude Code headless in the checkout with the description.
//! 4. `cargo build --release`; if it fails, hand the errors back to Claude (up to two times).
//! 5. Commit the change on the branch, so undo is a plain `git revert`.
//! The UI then swaps the new binary in and restarts (see `App::restart_into`).
//!
//! If anything fails the work is kept as a commit on its branch and the checkout goes back
//! to the branch it was on, so the editor you are running is never left half-built.

use crate::claude_cli::{self, Event, Killer};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// Most log lines kept in memory for the window.
const MAX_LOG: usize = 500;
/// How many times Claude gets to fix a failing build.
const FIX_ATTEMPTS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Prepare,
    Write,
    Build,
    Commit,
}
impl Step {
    pub const ALL: [Step; 4] = [Step::Prepare, Step::Write, Step::Build, Step::Commit];
    pub fn label(self) -> &'static str {
        match self {
            Step::Prepare => "New branch",
            Step::Write => "Claude writes it",
            Step::Build => "Build",
            Step::Commit => "Commit",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LogKind {
    Info,
    Claude,
    Tool,
    Build,
    Error,
}

/// A feature that was built, kept in `.git/polyglot-features.json` in the source checkout.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Feature {
    pub description: String,
    pub branch: String,
    pub commit: String,
    #[serde(default)]
    pub undone: bool,
}

#[derive(Clone, Debug)]
pub struct Built {
    pub binary: PathBuf,
    pub summary: String,
    pub feature: Option<Feature>,
}

pub enum Msg {
    Step(Step),
    Log(LogKind, String),
    Done(Result<Built, String>),
}

pub enum Task {
    Build { description: String },
    Undo { feature: Feature },
}

/// A running pipeline.
pub struct Job {
    pub rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    killer: Killer,
}
impl Job {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.killer.kill();
    }
}

pub fn start(source: PathBuf, task: Task) -> Job {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let killer = Killer::default();
    let (c, k) = (cancel.clone(), killer.clone());
    std::thread::spawn(move || {
        let w = Worker { tx: tx.clone(), cancel: c, killer: k, source };
        let r = match task {
            Task::Build { description } => w.build(&description),
            Task::Undo { feature } => w.undo(&feature),
        };
        let _ = tx.send(Msg::Done(r));
    });
    Job { rx, cancel, killer }
}

// ------------------------------------------------------------------ source checkout

/// Is `dir` a checkout of Polyglot's own source?
pub fn is_source(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("Cargo.toml")).map(|s| s.contains("name = \"polyglot\"")).unwrap_or(false) && dir.join("src/main.rs").is_file()
}

/// Where Polyglot's source probably is: where this binary was built from, or ~/Developer/polyglot.
pub fn guess_source() -> Option<PathBuf> {
    let mut c = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
        for d in ["Developer/polyglot", "src/polyglot", "code/polyglot", "Projects/polyglot", "polyglot"] {
            c.push(h.join(d));
        }
    }
    c.into_iter().find(|d| is_source(d))
}

fn history_file(source: &Path) -> PathBuf {
    source.join(".git").join("polyglot-features.json")
}

pub fn load_history(source: &Path) -> Vec<Feature> {
    std::fs::read_to_string(history_file(source)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_history(source: &Path, h: &[Feature]) {
    if let Ok(s) = serde_json::to_string_pretty(h) {
        let _ = std::fs::write(history_file(source), s);
    }
}

/// `feature/add-a-minimap` from "Add a minimap on the right".
pub fn slug(description: &str) -> String {
    let mut s = String::new();
    for w in description.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).take(5) {
        if !s.is_empty() {
            s.push('-');
        }
        s.push_str(&w.to_ascii_lowercase());
    }
    if s.is_empty() { "new-feature".into() } else { s.chars().take(40).collect::<String>().trim_end_matches('-').to_string() }
}

pub fn prompt(description: &str) -> String {
    format!(
        "You are adding a feature to Polyglot, the native Rust code editor (eframe/egui) in this directory. \
The person using Polyglot typed this request into the editor's \"Build a feature\" window:\n\n\
<request>\n{description}\n</request>\n\n\
Implement it now, completely, without asking questions; choose sensible defaults where the request is vague.\n\
- Read AGENTS.md first and follow its style rules (Polyglot's own look, icons from icons.rs, no blocking the UI thread).\n\
- If the feature is something the user triggers, add it to the COMMANDS list in src/app.rs so it shows in the command palette.\n\
- Keep memory use low and don't add heavy dependencies unless the feature needs them.\n\
- Run `cargo build --release` and fix every error before you finish. Add unit tests for pure logic where it is cheap.\n\
- Don't commit, push, or switch branches: Polyglot does that after you finish.\n\
- Finish with one or two plain sentences telling the user what you added and how to use it."
    )
}

// ------------------------------------------------------------------ worker

struct Worker {
    tx: Sender<Msg>,
    cancel: Arc<AtomicBool>,
    killer: Killer,
    source: PathBuf,
}

impl Worker {
    fn log(&self, kind: LogKind, text: impl Into<String>) {
        let _ = self.tx.send(Msg::Log(kind, text.into()));
    }
    fn step(&self, s: Step) {
        let _ = self.tx.send(Msg::Step(s));
    }
    fn cancelled(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) { Err("Stopped.".into()) } else { Ok(()) }
    }
    fn git(&self, args: &[&str]) -> Result<String, String> {
        crate::git::git(&self.source, args)
    }

    fn build(&self, description: &str) -> Result<Built, String> {
        let description = description.trim();
        if description.is_empty() {
            return Err("Describe the feature first.".into());
        }
        self.step(Step::Prepare);
        if !is_source(&self.source) {
            return Err(format!("{} isn't Polyglot's source code. Pick the folder you cloned Polyglot into.", self.source.display()));
        }
        if claude_cli::find_claude().is_none() {
            return Err("Claude Code isn't installed. Install it from https://claude.com/claude-code and sign in, then try again.".into());
        }
        if !self.git(&["status", "--porcelain"])?.trim().is_empty() {
            return Err("Polyglot's source folder has uncommitted changes. Commit or stash them first, so a new feature can be undone cleanly.".into());
        }
        let previous = self.git(&["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_string();
        let mut branch = format!("feature/{}", slug(description));
        let mut n = 2;
        while self.git(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok() {
            branch = format!("feature/{}-{n}", slug(description));
            n += 1;
        }
        self.git(&["switch", "-q", "-c", &branch])?;
        self.log(LogKind::Info, format!("Working on a new branch, {branch}, from {previous}."));

        let subject: String = description.lines().next().unwrap_or_default().chars().take(60).collect();
        let r = self.write_and_build(description).and_then(|(binary, summary)| {
            self.step(Step::Commit);
            self.commit(&format!("Add feature: {subject}\n\n{description}\n\nBuilt with Polyglot's Build a feature window."))?;
            let commit = self.git(&["rev-parse", "HEAD"])?.trim().to_string();
            Ok((binary, summary, commit))
        });
        match r {
            Ok((binary, summary, commit)) => {
                let feature = Feature { description: description.to_string(), branch: branch.clone(), commit: commit.clone(), undone: false };
                let mut h = load_history(&self.source);
                h.push(feature.clone());
                save_history(&self.source, &h);
                self.log(LogKind::Info, format!("Committed {} on {branch}.", &commit[..8.min(commit.len())]));
                Ok(Built { binary, summary, feature: Some(feature) })
            }
            Err(e) => {
                // Keep whatever Claude wrote, on its branch, and put the checkout back.
                let dirty = !self.git(&["status", "--porcelain"]).unwrap_or_default().trim().is_empty();
                if dirty {
                    let _ = self.commit(&format!("WIP (did not build): {subject}"));
                    self.log(LogKind::Info, format!("Kept the unfinished work on {branch}."));
                } else {
                    let _ = self.git(&["switch", "-q", &previous]);
                    let _ = self.git(&["branch", "-q", "-D", &branch]);
                }
                let _ = self.git(&["switch", "-q", &previous]);
                Err(e)
            }
        }
    }

    /// Stage everything and commit. Falls back to a "Polyglot" author when Git has no identity set up.
    fn commit(&self, msg: &str) -> Result<(), String> {
        self.git(&["add", "-A"])?;
        self.git_as_author(&["commit", "-q", "--no-verify", "-m", msg]).map(|_| ())
    }

    /// Run a Git command that writes a commit, with a fallback author if none is configured.
    fn git_as_author(&self, args: &[&str]) -> Result<String, String> {
        let has_identity = self.git(&["config", "user.email"]).map(|s| !s.trim().is_empty()).unwrap_or(false);
        let mut all = vec![];
        if !has_identity {
            all.extend(["-c", "user.name=Polyglot", "-c", "user.email=polyglot@localhost"]);
        }
        all.extend_from_slice(args);
        self.git(&all)
    }

    /// Steps 3 and 4. Returns the built binary and Claude's summary.
    fn write_and_build(&self, description: &str) -> Result<(PathBuf, String), String> {
        self.step(Step::Write);
        let tools = "Read,Edit,Write,MultiEdit,Glob,Grep,TodoWrite,Bash(cargo build:*),Bash(cargo check:*),Bash(cargo test:*),Bash(cargo fmt:*),Bash(ls:*),Bash(git diff:*),Bash(git status:*)";
        let base_args = vec!["--permission-mode".to_string(), "acceptEdits".into(), "--allowedTools".into(), tools.into()];
        let (mut session, mut summary) = self.claude(&prompt(description), &base_args)?;
        if self.git(&["status", "--porcelain"])?.trim().is_empty() {
            return Err(if summary.is_empty() { "Claude didn't change any code.".into() } else { format!("Claude didn't change any code: {summary}") });
        }
        for attempt in 0..=FIX_ATTEMPTS {
            self.cancelled()?;
            self.step(Step::Build);
            match self.cargo_build() {
                Ok(bin) => return Ok((bin, summary)),
                Err(errors) if attempt < FIX_ATTEMPTS => {
                    self.log(LogKind::Error, "The build failed. Asking Claude to fix it.");
                    self.step(Step::Write);
                    let mut args = base_args.clone();
                    if let Some(s) = &session {
                        args.extend(["--resume".to_string(), s.clone()]);
                    }
                    let p = format!("`cargo build --release` fails with these errors. Fix them so it builds, without dropping the feature.\n\n{errors}");
                    let (s, sum) = self.claude(&p, &args)?;
                    session = s.or(session);
                    if !sum.is_empty() {
                        summary = sum;
                    }
                }
                Err(errors) => return Err(format!("It still doesn't build after {FIX_ATTEMPTS} fixes:\n{errors}")),
            }
        }
        unreachable!()
    }

    fn claude(&self, prompt: &str, args: &[String]) -> Result<(Option<String>, String), String> {
        self.cancelled()?;
        let done = claude_cli::run(prompt, &self.source, args, &self.killer, |ev| match ev {
            Event::Text(t) => self.log(LogKind::Claude, t),
            Event::Tool { name, detail } => self.log(LogKind::Tool, if detail.is_empty() { name } else { format!("{name}  {detail}") }),
            Event::Done { .. } => {}
        });
        self.cancelled()?;
        match done? {
            Event::Done { session_id, ok, result, cost_usd } => {
                if let Some(c) = cost_usd {
                    self.log(LogKind::Info, format!("Claude finished (${c:.2})."));
                }
                if !ok {
                    return Err(format!("Claude Code didn't finish: {}", if result.is_empty() { "unknown error" } else { &result }));
                }
                Ok((session_id, result.trim().to_string()))
            }
            _ => unreachable!(),
        }
    }

    /// `cargo build --release`, streaming progress. Ok(binary) or Err(the error messages).
    fn cargo_build(&self) -> Result<PathBuf, String> {
        let cargo = claude_cli::which("cargo").ok_or("Couldn't find cargo. Install Rust (https://rustup.rs) and try again.".to_string())?;
        self.log(LogKind::Build, "cargo build --release");
        let mut cmd = Command::new(cargo);
        let mut child = claude_cli::own_group(&mut cmd)
            .args(["build", "--release", "--color", "never"])
            .current_dir(&self.source)
            .env("PATH", claude_cli::search_path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Couldn't run cargo: {e}"))?;
        let stderr = child.stderr.take().unwrap();
        *self.killer_slot() = Some(child);
        let mut errors = String::new();
        let mut in_error = false;
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let t = line.trim_start();
            if t.starts_with("error") {
                in_error = true;
            } else if t.starts_with("warning") || t.starts_with("Compiling") || t.starts_with("Finished") {
                in_error = false;
            }
            if in_error && errors.len() < 12_000 {
                errors.push_str(&line);
                errors.push('\n');
            }
            if t.starts_with("Compiling polyglot") || t.starts_with("Finished") || t.starts_with("error") {
                self.log(if t.starts_with("error") { LogKind::Error } else { LogKind::Build }, t.to_string());
            }
        }
        let ok = self.killer_slot().take().map(|mut c| c.wait().map(|s| s.success()).unwrap_or(false)).unwrap_or(false);
        self.cancelled()?;
        if ok {
            let bin = self.source.join("target/release").join(if cfg!(windows) { "polyglot.exe" } else { "polyglot" });
            if bin.is_file() { Ok(bin) } else { Err("The build finished but the binary is missing.".into()) }
        } else if errors.trim().is_empty() {
            Err("cargo build failed.".into())
        } else {
            Err(errors)
        }
    }

    fn killer_slot(&self) -> std::sync::MutexGuard<'_, Option<std::process::Child>> {
        self.killer.slot()
    }

    fn undo(&self, f: &Feature) -> Result<Built, String> {
        self.step(Step::Prepare);
        if !self.git(&["status", "--porcelain"])?.trim().is_empty() {
            return Err("Polyglot's source folder has uncommitted changes. Commit or stash them first.".into());
        }
        let branch = self.git(&["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_string();
        if self.git(&["merge-base", "--is-ancestor", &f.commit, "HEAD"]).is_err() {
            return Err(format!("That feature isn't part of the branch you're on ({branch}), so there's nothing to undo here."));
        }
        self.step(Step::Commit);
        let short = &f.commit[..8.min(f.commit.len())];
        if let Err(e) = self.git_as_author(&["revert", "--no-edit", &f.commit]) {
            let _ = self.git(&["revert", "--abort"]);
            return Err(format!("Couldn't undo {short} cleanly, later changes depend on it: {e}"));
        }
        self.log(LogKind::Info, format!("Reverted {short} on {branch}."));
        self.step(Step::Build);
        match self.cargo_build() {
            Ok(binary) => {
                let mut h = load_history(&self.source);
                for x in h.iter_mut().filter(|x| x.commit == f.commit) {
                    x.undone = true;
                }
                save_history(&self.source, &h);
                Ok(Built { binary, summary: format!("Removed \"{}\".", f.description.lines().next().unwrap_or_default()), feature: None })
            }
            Err(e) => {
                let _ = self.git(&["reset", "-q", "--hard", "HEAD~1"]); // drop our own revert commit
                Err(format!("Undoing it broke the build, so it was left in:\n{e}"))
            }
        }
    }
}

// ------------------------------------------------------------------ activation

/// The running executable's path. On Linux, once a rebuild replaced the file, the kernel reports
/// it as "<path> (deleted)"; we want the path itself.
pub fn running_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let s = exe.to_string_lossy();
    let exe = match s.strip_suffix(" (deleted)") {
        Some(p) => PathBuf::from(p),
        None => exe,
    };
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// Put `built` where the running executable is (unless it already is that file), so the next
/// start runs the new version. Replaces the file atomically with a rename, which is safe while
/// the old version is still running.
pub fn install(built: &Path) -> Result<PathBuf, String> {
    let exe = running_exe()?;
    let built = built.canonicalize().unwrap_or(built.to_path_buf());
    if exe == built {
        return Ok(exe);
    }
    let tmp = exe.with_extension("new");
    std::fs::copy(&built, &tmp).map_err(|e| format!("Couldn't copy the new build next to {}: {e}", exe.display()))?;
    std::fs::rename(&tmp, &exe).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Couldn't replace {}: {e}", exe.display())
    })?;
    Ok(exe)
}

/// The tail of a log, capped to [`MAX_LOG`] lines.
pub fn push_log(log: &mut Vec<(LogKind, String)>, kind: LogKind, text: String) {
    log.push((kind, text));
    if log.len() > MAX_LOG {
        log.drain(..log.len() - MAX_LOG);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Add a minimap on the right side"), "add-a-minimap-on-the");
        assert_eq!(slug("  !!! "), "new-feature");
        assert_eq!(slug("Zen mode"), "zen-mode");
    }

    #[test]
    fn prompt_has_request() {
        assert!(prompt("Add a clock").contains("<request>\nAdd a clock\n</request>"));
    }

    #[test]
    fn log_is_capped() {
        let mut l = vec![];
        for i in 0..MAX_LOG + 20 {
            push_log(&mut l, LogKind::Info, i.to_string());
        }
        assert_eq!(l.len(), MAX_LOG);
        assert_eq!(l[0].1, "20");
    }

    #[test]
    fn history_roundtrip() {
        let dir = std::env::temp_dir().join(format!("polyglot-forge-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let f = Feature { description: "x".into(), branch: "feature/x".into(), commit: "abc".into(), undone: false };
        save_history(&dir, &[f.clone()]);
        assert_eq!(load_history(&dir), vec![f]);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// End to end with a stand-in `claude` script: `cargo test --release -- --ignored forge_end_to_end`.
/// Clones this checkout to a temp folder and does a full release build there, so it is slow.
#[cfg(all(test, unix))]
mod e2e {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    #[ignore]
    fn forge_end_to_end() {
        let tmp = std::env::temp_dir().join(format!("polyglot-forge-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let bin = tmp.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let src = tmp.join("src");
        let here = env!("CARGO_MANIFEST_DIR");
        assert!(Command::new("git").args(["clone", "-q", here, src.to_str().unwrap()]).status().unwrap().success());
        let _ = Command::new("git").args(["-C", src.to_str().unwrap(), "config", "user.email", "test@example.com"]).status();
        let _ = Command::new("git").args(["-C", src.to_str().unwrap(), "config", "user.name", "Test"]).status();
        // The stand-in adds a function and reports like Claude Code's stream-json output.
        let fake = bin.join("claude");
        std::fs::write(&fake, r#"#!/bin/sh
printf '\n/// Added by the fake Claude.\npub fn forge_e2e_marker() -> u32 { 42 }\n' >> src/edit_ops.rs
echo '{"type":"system","subtype":"init","session_id":"s1"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Adding a marker."},{"type":"tool_use","name":"Edit","input":{"file_path":"src/edit_ops.rs"}}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Added a marker function.","session_id":"s1","total_cost_usd":0.01}'
"#).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()));

        let job = start(src.clone(), Task::Build { description: "Add a marker function".into() });
        let built = loop {
            match job.rx.recv().unwrap() {
                Msg::Log(_, t) => eprintln!("  {t}"),
                Msg::Step(s) => eprintln!("[{}]", s.label()),
                Msg::Done(r) => break r.expect("build should succeed"),
            }
        };
        assert!(built.binary.is_file());
        assert_eq!(built.summary, "Added a marker function.");
        let f = built.feature.unwrap();
        assert_eq!(f.branch, "feature/add-a-marker-function");
        assert_eq!(crate::git::git(&src, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap().trim(), f.branch);
        assert_eq!(load_history(&src).len(), 1);

        // Undo reverts the commit and rebuilds.
        let job = start(src.clone(), Task::Undo { feature: f });
        let r = loop {
            if let Msg::Done(r) = job.rx.recv().unwrap() { break r; }
        };
        r.expect("undo should succeed");
        assert!(!std::fs::read_to_string(src.join("src/edit_ops.rs")).unwrap().contains("forge_e2e_marker"));
        assert!(load_history(&src)[0].undone);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
