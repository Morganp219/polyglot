//! Remote folders over SSH, like VS Code Remote but with nothing to install on the server.
//!
//! A remote path is written `ssh://[user@]host[:port]/absolute/path`, which still works with
//! `Path::join`, `parent`, `file_name` and `strip_prefix`, so the rest of the editor can treat it
//! like any other path. Every operation runs the user's own `ssh` command, so `~/.ssh/config`,
//! keys, the agent and jump hosts work unchanged. On macOS and Linux all commands share one
//! connection (OpenSSH connection sharing), so each file operation costs one round trip.
//!
//! The server only needs a POSIX `sh` plus the usual tools (`cat`, `find`, `grep`, `mkdir`, `mv`).
//!
//! The `fs` helpers at the bottom pick local or remote by path, so callers don't have to.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

pub const SCHEME: &str = "ssh://";

/// Set in the environment of `ssh` so that Polyglot itself can answer as `SSH_ASKPASS`.
pub const ASKPASS_ENV: &str = "POLYGLOT_ASKPASS";
pub const PASSWORD_ENV: &str = "POLYGLOT_SSH_PASSWORD";

// ------------------------------------------------------------------ paths

pub fn is_remote(p: &Path) -> bool {
    p.to_str().is_some_and(|s| s.starts_with(SCHEME))
}

/// `ssh://me@box/home/me/x` -> (`me@box`, `/home/me/x`).
pub fn split(p: &Path) -> Option<(String, String)> {
    let rest = p.to_str()?.strip_prefix(SCHEME)?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if host.is_empty() {
        return None;
    }
    // Path::join never adds "//", but normalize anyway.
    let mut path = path.replace("//", "/");
    if path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    Some((host.to_string(), path))
}

pub fn make(host: &str, remote_path: &str) -> PathBuf {
    let path = if remote_path.starts_with('/') { remote_path.to_string() } else { format!("/{remote_path}") };
    PathBuf::from(format!("{SCHEME}{host}{path}"))
}

/// The host part of a remote path, for labels.
pub fn host_of(p: &Path) -> Option<String> {
    split(p).map(|(h, _)| h)
}

/// `user@host:2222` -> (`user@host`, Some(2222)).
fn host_port(host: &str) -> (&str, Option<&str>) {
    match host.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => (h, Some(port)),
        _ => (host, None),
    }
}

/// Single-quote a word for a POSIX shell.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ------------------------------------------------------------------ connections

struct Known {
    /// Kept in memory only, so a dropped shared connection can sign in again.
    passwords: HashMap<String, String>,
    /// path -> is_dir, learned from directory listings (lets `is_dir` answer without a round trip).
    kinds: HashMap<PathBuf, bool>,
}

fn known() -> &'static Mutex<Known> {
    static K: OnceLock<Mutex<Known>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(Known { passwords: HashMap::new(), kinds: HashMap::new() }))
}

fn note_kind(p: PathBuf, is_dir: bool) {
    if let Ok(mut k) = known().lock() {
        k.kinds.insert(p, is_dir);
    }
}

fn forget_kinds_under(p: &Path) {
    if let Ok(mut k) = known().lock() {
        k.kinds.retain(|q, _| !q.starts_with(p));
    }
}

/// An `ssh` command for `host` with the connection sharing and timeout options Polyglot uses.
pub fn ssh_command(host: &str) -> Command {
    let mut c = Command::new("ssh");
    c.args(ssh_args(host, false));
    let pw = known().lock().ok().and_then(|k| k.passwords.get(host).cloned());
    apply_askpass(&mut c, pw.as_deref());
    c
}

/// Arguments for `ssh` up to and including the host. `tty` asks for a terminal (for the shell).
pub fn ssh_args(host: &str, tty: bool) -> Vec<String> {
    let (h, port) = host_port(host);
    let mut a: Vec<String> = vec![];
    if tty {
        a.push("-t".into());
    } else {
        a.push("-T".into());
    }
    for o in [
        "ConnectTimeout=15",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        // Trust a server the first time it's seen (there's no terminal to ask in), but still refuse one whose key changed.
        "StrictHostKeyChecking=accept-new",
    ] {
        a.push("-o".into());
        a.push(o.into());
    }
    if cfg!(unix) {
        // One shared connection per host, kept for 30 minutes after the last use.
        for o in ["ControlMaster=auto", "ControlPath=/tmp/polyglot-ssh-%C", "ControlPersist=1800"] {
            a.push("-o".into());
            a.push(o.into());
        }
    }
    if let Some(p) = port {
        a.push("-p".into());
        a.push(p.into());
    }
    a.push(h.into());
    a
}

