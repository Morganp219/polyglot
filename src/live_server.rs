//! Live Server: serves the open folder on http://127.0.0.1:5500 (or the next free port) and
//! reloads the browser whenever a file changes, like VS Code's Live Server extension.
//!
//! - Static files are served straight from disk; HTML pages get a small script that listens on
//!   `/__polyglot/live` (Server-Sent Events). CSS changes swap the stylesheets in place,
//!   anything else reloads the page.
//! - `.php` files (and `index.php` as the directory index or front controller) run through the
//!   installed PHP: Polyglot starts `php -S` on a private port, forwards those requests to it and
//!   injects the reload script into the HTML it returns.
//! - Changes are picked up from Polyglot's own saves at once and from a light polling watcher for
//!   edits made elsewhere (the terminal, Claude Code, git checkout).
//!
//! Everything runs on background threads and only listens on 127.0.0.1.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const FIRST_PORT: u16 = 5500;
const LIVE_PATH: &str = "/__polyglot/live";
const SCRIPT_PATH: &str = "/__polyglot/live.js";
const MAX_HEADER: usize = 64 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;
const WATCH_EVERY: Duration = Duration::from_millis(800);
const WATCH_MAX_FILES: usize = 20_000;

const SCRIPT: &str = r#"(function () {
  if (window.__polyglotLive) return;
  window.__polyglotLive = true;
  // The page knows which change it was built from, so a change that lands while it loads isn't missed.
  var me = document.currentScript;
  var since = me && me.dataset.gen ? '?since=' + me.dataset.gen : '';
  var es = new EventSource('/__polyglot/live' + since);
  es.addEventListener('reload', function () { location.reload(); });
  es.addEventListener('css', function () {
    var links = document.querySelectorAll('link[rel~="stylesheet"]');
    if (!links.length) { location.reload(); return; }
    links.forEach(function (l) {
      var u = new URL(l.href, location.href);
      if (u.origin !== location.origin) return;
      u.searchParams.set('_polyglot', Date.now());
      l.href = u.href;
    });
  });
})();
"#;

/// What changed, as told to the browsers.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Change {
    Css,
    Page,
}

struct Shared {
    root: PathBuf,
    stop: AtomicBool,
    /// (generation, kind of the last change). Browsers wait on `bump` for the generation to move.
    gen: Mutex<(u64, Change)>,
    bump: Condvar,
    /// Modification times the watcher last saw, also updated by saves so they aren't reported twice.
    seen: Mutex<HashMap<PathBuf, SystemTime>>,
    php: Mutex<Php>,
    clients: Mutex<usize>,
}

#[derive(Default)]
struct Php {
    bin: Option<PathBuf>,
    child: Option<Child>,
    port: u16,
    error: Option<String>,
}

pub struct LiveServer {
    shared: Arc<Shared>,
    port: u16,
}

