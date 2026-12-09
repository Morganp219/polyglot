//! Running the user's installed Claude Code (`claude`) headless and reading its event stream.
//!
//! Shared by anything in Polyglot that talks to Claude Code. It shells out to the `claude`
//! command line, so the user's own login, settings and permissions apply unchanged.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

/// One thing Claude did, simplified for display.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Claude's own words.
    Text(String),
    /// A tool call, e.g. ("Edit", "src/app.rs").
    Tool { name: String, detail: String },
    /// The run ended.
    Done { session_id: Option<String>, ok: bool, result: String, cost_usd: Option<f64> },
}

/// Directories where `claude`, `cargo` and `git` usually live. A macOS app started from the
/// Dock or Finder doesn't inherit the shell's PATH, so we add these ourselves.
pub fn extra_dirs() -> Vec<PathBuf> {
    let mut v = vec![];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for d in [".local/bin", ".claude/local", ".cargo/bin", ".npm-global/bin", ".bun/bin", ".volta/bin"] {
            v.push(home.join(d));
        }
    }
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        v.push(PathBuf::from(d));
    }
    v
}

/// The PATH to hand to child processes: the current one plus [`extra_dirs`].
pub fn search_path() -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    for d in extra_dirs() {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Find an executable on [`search_path`].
pub fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&search_path()).map(|d| d.join(name)).find(|p| p.is_file())
}

/// The `claude` executable, if Claude Code is installed.
pub fn find_claude() -> Option<PathBuf> {
    which("claude")
}

/// A handle that can stop a running child process from another thread.
#[derive(Clone, Default)]
pub struct Killer(Arc<Mutex<Option<Child>>>);

impl Killer {
    /// The process being run, for code that spawns its own child and wants it killable.
    pub fn slot(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.0.lock().unwrap()
    }
    /// Stop the process and everything it started (commands spawned by `claude` would otherwise
    /// keep its output pipe open). Children are started in their own process group, see [`own_group`].
    pub fn kill(&self) {
        if let Some(c) = self.0.lock().unwrap().as_mut() {
            #[cfg(unix)]
            let _ = Command::new("kill").args(["-TERM", "--", &format!("-{}", c.id())]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            let _ = c.kill();
        }
    }
}

/// Start `cmd` in a new process group so [`Killer::kill`] can stop the whole tree.
pub fn own_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

/// Run `claude -p <prompt>` in `cwd` and call `on_event` for each event as it streams in.
/// Blocks until Claude finishes; call it from a background thread.
/// `extra` is passed straight to the command line (permission mode, allowed tools, `--resume`…).
pub fn run(prompt: &str, cwd: &Path, extra: &[String], killer: &Killer, mut on_event: impl FnMut(Event)) -> Result<Event, String> {
    let exe = find_claude().ok_or("Claude Code isn't installed. Install it from https://claude.com/claude-code, then try again.")?;
    let mut cmd = Command::new(exe);
    cmd.arg("-p").arg(prompt).args(["--output-format", "stream-json", "--verbose"]).args(extra);
    cmd.current_dir(cwd).env("PATH", search_path()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = own_group(&mut cmd).spawn().map_err(|e| format!("Could not start Claude Code: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    *killer.0.lock().unwrap() = Some(child);
    // Drain stderr on its own thread so a chatty process can't block on a full pipe.
    let err_thread = std::thread::spawn(move || {
        let mut tail = String::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            tail.push_str(&line);
            tail.push('\n');
            if tail.len() > 4000 {
                tail.drain(..tail.len() - 4000);
            }
        }
        tail
    });
    let mut done = None;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        for ev in parse_line(&line) {
            if matches!(ev, Event::Done { .. }) {
                done = Some(ev.clone());
            }
            on_event(ev);
        }
    }
    let status = killer.0.lock().unwrap().take().map(|mut c| c.wait());
    let err_tail = err_thread.join().unwrap_or_default();
    match done {
        Some(d) => Ok(d),
        None => {
            let code = status.and_then(|s| s.ok()).map(|s| s.to_string()).unwrap_or_default();
            let msg = err_tail.trim();
            Err(if msg.is_empty() { format!("Claude Code stopped without finishing ({code})") } else { format!("Claude Code stopped: {msg}") })
        }
    }
}

/// Turn one line of `--output-format stream-json` into events. Unknown lines are ignored.
pub fn parse_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return vec![] };
    let mut out = vec![];
    match v["type"].as_str() {
        Some("assistant") => {
            for c in v["message"]["content"].as_array().into_iter().flatten() {
                match c["type"].as_str() {
                    Some("text") => {
                        let t = c["text"].as_str().unwrap_or_default().trim();
                        if !t.is_empty() {
                            out.push(Event::Text(t.to_string()));
                        }
                    }
                    Some("tool_use") => {
                        let name = c["name"].as_str().unwrap_or("tool").to_string();
                        let i = &c["input"];
                        let detail = ["file_path", "path", "command", "pattern", "description", "url"]
                            .iter()
                            .find_map(|k| i[*k].as_str())
                            .unwrap_or_default();
                        let mut detail: String = detail.lines().next().unwrap_or_default().chars().take(120).collect();
                        if let Ok(cwd) = std::env::current_dir() {
                            if let Some(rest) = detail.strip_prefix(&*cwd.to_string_lossy()) {
                                detail = rest.trim_start_matches('/').to_string();
                            }
                        }
                        out.push(Event::Tool { name, detail });
                    }
                    _ => {}
                }
            }
        }
        Some("result") => out.push(Event::Done {
            session_id: v["session_id"].as_str().map(String::from),
            ok: !v["is_error"].as_bool().unwrap_or(false) && v["subtype"].as_str().unwrap_or("success") == "success",
            result: v["result"].as_str().unwrap_or_default().to_string(),
            cost_usd: v["total_cost_usd"].as_f64(),
        }),
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_and_tools() {
        let l = r#"{"type":"assistant","message":{"content":[{"type":"text","text":" Adding it now. "},{"type":"tool_use","name":"Edit","input":{"file_path":"src/app.rs","old_string":"a"}}]}}"#;
        assert_eq!(parse_line(l), vec![Event::Text("Adding it now.".into()), Event::Tool { name: "Edit".into(), detail: "src/app.rs".into() }]);
        let l = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo build --release\nmore"}}]}}"#;
        assert_eq!(parse_line(l), vec![Event::Tool { name: "Bash".into(), detail: "cargo build --release".into() }]);
    }

    #[test]
    fn parses_result() {
        let l = r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"abc","total_cost_usd":0.12}"#;
        assert_eq!(parse_line(l), vec![Event::Done { session_id: Some("abc".into()), ok: true, result: "Done.".into(), cost_usd: Some(0.12) }]);
        let l = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"abc"}"#;
        assert!(matches!(&parse_line(l)[0], Event::Done { ok: false, .. }));
    }

    #[test]
    fn ignores_noise() {
        assert!(parse_line("not json").is_empty());
        assert!(parse_line(r#"{"type":"system","subtype":"init"}"#).is_empty());
        assert!(parse_line(r#"{"type":"user","message":{}}"#).is_empty());
    }
}
