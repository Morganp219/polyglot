//! The open folder: cached directory listings, the file index for quick open,
//! and a background "find in files" worker.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};

use crate::remote;
use std::sync::Arc;

pub const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".hg", ".svn", "__pycache__", ".venv", ".idea", "dist", ".next"];

#[derive(Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

pub struct Workspace {
    pub root: PathBuf,
    pub expanded: HashSet<PathBuf>,
    listings: HashMap<PathBuf, Vec<Entry>>,
    pub files: Vec<PathBuf>,
    files_rx: Option<Receiver<Vec<PathBuf>>>,
    /// Remote folders (`ssh://…`) list in the background; these are the listings on their way.
    pending: HashSet<PathBuf>,
    listing_tx: Sender<(PathBuf, Result<Vec<Entry>, String>)>,
    listing_rx: Receiver<(PathBuf, Result<Vec<Entry>, String>)>,
    /// The last error from a remote listing or index, shown in the explorer.
    pub error: Option<String>,
}

impl Workspace {
    pub fn open(root: PathBuf) -> Self {
        let (listing_tx, listing_rx) = channel();
        let mut ws = Self { root, expanded: HashSet::new(), listings: HashMap::new(), files: vec![], files_rx: None, pending: HashSet::new(), listing_tx, listing_rx, error: None };
        ws.reindex();
        ws
    }

    pub fn is_remote(&self) -> bool {
        remote::is_remote(&self.root)
    }

    pub fn name(&self) -> String {
        self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.root.display().to_string())
    }

    pub fn rel<'a>(&self, p: &'a Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    /// Directory contents, folders first, cached until `refresh`.
    pub fn children(&mut self, dir: &Path) -> Vec<Entry> {
        if let Some(v) = self.listings.get(dir) {
            return v.clone();
        }
        if remote::is_remote(dir) {
            // Ask the server on a thread; the tree fills in when `poll` picks the answer up.
            if self.pending.insert(dir.to_path_buf()) {
                let (tx, dir) = (self.listing_tx.clone(), dir.to_path_buf());
                std::thread::spawn(move || {
                    let r = remote::list_dir(&dir).map(|v| {
                        let mut v: Vec<Entry> = v
                            .into_iter()
                            .filter(|(name, is_dir)| !(*is_dir && name == ".git"))
                            .map(|(name, is_dir)| Entry { path: dir.join(&name), name, is_dir })
                            .collect();
                        v.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| natural_cmp(&a.name, &b.name)));
                        v
                    });
                    let _ = tx.send((dir, r));
                });
            }
            return vec![];
        }
        let mut v: Vec<Entry> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| {
                        let path = e.path();
                        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        Entry { name: e.file_name().to_string_lossy().into_owned(), path, is_dir }
                    })
                    .filter(|e| !(e.is_dir && e.name == ".git"))
                    .collect()
            })
            .unwrap_or_default();
        v.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| natural_cmp(&a.name, &b.name)));
        self.listings.insert(dir.to_path_buf(), v.clone());
        v
    }

    /// Forget cached listings (after a file operation or on demand) and rebuild the file index.
    pub fn refresh(&mut self) {
        self.listings.clear();
        self.pending.clear();
        self.error = None;
        self.reindex();
    }

    fn reindex(&mut self) {
        let (tx, rx) = channel();
        let root = self.root.clone();
        if remote::is_remote(&root) {
            let tx2 = self.listing_tx.clone();
            std::thread::spawn(move || match remote::list_files(&root, SKIP_DIRS, 200_000) {
                Ok(files) => {
                    let _ = tx.send(files);
                }
                Err(e) => {
                    let _ = tx2.send((root, Err(format!("Couldn't index files: {e}"))));
                    let _ = tx.send(vec![]);
                }
            });
            self.files_rx = Some(rx);
            return;
        }
        std::thread::spawn(move || {
            let files: Vec<PathBuf> = ignore::WalkBuilder::new(&root)
                .hidden(false)
                .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
                .build()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .take(200_000)
                .map(|e| e.into_path())
                .collect();
            let _ = tx.send(files);
        });
        self.files_rx = Some(rx);
    }

    /// Call every frame; returns true when the file index finished loading.
    pub fn poll(&mut self) -> bool {
        let mut got = false;
        while let Ok((dir, r)) = self.listing_rx.try_recv() {
            got = true;
            match r {
                Ok(v) => {
                    // A refresh while this was in flight dropped it from `pending`; still fine to use.
                    self.pending.remove(&dir);
                    self.listings.insert(dir, v);
                }
                Err(e) => {
                    // Cache an empty listing so a broken folder isn't asked for every frame.
                    if self.pending.remove(&dir) {
                        self.listings.insert(dir, vec![]);
                    }
                    self.error = Some(e);
                }
            }
        }
        if got {
            return true;
        }
        if let Some(rx) = &self.files_rx {
            if let Ok(mut f) = rx.try_recv() {
                f.sort();
                self.files = f;
                self.files_rx = None;
                return true;
            }
        }
        false
    }
    /// True while the file index or a remote folder listing is still loading.
    pub fn indexing(&self) -> bool {
        self.files_rx.is_some() || !self.pending.is_empty()
    }
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