impl LiveServer {
    /// Start serving `root`. Tries port 5500, then the next ones.
    pub fn start(root: &Path) -> Result<Self, String> {
        let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
        let mut listener = None;
        for port in FIRST_PORT..FIRST_PORT + 100 {
            if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
                listener = Some(l);
                break;
            }
        }
        let listener = listener.ok_or_else(|| format!("no free port between {FIRST_PORT} and {}", FIRST_PORT + 99))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let shared = Arc::new(Shared {
            root,
            stop: AtomicBool::new(false),
            gen: Mutex::new((0, Change::Page)),
            bump: Condvar::new(),
            seen: Mutex::new(HashMap::new()),
            php: Mutex::new(Php { bin: find_php(), ..Default::default() }),
            clients: Mutex::new(0),
        });
        let s = shared.clone();
        std::thread::Builder::new().name("live-server".into()).spawn(move || accept_loop(listener, s)).map_err(|e| e.to_string())?;
        let s = shared.clone();
        std::thread::Builder::new().name("live-watch".into()).spawn(move || watch_loop(s)).map_err(|e| e.to_string())?;
        Ok(Self { shared, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn root(&self) -> &Path {
        &self.shared.root
    }

    /// Whether PHP is installed (found on PATH or in the usual Homebrew / system folders).
    pub fn php_path(&self) -> Option<PathBuf> {
        self.shared.php.lock().unwrap().bin.clone()
    }

    /// Browsers currently connected for live reload.
    pub fn clients(&self) -> usize {
        *self.shared.clients.lock().unwrap()
    }

    /// The address of a file (or the folder itself) on this server.
    pub fn url_for(&self, path: Option<&Path>) -> String {
        let base = format!("http://127.0.0.1:{}/", self.port);
        let Some(p) = path else { return base };
        let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        match p.strip_prefix(&self.shared.root) {
            Ok(rel) => {
                let parts: Vec<String> = rel.components().map(|c| percent_encode(&c.as_os_str().to_string_lossy())).collect();
                base + &parts.join("/")
            }
            Err(_) => base,
        }
    }

    /// A file was saved: tell the browsers right away instead of waiting for the watcher.
    pub fn saved(&self, path: &Path) {
        let Ok(p) = path.canonicalize() else { return };
        if !p.starts_with(&self.shared.root) {
            return;
        }
        if let Ok(t) = std::fs::metadata(&p).and_then(|m| m.modified()) {
            self.shared.seen.lock().unwrap().insert(p.clone(), t);
        }
        self.shared.notify(change_kind(&p));
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.bump.notify_all();
        // Wake the accept loop so it sees the stop flag.
        let _ = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.port)), Duration::from_millis(200));
        let mut php = self.shared.php.lock().unwrap();
        if let Some(mut c) = php.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Shared {
    fn notify(&self, kind: Change) {
        let mut g = self.gen.lock().unwrap();
        g.0 += 1;
        g.1 = kind;
        self.bump.notify_all();
    }
}

fn change_kind(p: &Path) -> Change {
    match p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
        Some(e) if e == "css" => Change::Css,
        _ => Change::Page,
    }
}

pub fn find_php() -> Option<PathBuf> {
    crate::lsp::which("php", &crate::lsp::search_dirs())
}

// ------------------------------------------------------------------ watcher

fn skip_dir(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target" | ".hg" | ".svn" | "vendor" | ".venv" | "__pycache__" | ".next" | ".cache")
}

fn scan(root: &Path) -> HashMap<PathBuf, SystemTime> {
    let mut out = HashMap::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| !(e.file_type().map(|t| t.is_dir()).unwrap_or(false) && skip_dir(&e.file_name().to_string_lossy())))
        .build();
    for e in walker.filter_map(Result::ok) {
        if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if let Some(t) = e.metadata().ok().and_then(|m| m.modified().ok()) {
            out.insert(e.into_path(), t);
        }
        if out.len() >= WATCH_MAX_FILES {
            break;
        }
    }
    out
}

fn watch_loop(s: Arc<Shared>) {
    *s.seen.lock().unwrap() = scan(&s.root);
    let mut idle_since: Option<Instant> = None;
    while !s.stop.load(Ordering::SeqCst) {
        std::thread::sleep(WATCH_EVERY);
        // Nobody is watching: don't spend time walking the folder. A short gap (a page reloading)
        // still compares against the old snapshot, so a change made meanwhile isn't lost; after a
        // long one the snapshot is just refreshed, since freshly opened pages already show it.
        if *s.clients.lock().unwrap() == 0 {
            idle_since.get_or_insert_with(Instant::now);
            continue;
        }
        let long_idle = idle_since.take().map(|t| t.elapsed() > Duration::from_secs(3)).unwrap_or(false);
        let now = scan(&s.root);
        if long_idle {
            *s.seen.lock().unwrap() = now;
            continue;
        }
        let mut seen = s.seen.lock().unwrap();
        let mut change: Option<Change> = None;
        for (p, t) in &now {
            if seen.get(p) != Some(t) {
                let k = change_kind(p);
                change = Some(if change == Some(Change::Page) { Change::Page } else { k });
            }
        }
        if seen.keys().any(|p| !now.contains_key(p)) {
            change = Some(Change::Page);
        }
        *seen = now;
        drop(seen);
        if let Some(k) = change {
            s.notify(k);
        }
    }
}

// ------------------------------------------------------------------ http