/// Let `ssh` ask Polyglot for the password (Polyglot answers as its own askpass helper, see main.rs).
/// Without a password, `ssh` must not prompt at all.
fn apply_askpass(c: &mut Command, password: Option<&str>) {
    c.stdin(Stdio::null());
    match (password, std::env::current_exe()) {
        (Some(pw), Ok(exe)) => {
            c.env("SSH_ASKPASS", exe).env("SSH_ASKPASS_REQUIRE", "force").env(ASKPASS_ENV, "1").env(PASSWORD_ENV, pw);
            if std::env::var_os("DISPLAY").is_none() {
                c.env("DISPLAY", ":0");
            }
        }
        _ => {
            c.args(["-o", "BatchMode=yes"]);
        }
    }
}

/// Run a POSIX shell script on `host`. `args` become `$1`, `$2`, … and `input` goes to its stdin.
pub fn run(host: &str, script: &str, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut remote = format!("sh -c {} polyglot", quote(script));
    for a in args {
        remote.push(' ');
        remote.push_str(&quote(a));
    }
    let mut c = ssh_command(host);
    c.arg(remote);
    // Without a password BatchMode is already set; keep stdin for input either way.
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("Could not run ssh: {e}"))?;
    if let Some(data) = input {
        let mut stdin = child.stdin.take().unwrap();
        let data = data.to_vec();
        // Write on a thread so a large file can't deadlock against a full stdout pipe.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let out = child.wait_with_output().map_err(|e| format!("ssh failed: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(clean_error(&String::from_utf8_lossy(&out.stderr), out.status.code()))
    }
}

fn clean_error(stderr: &str, code: Option<i32>) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Warning: Permanently added") && !l.contains("mux_client"))
        .collect();
    match lines.last() {
        Some(l) => l.strip_prefix("polyglot: ").unwrap_or(l).to_string(),
        None if code == Some(255) => "SSH connection failed".into(),
        None => format!("Remote command failed ({})", code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into())),
    }
}

/// Sign in to `host` (with `password` when given, else keys and the agent) and resolve `folder`
/// (`~` allowed) to an absolute remote path. Run this off the UI thread.
pub fn connect(host: &str, folder: &str, password: Option<String>) -> Result<PathBuf, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("Enter a host, like me@example.com or a name from ~/.ssh/config".into());
    }
    if let (Some(pw), Ok(mut k)) = (password.filter(|p| !p.is_empty()), known().lock()) {
        k.passwords.insert(host.to_string(), pw);
    }
    let folder = if folder.trim().is_empty() { "~" } else { folder.trim() };
    let script = r#"d=$1; case $d in '~'|'~/'*) d="$HOME${d#?}";; esac; cd -- "$d" 2>/dev/null || { echo "polyglot: No folder $1 on the server" >&2; exit 1; }; pwd"#;
    let out = run(host, script, &[folder], None).map_err(|e| {
        if e.contains("Permission denied") || e.contains("authentication") {
            format!("{}. Add your key to the server (ssh-copy-id) or enter the password.", e.trim_end_matches('.'))
        } else {
            e
        }
    })?;
    let path = String::from_utf8_lossy(&out).trim().to_string();
    if !path.starts_with('/') {
        return Err("The server didn't report the folder's path".into());
    }
    Ok(make(host, &path))
}

/// Host names from `~/.ssh/config` (no wildcards), to offer in the connect dialog.
pub fn config_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) else { return vec![] };
    let Ok(text) = std::fs::read_to_string(PathBuf::from(home).join(".ssh").join("config")) else { return vec![] };
    parse_config_hosts(&text)
}

