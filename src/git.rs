//! Git integration through the `git` command line, so your own config, SSH keys and credential helpers just work.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

impl Kind {
    pub fn letter(self) -> &'static str {
        match self {
            Kind::Modified => "M",
            Kind::Added => "A",
            Kind::Deleted => "D",
            Kind::Renamed => "R",
            Kind::Untracked => "U",
            Kind::Conflict => "!",
        }
    }
    fn from_code(c: char) -> Option<Kind> {
        match c {
            'M' | 'T' => Some(Kind::Modified),
            'A' => Some(Kind::Added),
            'D' => Some(Kind::Deleted),
            'R' | 'C' => Some(Kind::Renamed),
            '?' => Some(Kind::Untracked),
            'U' => Some(Kind::Conflict),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Change {
    pub path: PathBuf, // absolute
    pub rel: String,
    pub staged: Option<Kind>,
    pub unstaged: Option<Kind>,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub root: PathBuf,
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<Change>,
    /// Most significant change per path (files and their parent folders), for the file tree.
    pub by_path: HashMap<PathBuf, Kind>,
}

pub fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    // A folder on another machine: run the server's git there, over SSH.
    if let Some((host, dir)) = crate::remote::split(root) {
        let out = crate::remote::run(&host, r#"cd -- "$1" || exit 1; shift; GIT_TERMINAL_PROMPT=0 exec git "$@""#, &[&[dir.as_str()], args].concat(), None)?;
        return Ok(String::from_utf8_lossy(&out).into_owned());
    }
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { err })
    }
}

/// The repository root containing `dir`, if any.
pub fn discover(dir: &Path) -> Option<PathBuf> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = top.trim();
    if let Some(host) = crate::remote::host_of(dir) {
        return Some(crate::remote::make(&host, top));
    }
    let p = PathBuf::from(top);
    Some(p.canonicalize().unwrap_or(p))
}

fn rank(k: Kind) -> u8 {
    match k {
        Kind::Conflict => 5,
        Kind::Deleted => 4,
        Kind::Modified | Kind::Renamed => 3,
        Kind::Added => 2,
        Kind::Untracked => 1,
    }
}

pub fn status(root: &Path) -> Result<Status, String> {
    let raw = git(root, &["status", "--porcelain=v1", "-b", "-z", "--untracked-files=all"])?;
    let mut st = Status { root: root.to_path_buf(), ..Default::default() };
    let mut parts = raw.split('\0').peekable();
    while let Some(entry) = parts.next() {
        if entry.is_empty() {
            continue;
        }
        if let Some(b) = entry.strip_prefix("## ") {
            // "main...origin/main [ahead 1, behind 2]" or "No commits yet on main"
            let (head, rest) = b.split_once(" [").map(|(h, r)| (h, Some(r))).unwrap_or((b, None));
            let head = head.trim_start_matches("No commits yet on ").trim_start_matches("Initial commit on ");
            let (branch, up) = head.split_once("...").map(|(a, b)| (a, Some(b))).unwrap_or((head, None));
            st.branch = branch.to_string();
            st.upstream = up.map(String::from);
            if let Some(r) = rest {
                for piece in r.trim_end_matches(']').split(", ") {
                    if let Some(n) = piece.strip_prefix("ahead ") {
                        st.ahead = n.parse().unwrap_or(0);
                    }
                    if let Some(n) = piece.strip_prefix("behind ") {
                        st.behind = n.parse().unwrap_or(0);
                    }
                }
            }
            continue;
        }
        if entry.len() < 4 {
            continue;
        }
        let x = entry.chars().next().unwrap();
        let y = entry.chars().nth(1).unwrap();
        let rel = entry[3..].to_string();
        if x == 'R' || x == 'C' {
            parts.next(); // original path of a rename
        }
        let conflict = x == 'U' || y == 'U' || (x == 'A' && y == 'A') || (x == 'D' && y == 'D');
        let (staged, unstaged) = if conflict {
            (None, Some(Kind::Conflict))
        } else if x == '?' {
            (None, Some(Kind::Untracked))
        } else {
            (Kind::from_code(x), Kind::from_code(y))
        };
        let path = root.join(&rel);
        let k = unstaged.or(staged).unwrap_or(Kind::Modified);
        let mut p = Some(path.as_path());
        while let Some(q) = p {
            if !q.starts_with(root) {
                break;
            }
            let e = st.by_path.entry(q.to_path_buf()).or_insert(k);
            if rank(k) > rank(*e) {
                *e = k;
            }
            p = q.parent();
        }
        st.changes.push(Change { path, rel, staged, unstaged });
    }
    st.changes.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(st)
}

/// Run git status in the background.
pub fn status_async(root: PathBuf) -> Receiver<Result<Status, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(status(&root));
    });
    rx
}

/// Run any git command in the background (pull, push, commit…).
pub fn run_async(root: PathBuf, args: Vec<String>) -> Receiver<Result<String, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        let _ = tx.send(git(&root, &a));
    });
    rx
}