fn accept_loop(listener: TcpListener, s: Arc<Shared>) {
    for stream in listener.incoming() {
        if s.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else { continue };
        let s = s.clone();
        let _ = std::thread::Builder::new().name("live-conn".into()).spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = handle(stream, &s);
        });
    }
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn read_request(stream: &TcpStream) -> std::io::Result<Request> {
    let mut r = BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        head.push_str(&line);
        if head.len() > MAX_HEADER {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    let mut lines = head.lines();
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))).collect();
    let mut req = Request { method, target, headers, body: vec![] };
    if let Some(n) = req.header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if n > MAX_BODY {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; n];
        r.read_exact(&mut body)?;
        req.body = body;
    }
    Ok(req)
}

fn respond(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8], head_only: bool, extra: &[(&str, String)]) -> std::io::Result<()> {
    let mut h = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n", body.len());
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    stream.write_all(h.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn error_page(stream: &mut TcpStream, status: &str, msg: &str) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>{status}</title><body style=\"font:15px system-ui;padding:40px;color:#333\"><h2>{status}</h2><p>{}</p><p style=\"color:#999\">Polyglot Live Server</p>",
        html_escape(msg)
    );
    let body = inject(body.into_bytes(), 0);
    respond(stream, status, "text/html; charset=utf-8", &body, false, &[])
}

