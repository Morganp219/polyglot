//! The open folder: cached directory listings, the file index for quick open,
//! and a background "find in files" worker.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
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
}

impl Workspace {
    pub fn open(root: PathBuf) -> Self {
        let mut ws = Self { root, expanded: HashSet::new(), listings: HashMap::new(), files: vec![], files_rx: None };
        ws.reindex();
        ws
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
        self.reindex();
    }

    fn reindex(&mut self) {
        let (tx, rx) = channel();
        let root = self.root.clone();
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
    pub fn indexing(&self) -> bool {
        self.files_rx.is_some()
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

pub fn start_search(root: PathBuf, o: &SearchOptions, open_buffers: HashMap<PathBuf, String>) -> Result<SearchJob, String> {
    let re = build_regex(o)?;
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
                for m in re.find_iter(line) {
                    if m.start() == m.end() {
                        continue;
                    }
                    // Keep a window of the line around the match
                    let start = line[..m.start()].char_indices().rev().nth(40).map(|(i, _)| i).unwrap_or(0);
                    let end = line[m.end()..].char_indices().nth(120).map(|(i, _)| m.end() + i).unwrap_or(line.len());
                    hits.push(Hit {
                        line: i + 1,
                        col_char: line[..m.start()].chars().count(),
                        text: line[start..end].to_string(),
                        match_start: m.start() - start,
                        match_end: m.end() - start,
                    });
                    if hits.len() >= 1000 {
                        break;
                    }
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