/// The committed version of a file (None if it's new or not in a repo).
pub fn head_text(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
    git(root, &["show", &format!("HEAD:{rel}")]).ok()
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum LineMark {
    Added,
    Modified,
    /// Lines were removed just above this line.
    DeletedAbove,
}

/// Per-line change markers (index = 0-based line in `current`).
pub fn line_marks(head: &str, current: &str) -> Vec<Option<LineMark>> {
    use similar::{ChangeTag, TextDiff};
    let n = current.split('\n').count();
    let mut marks = vec![None; n];
    let diff = TextDiff::configure().timeout(std::time::Duration::from_millis(80)).diff_lines(head, current);
    for op in diff.ops() {
        let (tag, old, new) = op.as_tag_tuple();
        let _ = tag;
        match op.tag() {
            similar::DiffTag::Equal => {}
            similar::DiffTag::Insert => {
                for i in new.clone() {
                    if i < n {
                        marks[i] = Some(LineMark::Added);
                    }
                }
            }
            similar::DiffTag::Delete => {
                let at = new.start.min(n.saturating_sub(1));
                if marks[at].is_none() {
                    marks[at] = Some(LineMark::DeletedAbove);
                }
            }
            similar::DiffTag::Replace => {
                let _ = old;
                for i in new.clone() {
                    if i < n {
                        marks[i] = Some(LineMark::Modified);
                    }
                }
            }
        }
    }
    let _ = ChangeTag::Equal;
    marks
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn marks() {
        let m = line_marks("a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(m[1], Some(LineMark::Modified));
        assert_eq!(m[3], Some(LineMark::Added));
        assert_eq!(m[0], None);
        let d = line_marks("a\nb\nc\n", "a\nc\n");
        assert_eq!(d[1], Some(LineMark::DeletedAbove));
    }
    #[test]
    fn status_in_temp_repo() {
        let dir = std::env::temp_dir().join(format!("polyglot-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let root = dir.canonicalize().unwrap();
        git(&root, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
        let st = status(&root).unwrap();
        assert_eq!(st.branch, "main");
        assert_eq!(st.changes.len(), 1);
        assert_eq!(st.changes[0].unstaged, Some(Kind::Untracked));
        assert_eq!(st.by_path.get(&root.join("src")), Some(&Kind::Untracked));
        git(&root, &["add", "-A"]).unwrap();
        let st = status(&root).unwrap();
        assert_eq!(st.changes[0].staged, Some(Kind::Added));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Pull or push the current branch, coping with branches that have no upstream yet:
/// pull falls back to `origin/<branch>` (and remembers it as the upstream), push publishes with `-u`.
pub fn sync(root: &Path, push: bool) -> Result<String, String> {
    let branch = git(root, &["symbolic-ref", "--short", "HEAD"])
        .map_err(|_| "You're not on a branch (detached HEAD). Check out a branch first.".to_string())?
        .trim()
        .to_string();
    let has_upstream = git(root, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]).is_ok();
    if has_upstream {
        return if push { git(root, &["push"]) } else { git(root, &["pull", "--ff-only"]) };
    }
    let remotes = git(root, &["remote"])?;
    let remote = if remotes.lines().any(|r| r == "origin") { "origin".to_string() } else {
        match remotes.lines().next() {
            Some(r) => r.to_string(),
            None => return Err("This repository has no remote yet. Add one with `git remote add origin <url>`.".into()),
        }
    };
    if push {
        return git(root, &["push", "-u", &remote, &branch]);
    }
    let on_remote = git(root, &["ls-remote", "--heads", &remote, &branch]).map(|s| !s.trim().is_empty())?;
    if !on_remote {
        return Err(format!("Branch \"{branch}\" isn't on {remote} yet, so there's nothing to pull. Push it first."));
    }
    let out = git(root, &["pull", "--ff-only", &remote, &branch])?;
    // Remember the upstream so future pulls and pushes just work.
    let _ = git(root, &["branch", &format!("--set-upstream-to={remote}/{branch}")]);
    Ok(out)
}

pub fn sync_async(root: PathBuf, push: bool) -> Receiver<Result<String, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(sync(&root, push));
    });
    rx
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    #[test]
    fn pull_and_push_without_upstream() {
        let base = std::env::temp_dir().join(format!("polyglot-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(&base, &["init", "-q", "--bare", "-b", "main", "remote.git"]).unwrap();
        // First clone publishes main
        git(&base, &["init", "-q", "-b", "main", "a"]).unwrap();
        let a = base.join("a");
        git(&a, &["remote", "add", "origin", base.join("remote.git").to_str().unwrap()]).unwrap();
        std::fs::write(a.join("f.txt"), "1\n").unwrap();
        git(&a, &["add", "-A"]).unwrap();
        git(&a, &[id[0], id[1], id[2], id[3], "commit", "-qm", "one"]).unwrap();
        sync(&a, true).expect("push without upstream should publish with -u");
        // Second repo: same remote, branch with no upstream -> pull should still work
        git(&base, &["init", "-q", "-b", "main", "b"]).unwrap();
        let b = base.join("b");
        git(&b, &["remote", "add", "origin", base.join("remote.git").to_str().unwrap()]).unwrap();
        sync(&b, false).expect("pull without upstream should use origin/main");
        assert_eq!(std::fs::read_to_string(b.join("f.txt")).unwrap(), "1\n");
        assert!(git(&b, &["rev-parse", "--abbrev-ref", "@{u}"]).unwrap().contains("origin/main"));
        // A branch that isn't on the remote gives a friendly error
        git(&b, &["checkout", "-q", "-b", "topic"]).unwrap();
        let e = sync(&b, false).unwrap_err();
        assert!(e.contains("isn't on origin"), "{e}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