fn handle(mut stream: TcpStream, s: &Shared) -> std::io::Result<()> {
    let req = read_request(&stream)?;
    let head_only = req.method == "HEAD";
    // Read before the file, so a save that lands after this is still reported to the page.
    let gen = s.gen.lock().unwrap().0;
    let (raw_path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
    if raw_path == LIVE_PATH {
        let since = query.split('&').find_map(|kv| kv.strip_prefix("since=")).and_then(|v| v.parse::<u64>().ok());
        return live_events(stream, s, since);
    }
    if raw_path == SCRIPT_PATH {
        return respond(&mut stream, "200 OK", "text/javascript; charset=utf-8", SCRIPT.as_bytes(), head_only, &[]);
    }
    let Some(rel) = safe_rel_path(&percent_decode(raw_path)) else {
        return error_page(&mut stream, "400 Bad Request", "That path leaves the project folder.");
    };
    let mut path = s.root.join(&rel);
    if path.is_dir() {
        if !raw_path.ends_with('/') {
            let loc = format!("{raw_path}/{}", req.target.split_once('?').map(|(_, q)| format!("?{q}")).unwrap_or_default());
            return respond(&mut stream, "301 Moved Permanently", "text/plain", b"", head_only, &[("Location", loc)]);
        }
        let index = ["index.html", "index.htm", "index.php"].iter().map(|n| path.join(n)).find(|p| p.is_file());
        match index {
            Some(p) => path = p,
            None => {
                let body = inject(dir_listing(&path, raw_path).into_bytes(), gen);
                return respond(&mut stream, "200 OK", "text/html; charset=utf-8", &body, head_only, &[]);
            }
        }
    }
    // Symlinks may point anywhere: only serve what really lives in the folder.
    if let Ok(real) = path.canonicalize() {
        if !real.starts_with(&s.root) {
            return error_page(&mut stream, "403 Forbidden", "That file is outside the project folder.");
        }
    }
    let is_php = path.extension().map(|e| e.eq_ignore_ascii_case("php")).unwrap_or(false);
    if is_php || (!path.exists() && s.root.join("index.php").is_file() && !has_extension(raw_path)) {
        // PHP files, and unknown pretty URLs when the project has a front controller (index.php),
        // go through PHP's own server, which routes them the way frameworks expect.
        return proxy_php(stream, s, &req, gen);
    }
    if !path.is_file() {
        return error_page(&mut stream, "404 Not Found", &format!("{} isn't in this folder.", percent_decode(raw_path)));
    }
    let body = std::fs::read(&path)?;
    let ctype = content_type(&path);
    let body = if ctype.starts_with("text/html") { inject(body, gen) } else { body };
    respond(&mut stream, "200 OK", ctype, &body, head_only, &[])
}

fn has_extension(url_path: &str) -> bool {
    url_path.rsplit('/').next().map(|last| last.contains('.')).unwrap_or(false)
}

/// Server-Sent Events: one `reload` or `css` event per change, a ping every 15 s to notice closed tabs.
fn live_events(mut stream: TcpStream, s: &Shared, since: Option<u64>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(None);
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\nretry: 1000\n\n")?;
    stream.flush()?;
    *s.clients.lock().unwrap() += 1;
    let res = (|| -> std::io::Result<()> {
        let now = s.gen.lock().unwrap().0;
        let mut last = since.filter(|&g| g <= now).unwrap_or(now);
        loop {
            let g = s.gen.lock().unwrap();
            let (g, timeout) = s.bump.wait_timeout_while(g, Duration::from_secs(15), |g| g.0 == last && !s.stop.load(Ordering::SeqCst)).unwrap();
            if s.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let (gen, kind) = *g;
            drop(g);
            if timeout.timed_out() && gen == last {
                stream.write_all(b": ping\n\n")?;
            } else {
                last = gen;
                let ev = if kind == Change::Css { "css" } else { "reload" };
                stream.write_all(format!("event: {ev}\ndata: {gen}\n\n").as_bytes())?;
            }
            stream.flush()?;
        }
    })();
    *s.clients.lock().unwrap() -= 1;
    let _ = stream.shutdown(Shutdown::Both);
    res
}

// ------------------------------------------------------------------ php

/// Start `php -S` for this folder on a private port (once), and return that port.
fn php_port(s: &Shared) -> Result<u16, String> {
    let mut php = s.php.lock().unwrap();
    if let Some(c) = &mut php.child {
        match c.try_wait() {
            Ok(None) => return Ok(php.port),
            _ => php.child = None, // it exited: start it again
        }
    }
    let bin = php.bin.clone().ok_or_else(|| {
        "PHP isn't installed. Install it (macOS: brew install php, Debian/Ubuntu: sudo apt install php-cli, Windows: winget install PHP.PHP) and try again.".to_string()
    })?;
    let port = TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| e.to_string())?;
    let child = Command::new(&bin)
        // PHP's opcache only rechecks files every 2 s by default, which would reload the page
        // with the old code. Check on every request instead (this is a dev server).
        .args(["-d", "opcache.revalidate_freq=0", "-d", "opcache.validate_timestamps=1"])
        .arg("-S")
        .arg(format!("127.0.0.1:{port}"))
        .arg("-t")
        .arg(&s.root)
        .current_dir(&s.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("couldn't start {}: {e}", bin.display()))?;
    php.child = Some(child);
    php.port = port;
    // Wait until it accepts connections.
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(100)).is_ok() {
            php.error = None;
            return Ok(port);
        }
        if let Some(c) = &mut php.child {
            if let Ok(Some(st)) = c.try_wait() {
                php.child = None;
                let msg = format!("{} -S exited ({st})", bin.display());
                php.error = Some(msg.clone());
                return Err(msg);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("PHP's built-in server didn't start within 5 seconds".into())
}

fn proxy_php(mut stream: TcpStream, s: &Shared, req: &Request, gen: u64) -> std::io::Result<()> {
    let port = match php_port(s) {
        Ok(p) => p,
        Err(e) => return error_page(&mut stream, "502 Bad Gateway", &e),
    };
    let mut up = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(u) => u,
        Err(e) => return error_page(&mut stream, "502 Bad Gateway", &format!("couldn't reach PHP: {e}")),
    };
    let _ = up.set_read_timeout(Some(Duration::from_secs(120)));
    // HTTP/1.0 with Connection: close, so PHP answers with a plain body we can read to the end.
    let mut head = format!("{} {} HTTP/1.0\r\n", req.method, req.target);
    for (k, v) in &req.headers {
        let k_l = k.to_ascii_lowercase();
        if matches!(k_l.as_str(), "connection" | "keep-alive" | "accept-encoding" | "upgrade" | "te" | "transfer-encoding") {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    up.write_all(head.as_bytes())?;
    up.write_all(&req.body)?;
    up.flush()?;
    let mut raw = vec![];
    up.read_to_end(&mut raw)?;
    let Some(split) = find(&raw, b"\r\n\r\n") else {
        return error_page(&mut stream, "502 Bad Gateway", "PHP sent an incomplete answer.");
    };
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|l| l.split_once(' ').map(|(_, s)| s.to_string())).unwrap_or_else(|| "200 OK".into());
    let mut headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))).collect();
    let chunked = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"));
    if chunked {
        body = dechunk(&body);
    }
    let html = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.to_ascii_lowercase().starts_with("text/html"));
    if html {
        body = inject(body, gen);
    }
    headers.retain(|(k, _)| !matches!(k.to_ascii_lowercase().as_str(), "content-length" | "connection" | "transfer-encoding" | "keep-alive"));
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for (k, v) in &headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control")) {
        out.push_str("Cache-Control: no-store\r\n");
    }
    out.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()));
    stream.write_all(out.as_bytes())?;
    if req.method != "HEAD" {
        stream.write_all(&body)?;
    }
    stream.flush()
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    while let Some(i) = find(b, b"\r\n") {
        let size = std::str::from_utf8(&b[..i]).ok().and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok()).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = i + 2;
        let end = (start + size).min(b.len());
        out.extend_from_slice(&b[start..end]);
        b = &b[(end + 2).min(b.len())..];
    }
    out
}