// ------------------------------------------------------------------ fuzzy matching

/// Subsequence match with bonuses for consecutive characters and word starts.
/// Returns (score, matched char indices).
pub fn fuzzy(query: &str, s: &str) -> Option<(i32, Vec<usize>)> {
    if query.is_empty() {
        return Some((0, vec![]));
    }
    let sc: Vec<char> = s.chars().collect();
    let sl: Vec<char> = s.to_lowercase().chars().collect();
    if sl.len() != sc.len() {
        return None;
    }
    let mut idx = Vec::new();
    let mut score = 0;
    let mut si = 0;
    let mut prev: isize = -2;
    for qc in query.to_lowercase().chars().filter(|c| !c.is_whitespace()) {
        let found = (si..sl.len()).find(|&i| sl[i] == qc)?;
        score += if found as isize == prev + 1 { 6 } else { 1 };
        if found == 0 || matches!(sc[found - 1], '/' | '_' | '-' | '.' | ' ') || (sc[found].is_uppercase() && sc[found - 1].is_lowercase()) {
            score += 4;
        }
        idx.push(found);
        prev = found as isize;
        si = found + 1;
    }
    if s.to_lowercase().contains(&query.to_lowercase()) {
        score += 15;
    }
    Some((score * 10 - sl.len() as i32, idx))
}

// ------------------------------------------------------------------ find in files

#[derive(Clone)]
pub struct Hit {
    pub line: usize,       // 1-based
    pub col_char: usize,   // 0-based char column
    pub text: String,      // the line (trimmed to a window)
    pub match_start: usize, // byte range inside `text`
    pub match_end: usize,
}

pub struct FileHits {
    pub path: PathBuf,
    pub hits: Vec<Hit>,
}

pub struct SearchOptions {
    pub query: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub include: String,
}

pub fn build_regex(o: &SearchOptions) -> Result<regex::Regex, String> {
    let mut pat = if o.regex { o.query.clone() } else { regex::escape(&o.query) };
    if o.whole_word {
        pat = format!(r"\b(?:{pat})\b");
    }
    regex::RegexBuilder::new(&pat)
        .case_insensitive(!o.case_sensitive)
        .multi_line(true)
        .build()
        .map_err(|e| e.to_string().lines().last().unwrap_or("invalid pattern").to_string())
}