fn parse_config_hosts(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for line in text.lines() {
        let line = line.trim();
        let mut words = line.split_whitespace();
        let Some(key) = words.next() else { continue };
        let (key, rest) = match key.split_once('=') {
            Some((k, v)) => (k, std::iter::once(v).chain(words).collect::<Vec<_>>()),
            None => (key, words.collect()),
        };
        if !key.eq_ignore_ascii_case("host") {
            continue;
        }
        for h in rest {
            if !h.is_empty() && !h.contains(['*', '?', '!']) && !out.iter().any(|o| o == h) {
                out.push(h.to_string());
            }
        }
    }
    out
}

// ------------------------------------------------------------------ remote operations

/// Folder contents as (name, is_dir), including dotfiles. Symlinks to folders count as folders.
pub fn list_dir(p: &Path) -> Result<Vec<(String, bool)>, String> {
    let (host, path) = split(p).ok_or("not a remote path")?;
    let script = r#"cd -- "$1" || exit 1; for f in .* *; do case $f in .|..) continue;; esac; [ -e "$f" ] || [ -L "$f" ] || continue; if [ -d "$f" ]; then printf 'd %s\n' "$f"; else printf 'f %s\n' "$f"; fi; done"#;
    let out = run(&host, script, &[&path], None)?;
    let v: Vec<(String, bool)> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let (k, name) = l.split_at_checked(2)?;
            Some((name.to_string(), k == "d "))
        })
        .collect();
    for (name, is_dir) in &v {
        note_kind(p.join(name), *is_dir);
    }
    Ok(v)
}

/// Every file under `root` (skipping `skip` folders), at most `limit`.
pub fn list_files(root: &Path, skip: &[&str], limit: usize) -> Result<Vec<PathBuf>, String> {
    let (host, path) = split(root).ok_or("not a remote path")?;
    let prune: Vec<String> = skip.iter().map(|s| format!("-name {}", quote(s))).collect();
    let script = format!(
        r#"cd -- "$1" || exit 1; find . \( -type d \( {} \) -prune \) -o -type f -print 2>/dev/null | head -n {limit}"#,
        prune.join(" -o ")
    );
    let out = run(&host, &script, &[&path], None)?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.strip_prefix("./"))
        .map(|rel| root.join(rel))
        .collect())
}

/// One matching line from a remote `grep`: (file, 1-based line, text).
pub type GrepLine = (PathBuf, usize, String);

/// Search files under `root` with the server's `grep`, which is much faster than copying files
/// over. The caller re-checks each line with its own regex to find the exact match positions.
pub fn grep(root: &Path, pattern: &str, fixed: bool, ignore_case: bool, whole_word: bool, include: &[String], skip: &[&str]) -> Result<Vec<GrepLine>, String> {
    let (host, path) = split(root).ok_or("not a remote path")?;
    let mut flags = vec!["-rnIH", "--null"];
    flags.push(if fixed { "-F" } else { "-E" });
    if ignore_case {
        flags.push("-i");
    }
    if whole_word {
        flags.push("-w");
    }
    let mut cmd = format!("cd -- \"$1\" || exit 1; grep {}", flags.join(" "));
    for s in skip {
        cmd.push_str(&format!(" --exclude-dir={}", quote(s)));
    }
    for g in include {
        let g = g.trim().trim_end_matches('/');
        if g.is_empty() {
            continue;
        }
        if g.contains('*') || !g.contains('.') {
            // "*.rs" is a file pattern; "src" is a folder name
            if g.contains('*') {
                cmd.push_str(&format!(" --include={}", quote(g)));
            }
        } else {
            cmd.push_str(&format!(" --include={}", quote(&format!("*{g}*"))));
        }
    }
    let dirs: Vec<String> = include.iter().map(|g| g.trim().trim_end_matches('/').to_string()).filter(|g| !g.is_empty() && !g.contains('*') && !g.contains('.')).collect();
    cmd.push_str(" -e \"$2\" -- ");
    if dirs.is_empty() {
        cmd.push('.');
    } else {
        cmd.push_str(&dirs.iter().map(|d| quote(d)).collect::<Vec<_>>().join(" "));
    }
    // grep exits 1 when nothing matched; that's not an error. Cap the output so a huge tree stays responsive.
    cmd.push_str(" 2>/dev/null | head -n 20000; exit 0");
    let out = run(&host, &cmd, &[&path, pattern], None)?;
    Ok(parse_grep(root, &out))
}