// ------------------------------------------------------------------ helpers

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Add the reload script to an HTML page: before `</body>`, else `</html>`, else at the end.
pub fn inject(body: Vec<u8>, gen: u64) -> Vec<u8> {
    let tag = format!("<script src=\"{SCRIPT_PATH}\" data-gen=\"{gen}\"></script>");
    let lower = body.to_ascii_lowercase();
    let rfind = |n: &[u8]| lower.windows(n.len()).rposition(|w| w == n);
    let at = rfind(b"</body>").or_else(|| rfind(b"</html>")).unwrap_or(body.len());
    let mut out = Vec::with_capacity(body.len() + tag.len());
    out.extend_from_slice(&body[..at]);
    out.extend_from_slice(tag.as_bytes());
    out.extend_from_slice(&body[at..]);
    out
}

/// A URL path turned into a relative path inside the folder, or None if it tries to leave it.
pub fn safe_rel_path(url_path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in url_path.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        let p = Path::new(part);
        match p.components().next() {
            Some(Component::Normal(_)) if p.components().count() == 1 => out.push(part),
            _ => return None,
        }
    }
    Some(out)
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn dir_listing(dir: &Path, url: &str) -> String {
    let mut entries: Vec<(bool, String)> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(Result::ok).map(|e| (e.path().is_dir(), e.file_name().to_string_lossy().into_owned())).collect())
        .unwrap_or_default();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let title = html_escape(&percent_decode(url));
    let mut rows = String::new();
    if url != "/" {
        rows.push_str("<li><a href=\"../\">../</a></li>");
    }
    for (is_dir, name) in entries {
        let slash = if is_dir { "/" } else { "" };
        rows.push_str(&format!("<li><a href=\"{}{slash}\">{}{slash}</a></li>", percent_encode(&name), html_escape(&name)));
    }
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>Index of {title}</title><style>body{{font:14px system-ui;padding:32px;color:#222}}ul{{list-style:none;padding:0}}li{{padding:3px 0}}a{{color:#3b6fd8;text-decoration:none}}a:hover{{text-decoration:underline}}</style></head><body><h2>Index of {title}</h2><ul>{rows}</ul></body></html>"
    )
}

pub fn content_type(p: &Path) -> &'static str {
    let ext = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" | "xhtml" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        "xml" => "application/xml; charset=utf-8",
        "txt" | "md" | "csv" | "log" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Open a URL in the default browser.