pub struct SearchJob {
    pub rx: Receiver<FileHits>,
    pub cancel: Arc<AtomicBool>,
    pub done: Arc<AtomicBool>,
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The matches of `re` in one line (`n` is 1-based), each with a window of the line around it.
fn line_hits(re: &regex::Regex, n: usize, line: &str) -> Vec<Hit> {
    re.find_iter(line)
        .filter(|m| m.start() != m.end())
        .map(|m| {
            let start = line[..m.start()].char_indices().rev().nth(40).map(|(i, _)| i).unwrap_or(0);
            let end = line[m.end()..].char_indices().nth(120).map(|(i, _)| m.end() + i).unwrap_or(line.len());
            Hit {
                line: n,
                col_char: line[..m.start()].chars().count(),
                text: line[start..end].to_string(),
                match_start: m.start() - start,
                match_end: m.end() - start,
            }
        })
        .collect()
}

pub fn start_search(root: PathBuf, o: &SearchOptions, open_buffers: HashMap<PathBuf, String>) -> Result<SearchJob, String> {
    let re = build_regex(o)?;
    if remote::is_remote(&root) {
        return Ok(start_remote_search(root, o, re, open_buffers));
    }
    let globs: Vec<String> = o.include.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let mut ob = ignore::overrides::OverrideBuilder::new(&root);
    for g in &globs {
        let g = if g.contains('*') || g.contains('/') { g.clone() } else { format!("*{g}*") };
        ob.add(&g).map_err(|e| e.to_string())?;
    }
    let overrides = ob.build().map_err(|e| e.to_string())?;
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (c2, d2) = (cancel.clone(), done.clone());
    std::thread::spawn(move || {
        let walker = ignore::WalkBuilder::new(&root)
            .hidden(false)
            .overrides(overrides)
            .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
            .build();
        let mut total = 0;
        for entry in walker.filter_map(Result::ok) {
            if c2.load(Ordering::Relaxed) || total > 20_000 {
                break;
            }
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let path = entry.into_path();
            let text = match open_buffers.get(&path) {
                Some(t) => t.clone(),
                None => {
                    if std::fs::metadata(&path).map(|m| m.len() > 10_000_000).unwrap_or(true) {
                        continue;
                    }
                    match std::fs::read(&path) {
                        Ok(b) if !b.contains(&0) => String::from_utf8_lossy(&b).into_owned(),
                        _ => continue,
                    }
                }
            };
            let mut hits = Vec::new();
            for (i, line) in text.lines().enumerate() {
                hits.extend(line_hits(&re, i + 1, line));
                if hits.len() >= 1000 {
                    hits.truncate(1000);
                    break;
                }
            }
            if !hits.is_empty() {
                total += hits.len();
                if tx.send(FileHits { path, hits }).is_err() {
                    break;
                }
            }
        }
        d2.store(true, Ordering::Relaxed);
    });
    Ok(SearchJob { rx, cancel, done })
}

/// Find in files on a remote folder: the server's `grep` picks the lines, then the same regex as
/// local search finds the exact matches (so both give identical results when the syntaxes agree).
/// Open files with unsaved changes are searched from the editor's copy instead.
fn start_remote_search(root: PathBuf, o: &SearchOptions, re: regex::Regex, open_buffers: HashMap<PathBuf, String>) -> SearchJob {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (c2, d2) = (cancel.clone(), done.clone());
    let pattern = o.query.clone();
    let (fixed, icase, word) = (!o.regex, !o.case_sensitive, o.whole_word);
    let include: Vec<String> = o.include.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    std::thread::spawn(move || {
        let lines = remote::grep(&root, &pattern, fixed, icase, word, &include, SKIP_DIRS);
        if c2.load(Ordering::Relaxed) {
            return;
        }
        let mut by_file: Vec<(PathBuf, Vec<(usize, String)>)> = vec![];
        for (path, n, text) in lines.unwrap_or_default() {
            if open_buffers.contains_key(&path) {
                continue;
            }
            match by_file.last_mut() {
                Some((p, v)) if *p == path => v.push((n, text)),
                _ => by_file.push((path, vec![(n, text)])),
            }
        }
        // Open buffers may differ from what's saved on the server.
        for (path, text) in &open_buffers {
            if path.starts_with(&root) {
                by_file.push((path.clone(), text.lines().enumerate().map(|(i, l)| (i + 1, l.to_string())).collect()));
            }
        }
        for (path, lines) in by_file {
            if c2.load(Ordering::Relaxed) {
                break;
            }
            let hits: Vec<Hit> = lines.iter().flat_map(|(n, line)| line_hits(&re, *n, line)).take(1000).collect();
            if !hits.is_empty() && tx.send(FileHits { path, hits }).is_err() {
                break;
            }
        }
        d2.store(true, Ordering::Relaxed);
    });
    SearchJob { rx, cancel, done }
}