fn parse_grep(root: &Path, out: &[u8]) -> Vec<GrepLine> {
    let mut v = vec![];
    for line in out.split(|b| *b == b'\n') {
        let Some(nul) = line.iter().position(|b| *b == 0) else { continue };
        let file = String::from_utf8_lossy(&line[..nul]);
        let rest = String::from_utf8_lossy(&line[nul + 1..]);
        let Some((n, text)) = rest.split_once(':') else { continue };
        let Ok(n) = n.parse::<usize>() else { continue };
        let rel = file.strip_prefix("./").unwrap_or(&file);
        v.push((root.join(rel), n, text.to_string()));
    }
    v
}

// ------------------------------------------------------------------ fs: local or remote by path

/// File system calls that work on local paths and `ssh://` paths alike.
pub mod fs {
    use super::*;
    use std::io;

    fn err(e: String) -> io::Error {
        io::Error::other(e)
    }

    fn remote(p: &Path) -> io::Result<(String, String)> {
        split(p).ok_or_else(|| err("Invalid remote path".into()))
    }

    pub fn read(p: &Path) -> io::Result<Vec<u8>> {
        if !is_remote(p) {
            return std::fs::read(p);
        }
        let (host, path) = remote(p)?;
        run(&host, r#"[ -d "$1" ] && { echo "polyglot: That's a folder" >&2; exit 1; }; cat -- "$1""#, &[&path], None).map_err(err)
    }

    pub fn read_to_string(p: &Path) -> io::Result<String> {
        let b = read(p)?;
        String::from_utf8(b).map_err(|_| err("Not UTF-8 text".into()))
    }

    /// Write in place (keeps the file's permissions and owner), creating it if needed.
    pub fn write(p: &Path, data: impl AsRef<[u8]>) -> io::Result<()> {
        if !is_remote(p) {
            return std::fs::write(p, data);
        }
        let (host, path) = remote(p)?;
        // Receive into a temp file first and check the size, so a dropped connection can't leave
        // a half-written file; then copy over the original, which keeps its permissions and owner.
        let data = data.as_ref();
        let script = r#"t=$(mktemp 2>/dev/null) || t=/tmp/polyglot-save.$$; cat > "$t" || { rm -f "$t"; exit 1; }; n=$(wc -c < "$t" | tr -d ' '); if [ "$n" != "$2" ]; then rm -f "$t"; echo "polyglot: Upload was cut off, the file was not changed" >&2; exit 1; fi; cat "$t" > "$1"; s=$?; rm -f "$t"; exit $s"#;
        run(&host, script, &[&path, &data.len().to_string()], Some(data)).map_err(err)?;
        note_kind(p.to_path_buf(), false);
        Ok(())
    }

    pub fn create_dir_all(p: &Path) -> io::Result<()> {
        if !is_remote(p) {
            return std::fs::create_dir_all(p);
        }
        let (host, path) = remote(p)?;
        run(&host, r#"mkdir -p -- "$1""#, &[&path], None).map_err(err)?;
        note_kind(p.to_path_buf(), true);
        Ok(())
    }

    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        if !is_remote(from) && !is_remote(to) {
            return std::fs::rename(from, to);
        }
        let ((h1, a), (h2, b)) = (remote(from)?, remote(to)?);
        if h1 != h2 {
            return Err(err("Can't move between machines".into()));
        }
        run(&h1, r#"mv -- "$1" "$2""#, &[&a, &b], None).map_err(err)?;
        forget_kinds_under(from);
        Ok(())
    }

    pub fn remove_file(p: &Path) -> io::Result<()> {
        if !is_remote(p) {
            return std::fs::remove_file(p);
        }
        let (host, path) = remote(p)?;
        run(&host, r#"rm -f -- "$1""#, &[&path], None).map_err(err)?;
        forget_kinds_under(p);
        Ok(())
    }

    pub fn remove_dir_all(p: &Path) -> io::Result<()> {
        if !is_remote(p) {
            return std::fs::remove_dir_all(p);
        }
        let (host, path) = remote(p)?;
        if path == "/" {
            return Err(err("Refusing to delete /".into()));
        }
        run(&host, r#"rm -rf -- "$1""#, &[&path], None).map_err(err)?;
        forget_kinds_under(p);
        Ok(())
    }

    /// Asks the server for remote paths (one round trip), so call it only on a user action.
    pub fn exists(p: &Path) -> bool {
        if !is_remote(p) {
            return p.exists();
        }
        let Ok((host, path)) = remote(p) else { return false };
        run(&host, r#"[ -e "$1" ] || [ -L "$1" ]"#, &[&path], None).is_ok()
    }

    /// For remote paths this only knows what folder listings have shown, so it never blocks.
    pub fn is_dir(p: &Path) -> bool {
        if !is_remote(p) {
            return p.is_dir();
        }
        known().lock().ok().and_then(|k| k.kinds.get(p).copied()).unwrap_or(false)
    }

    /// For remote paths this assumes a file unless a listing showed a folder, so it never blocks.
    pub fn is_file(p: &Path) -> bool {
        if !is_remote(p) {
            return p.is_file();
        }
        !is_dir(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_round_trip() {
        let p = make("me@box:2222", "/home/me/proj");
        assert_eq!(p.to_str().unwrap(), "ssh://me@box:2222/home/me/proj");
        assert!(is_remote(&p));
        assert!(!is_remote(Path::new("/home/me/proj")));
        assert_eq!(split(&p), Some(("me@box:2222".into(), "/home/me/proj".into())));
        let f = p.join("src").join("main.rs");
        assert_eq!(split(&f).unwrap().1, "/home/me/proj/src/main.rs");
        assert_eq!(f.strip_prefix(&p).unwrap(), Path::new("src/main.rs"));
        assert!(f.starts_with(&p));
        assert_eq!(f.file_name().unwrap(), "main.rs");
        assert_eq!(f.parent().unwrap().parent().unwrap(), p);
        assert_eq!(split(&make("box", "/")), Some(("box".into(), "/".into())));
        assert_eq!(split(&make("box", "/").join("etc")).unwrap().1, "/etc");
        assert_eq!(host_port("me@box:2222"), ("me@box", Some("2222")));
        assert_eq!(host_port("box"), ("box", None));
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("a b"), "'a b'");
    }

    #[test]
    fn ssh_config_hosts() {
        let cfg = "Host *\n  User me\nHost dev box2\n  HostName 10.0.0.2\nhost=pi\nHost *.corp !bad\nHost dev\n";
        assert_eq!(parse_config_hosts(cfg), vec!["dev", "box2", "pi"]);
    }

    #[test]
    fn grep_output() {
        let root = make("box", "/srv/app");
        let out = b"./src/a.rs\x0012:let x = 1; // a:b\n./b c.py\x003:print(1)\nnoise\n";
        let v = parse_grep(&root, out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], (root.join("src/a.rs"), 12, "let x = 1; // a:b".to_string()));
        assert_eq!(v[1].0, root.join("b c.py"));
    }

    /// Runs against `ssh localhost` when it works without a password:
    /// `cargo test --release -- --ignored remote`
    #[test]
    #[ignore]
    fn remote_localhost() {
        let dir = std::env::temp_dir().join(format!("polyglot-remote-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let root = connect("localhost", dir.to_str().unwrap(), None).expect("ssh localhost");
        let list = list_dir(&root).unwrap();
        assert_eq!(list, vec![("src".to_string(), true)]);
        assert!(fs::is_dir(&root.join("src")));
        let f = root.join("src/main.rs");
        assert!(fs::read_to_string(&f).unwrap().contains("println"));
        fs::write(&f, "it's \"quoted\" $HOME\n").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("src/main.rs")).unwrap(), "it's \"quoted\" $HOME\n");
        fs::create_dir_all(&root.join("a b/c")).unwrap();
        fs::write(&root.join("a b/c/x.txt"), "needle here\n").unwrap();
        assert!(fs::exists(&root.join("a b/c/x.txt")));
        let files = list_files(&root, crate::workspace::SKIP_DIRS, 1000).unwrap();
        assert_eq!(files.len(), 2);
        let hits = grep(&root, "needle", true, false, false, &[], crate::workspace::SKIP_DIRS).unwrap();
        assert_eq!(hits, vec![(root.join("a b/c/x.txt"), 1, "needle here".to_string())]);
        fs::rename(&root.join("a b"), &root.join("moved")).unwrap();
        assert!(dir.join("moved/c/x.txt").exists());
        fs::remove_dir_all(&root.join("moved")).unwrap();
        assert!(!dir.join("moved").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