pub fn open_in_browser(url: &str) -> Result<(), String> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ()).map_err(|e| format!("couldn't open the browser: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside() {
        assert_eq!(safe_rel_path("/a/b.html"), Some(PathBuf::from("a/b.html")));
        assert_eq!(safe_rel_path("/"), Some(PathBuf::new()));
        assert_eq!(safe_rel_path("/a/../../etc/passwd"), None);
        assert_eq!(safe_rel_path("/..\\secret"), None);
        assert_eq!(safe_rel_path("/./a//b"), Some(PathBuf::from("a/b")));
    }

    #[test]
    fn decode_and_encode() {
        assert_eq!(percent_decode("/my%20page.html"), "/my page.html");
        assert_eq!(percent_decode("/100%"), "/100%");
        assert_eq!(percent_decode("/%2e%2e/x"), "/../x");
        assert_eq!(percent_encode("my page.html"), "my%20page.html");
    }

    #[test]
    fn injects_before_body() {
        let out = String::from_utf8(inject(b"<html><BODY>hi</BODY></html>".to_vec(), 3)).unwrap();
        assert_eq!(out, format!("<html><BODY>hi<script src=\"{SCRIPT_PATH}\" data-gen=\"3\"></script></BODY></html>"));
        let out = String::from_utf8(inject(b"<p>bare".to_vec(), 0)).unwrap();
        assert!(out.ends_with("</script>"));
    }

    #[test]
    fn dechunks() {
        assert_eq!(dechunk(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"), b"hello world");
    }

    fn get(port: u16, path: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn serves_static_and_reloads() {
        let dir = std::env::temp_dir().join(format!("polyglot-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("css")).unwrap();
        std::fs::write(dir.join("index.html"), "<html><body><h1>Hi</h1></body></html>").unwrap();
        std::fs::write(dir.join("css/site.css"), "h1{color:red}").unwrap();
        let srv = LiveServer::start(&dir).unwrap();
        let port = srv.port();

        let r = get(port, "/");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("<h1>Hi</h1><script src=\"/__polyglot/live.js\" data-gen=\"0\"></script></body>"), "{r}");
        let r = get(port, "/css/site.css");
        assert!(r.contains("text/css") && r.ends_with("h1{color:red}"), "{r}");
        assert!(get(port, "/nope.html").starts_with("HTTP/1.1 404"));
        assert!(get(port, "/css").starts_with("HTTP/1.1 301"));
        assert!(get(port, "/%2e%2e/%2e%2e/etc/passwd").starts_with("HTTP/1.1 400"));
        assert!(get(port, SCRIPT_PATH).contains("EventSource"));

        // Live reload: connect, save a file, expect an event.
        let mut es = TcpStream::connect(("127.0.0.1", port)).unwrap();
        es.write_all(format!("GET {LIVE_PATH} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).unwrap();
        es.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut r = BufReader::new(es);
        let mut line = String::new();
        while !line.starts_with("retry") {
            line.clear();
            r.read_line(&mut line).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(dir.join("css/site.css"), "h1{color:blue}").unwrap();
        srv.saved(&dir.join("css/site.css"));
        let mut got = String::new();
        while !got.contains("event:") {
            line.clear();
            r.read_line(&mut line).unwrap();
            got.push_str(&line);
        }
        assert!(got.contains("event: css"), "{got}");

        // An edit made outside Polyglot is picked up by the watcher.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(dir.join("index.html"), "<html><body><h1>Changed</h1></body></html>").unwrap();
        let mut got = String::new();
        while !got.contains("event:") {
            line.clear();
            r.read_line(&mut line).unwrap();
            got.push_str(&line);
        }
        assert!(got.contains("event: reload"), "{got}");
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_php() {
        if find_php().is_none() {
            eprintln!("php not installed, skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("polyglot-live-php-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.php"), "<html><body><?php echo 'sum=' . (2+3) . ' q=' . ($_GET['q'] ?? '') . ' uri=' . $_SERVER['REQUEST_URI']; ?></body></html>").unwrap();
        std::fs::write(dir.join("api.php"), "<?php header('Content-Type: application/json'); echo json_encode(['method' => $_SERVER['REQUEST_METHOD'], 'name' => $_POST['name'] ?? null]);").unwrap();
        let srv = LiveServer::start(&dir).unwrap();
        let port = srv.port();
        let r = get(port, "/?q=hi");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(r.contains("sum=5 q=hi uri=/?q=hi<script src=\"/__polyglot/live.js\" data-gen=\"0\"></script></body>"), "{r}");
        // Front controller: unknown pretty URLs go to index.php.
        let r = get(port, "/blog/hello");
        assert!(r.contains("uri=/blog/hello"), "{r}");
        // POST form data and non-HTML output (no script injected).
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body = "name=Morgan";
        s.write_all(format!("POST /api.php HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.contains("application/json") && out.ends_with(r#"{"method":"POST","name":"Morgan"}"#), "{out}");
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
