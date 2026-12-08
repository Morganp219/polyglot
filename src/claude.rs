//! Claude Code side panel.
//!
//! Runs the user's own `claude` command line in the open folder in headless streaming mode
//! (`claude -p --input-format stream-json --output-format stream-json`), the same protocol the
//! Claude Agent SDK uses. Messages, tool calls and permission prompts are shown in a chat card.
//! The process lives for the whole conversation; if it exits, the next message resumes the
//! session with `--resume`. All process I/O happens on background threads that report back over
//! a channel, so the UI thread never blocks.

#![allow(deprecated)]
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Instant;

use eframe::egui::{self, text::LayoutJob, Color32, FontId, Id, Key, Modifiers, RichText, ScrollArea, Sense, TextEdit, TextFormat, Ui, Vec2};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::icons::{self, Icon};

/// Claude's brand-ish coral, used for the panel's mark.
pub const CLAUDE_COLOR: Color32 = Color32::from_rgb(0xD9, 0x77, 0x57);
/// Longest tool output kept in memory per tool call.
const MAX_RESULT_CHARS: usize = 4000;
const MAX_RESULT_LINES: usize = 40;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug, Default)]
pub enum Mode {
    /// Ask before every edit or command (Claude Code's `default` mode).
    #[default]
    Ask,
    /// Apply file edits without asking; still ask for commands.
    AcceptEdits,
    /// Read and plan only, no changes.
    Plan,
}
impl Mode {
    fn flag(self) -> &'static str {
        match self {
            Mode::Ask => "default",
            Mode::AcceptEdits => "acceptEdits",
            Mode::Plan => "plan",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Ask => "Ask before edits",
            Mode::AcceptEdits => "Edit automatically",
            Mode::Plan => "Plan mode",
        }
    }
}

// ------------------------------------------------------------------ transcript

#[derive(Debug, Clone, PartialEq)]
pub enum Detail {
    None,
    Text(String),
    Diff(Vec<(char, String)>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Pending,
    Allowed,
    Denied,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct Question {
    pub question: String,
    pub options: Vec<(String, String)>,
    pub chosen: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum Entry {
    User(String),
    Text(String),
    Tool { name: String, summary: String, path: Option<PathBuf>, detail: Detail, result: Option<(String, bool)> },
    Ask { request_id: String, tool: String, summary: String, detail: Detail, input: Value, suggestions: Option<Value>, questions: Vec<Question>, answer: Answer },
    Done(String),
    Error(String),
}

/// What the editor should do after the panel handled a frame.
pub enum Action {
    OpenFile(PathBuf),
    /// Claude finished a tool that may have changed files on disk.
    FilesChanged,
}

/// What the user is looking at, sent along with a prompt when the context chip is on.
pub struct EditorContext {
    pub root: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub selection: Option<(usize, usize, String)>,
}

enum Ev {
    Started(Child, ChildStdin),
    Failed(String),
    Line(String),
    Stderr(String),
    Exited,
}

pub struct ClaudePanel {
    pub entries: Vec<Entry>,
    pub input: String,
    pub mode: Mode,
    pub claude_path: Option<String>,
    busy: bool,
    session_id: Option<String>,
    model: Option<String>,
    cwd: Option<PathBuf>,
    gen: u64,
    tx: Sender<(u64, Ev)>,
    rx: Receiver<(u64, Ev)>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    starting: bool,
    outbox: Vec<String>,
    streaming: VecDeque<usize>,
    tools: HashMap<String, usize>,
    stderr_tail: VecDeque<String>,
    pub include_context: bool,
    pub focus_input: bool,
    turn_started: Option<Instant>,
    next_req: u64,
}

impl Default for ClaudePanel {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self {
            entries: vec![],
            input: String::new(),
            mode: Mode::Ask,
            claude_path: None,
            busy: false,
            session_id: None,
            model: None,
            cwd: None,
            gen: 0,
            tx,
            rx,
            child: None,
            stdin: None,
            starting: false,
            outbox: vec![],
            streaming: VecDeque::new(),
            tools: HashMap::new(),
            stderr_tail: VecDeque::new(),
            include_context: true,
            focus_input: false,
            turn_started: None,
            next_req: 0,
        }
    }
}

impl Drop for ClaudePanel {
    fn drop(&mut self) {
        self.stop_process();
    }
}

impl ClaudePanel {
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// Start over: end the running process and clear the transcript.
    pub fn new_chat(&mut self) {
        self.stop_process();
        self.entries.clear();
        self.session_id = None;
        self.model = None;
        self.busy = false;
        self.streaming.clear();
        self.tools.clear();
        self.outbox.clear();
        self.focus_input = true;
    }

    fn stop_process(&mut self) {
        self.gen += 1; // ignore anything the old process still reports
        self.stdin = None; // closing stdin lets claude exit on its own
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            std::thread::spawn(move || {
                let _ = c.wait();
            });
        }
        self.starting = false;
    }

    /// The folder changed: a running conversation belongs to the old folder.
    pub fn set_folder(&mut self, dir: Option<PathBuf>) {
        if self.cwd != dir {
            if self.cwd.is_some() && (self.child.is_some() || !self.entries.is_empty()) {
                self.new_chat();
            }
            self.cwd = dir;
        }
    }

    /// Put text (e.g. a selection) into the prompt box.
    pub fn add_to_prompt(&mut self, text: &str) {
        if !self.input.is_empty() && !self.input.ends_with('\n') {
            self.input.push('\n');
        }
        self.input.push_str(text);
        self.focus_input = true;
    }

    fn write_line(&mut self, v: Value) {
        let line = v.to_string();
        if let Some(stdin) = &mut self.stdin {
            if writeln!(stdin, "{line}").and_then(|_| stdin.flush()).is_ok() {
                return;
            }
            self.stdin = None;
        }
        self.outbox.push(line);
    }

    fn ensure_process(&mut self, ctx: &egui::Context) {
        if self.stdin.is_some() || self.starting {
            return;
        }
        self.starting = true;
        self.gen += 1;
        let gen = self.gen;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let cwd = self.cwd.clone();
        let custom = self.claude_path.clone().filter(|s| !s.trim().is_empty());
        let mut args: Vec<String> = [
            "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
            "--include-partial-messages", "--permission-prompt-tool", "stdio", "--permission-mode",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(self.mode.flag().into());
        if let Some(id) = &self.session_id {
            args.push("--resume".into());
            args.push(id.clone());
        }
        std::thread::spawn(move || {
            let send = |e: Ev| {
                let _ = tx.send((gen, e));
                ctx.request_repaint();
            };
            let Some(bin) = custom.map(PathBuf::from).or_else(find_claude) else {
                send(Ev::Failed(NOT_FOUND.into()));
                return;
            };
            let mut cmd = Command::new(&bin);
            cmd.args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            if let Some(dir) = &cwd {
                cmd.current_dir(dir);
            }
            if let Some(path) = login_path() {
                cmd.env("PATH", path);
            }
            cmd.env("CLAUDE_CODE_ENTRYPOINT", "sdk-polyglot");
            match cmd.spawn() {
                Ok(mut child) => {
                    let stdin = child.stdin.take().expect("piped stdin");
                    let stdout = child.stdout.take().expect("piped stdout");
                    let stderr = child.stderr.take().expect("piped stderr");
                    {
                        let tx = tx.clone();
                        let ctx = ctx.clone();
                        std::thread::spawn(move || {
                            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                                let _ = tx.send((gen, Ev::Stderr(line)));
                            }
                            ctx.request_repaint();
                        });
                    }
                    send(Ev::Started(child, stdin));
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if !line.trim().is_empty() {
                            send(Ev::Line(line));
                        }
                    }
                    send(Ev::Exited);
                }
                Err(e) => send(Ev::Failed(format!("Could not start {}: {e}", bin.display()))),
            }
        });
    }

    pub fn send_prompt(&mut self, ctx: &egui::Context, editor: &EditorContext) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.input.clear();
        self.entries.push(Entry::User(text.clone()));
        let mut prompt = text;
        if self.include_context {
            if let Some(extra) = context_note(editor) {
                prompt.push_str("\n\n");
                prompt.push_str(&extra);
            }
        }
        self.busy = true;
        self.turn_started = Some(Instant::now());
        self.ensure_process(ctx);
        self.write_line(json!({"type": "user", "message": {"role": "user", "content": prompt}, "parent_tool_use_id": null}));
    }

    fn control(&mut self, request: Value) {
        self.next_req += 1;
        let id = format!("polyglot-{}", self.next_req);
        self.write_line(json!({"type": "control_request", "request_id": id, "request": request}));
    }

    pub fn interrupt(&mut self) {
        if self.stdin.is_some() || self.starting {
            self.control(json!({"subtype": "interrupt"}));
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.mode = mode;
            if self.stdin.is_some() || self.starting {
                self.control(json!({"subtype": "set_permission_mode", "mode": mode.flag()}));
            }
        }
    }

    fn answer(&mut self, idx: usize, allow: bool, always: bool) {
        let Some(Entry::Ask { request_id, tool, input, suggestions, questions, answer, .. }) = self.entries.get_mut(idx) else { return };
        if *answer != Answer::Pending {
            return;
        }
        *answer = if allow { Answer::Allowed } else { Answer::Denied };
        let mut input = input.clone();
        if tool == "AskUserQuestion" && allow {
            let answers: serde_json::Map<String, Value> = questions
                .iter()
                .filter_map(|q| Some((q.question.clone(), Value::String(q.options.get(q.chosen?)?.0.clone()))))
                .collect();
            input["answers"] = Value::Object(answers);
        }
        let response = if allow {
            let mut r = json!({"behavior": "allow", "updatedInput": input});
            if always {
                if let Some(s) = suggestions.clone() {
                    r["updatedPermissions"] = s;
                }
            }
            r
        } else {
            json!({"behavior": "deny", "message": "The user declined this in the editor. Ask what they would like instead."})
        };
        let id = request_id.clone();
        let approve_plan = tool == "ExitPlanMode" && allow;
        self.write_line(json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": response}}));
        if approve_plan {
            self.mode = Mode::Ask;
        }
    }

    /// Drain process events. Returns actions for the editor.
    pub fn poll(&mut self) -> Vec<Action> {
        let mut actions = vec![];
        while let Ok((gen, ev)) = self.rx.try_recv() {
            if gen != self.gen {
                if let Ev::Started(mut c, _) = ev {
                    let _ = c.kill();
                    std::thread::spawn(move || c.wait());
                }
                continue;
            }
            match ev {
                Ev::Started(child, stdin) => {
                    self.child = Some(child);
                    self.stdin = Some(stdin);
                    self.starting = false;
                    self.stderr_tail.clear();
                    for line in std::mem::take(&mut self.outbox) {
                        if let Some(s) = &mut self.stdin {
                            let _ = writeln!(s, "{line}");
                            let _ = s.flush();
                        }
                    }
                }
                Ev::Failed(msg) => {
                    self.starting = false;
                    self.busy = false;
                    self.outbox.clear();
                    self.entries.push(Entry::Error(msg));
                }
                Ev::Stderr(line) => {
                    self.stderr_tail.push_back(line);
                    if self.stderr_tail.len() > 12 {
                        self.stderr_tail.pop_front();
                    }
                }
                Ev::Exited => {
                    self.stdin = None;
                    self.starting = false;
                    if let Some(mut c) = self.child.take() {
                        std::thread::spawn(move || c.wait());
                    }
                    if self.busy {
                        self.busy = false;
                        let tail: Vec<String> = self.stderr_tail.iter().cloned().collect();
                        let msg = if tail.is_empty() { "Claude Code stopped unexpectedly.".to_string() } else { format!("Claude Code stopped:\n{}", tail.join("\n")) };
                        self.entries.push(Entry::Error(msg));
                    }
                    for e in &mut self.entries {
                        if let Entry::Ask { answer, .. } = e {
                            if *answer == Answer::Pending {
                                *answer = Answer::Cancelled;
                            }
                        }
                    }
                    self.streaming.clear();
                }
                Ev::Line(line) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        self.handle(&v, &mut actions);
                    }
                }
            }
        }
        actions
    }

    fn rel(&self, p: &str) -> String {
        match &self.cwd {
            Some(root) => Path::new(p).strip_prefix(root).map(|r| r.display().to_string()).unwrap_or_else(|_| p.to_string()),
            None => p.to_string(),
        }
    }

    fn abs(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        match &self.cwd {
            Some(root) if p.is_relative() => root.join(p),
            _ => p,
        }
    }

    fn handle(&mut self, v: &Value, actions: &mut Vec<Action>) {
        // Subagent traffic is folded into the parent tool call.
        if v.get("parent_tool_use_id").map(|p| !p.is_null()).unwrap_or(false) {
            return;
        }
        match v["type"].as_str().unwrap_or("") {
            "system" if v["subtype"] == "init" => {
                self.session_id = v["session_id"].as_str().map(Into::into).or(self.session_id.take());
                self.model = v["model"].as_str().map(Into::into);
            }
            "stream_event" => {
                let ev = &v["event"];
                match ev["type"].as_str().unwrap_or("") {
                    "content_block_start" if ev["content_block"]["type"] == "text" => {
                        self.entries.push(Entry::Text(ev["content_block"]["text"].as_str().unwrap_or("").into()));
                        self.streaming.push_back(self.entries.len() - 1);
                    }
                    "content_block_delta" if ev["delta"]["type"] == "text_delta" => {
                        if let Some(&i) = self.streaming.back() {
                            if let Some(Entry::Text(t)) = self.entries.get_mut(i) {
                                t.push_str(ev["delta"]["text"].as_str().unwrap_or(""));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "assistant" => {
                let Some(blocks) = v["message"]["content"].as_array() else { return };
                for b in blocks {
                    match b["type"].as_str().unwrap_or("") {
                        "text" => {
                            let text = b["text"].as_str().unwrap_or("").to_string();
                            match self.streaming.pop_front() {
                                Some(i) if matches!(self.entries.get(i), Some(Entry::Text(_))) => self.entries[i] = Entry::Text(text),
                                _ if !text.trim().is_empty() => self.entries.push(Entry::Text(text)),
                                _ => {}
                            }
                        }
                        "tool_use" => {
                            let name = b["name"].as_str().unwrap_or("tool").to_string();
                            let (summary, path, detail) = describe_tool(&name, &b["input"], |p| self.rel(p));
                            let path = path.map(|p| self.abs(&p));
                            self.entries.push(Entry::Tool { name, summary, path, detail, result: None });
                            if let Some(id) = b["id"].as_str() {
                                self.tools.insert(id.to_string(), self.entries.len() - 1);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                let Some(blocks) = v["message"]["content"].as_array() else { return };
                for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                    let Some(&i) = b["tool_use_id"].as_str().and_then(|id| self.tools.get(id)) else { continue };
                    let is_err = b["is_error"].as_bool().unwrap_or(false);
                    let text = match &b["content"] {
                        Value::String(s) => s.clone(),
                        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                        _ => String::new(),
                    };
                    if let Some(Entry::Tool { name, result, .. }) = self.entries.get_mut(i) {
                        *result = Some((clip(&text), is_err));
                        if !is_err && matches!(name.as_str(), "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "Bash") {
                            actions.push(Action::FilesChanged);
                        }
                    }
                }
            }
            "control_request" if v["request"]["subtype"] == "can_use_tool" => {
                let req = &v["request"];
                let tool = req["tool_name"].as_str().unwrap_or("tool").to_string();
                let input = req["input"].clone();
                let (summary, _, detail) = describe_tool(&tool, &input, |p| self.rel(p));
                let questions = if tool == "AskUserQuestion" {
                    input["questions"].as_array().map(|qs| {
                        qs.iter().map(|q| Question {
                            question: q["question"].as_str().unwrap_or("").into(),
                            options: q["options"].as_array().map(|o| o.iter().map(|o| (o["label"].as_str().unwrap_or("").into(), o["description"].as_str().unwrap_or("").into())).collect()).unwrap_or_default(),
                            chosen: None,
                        }).collect()
                    }).unwrap_or_default()
                } else {
                    vec![]
                };
                let suggestions = req.get("permission_suggestions").filter(|s| s.as_array().map(|a| !a.is_empty()).unwrap_or(false)).cloned();
                self.entries.push(Entry::Ask {
                    request_id: v["request_id"].as_str().unwrap_or("").into(),
                    tool,
                    summary,
                    detail,
                    input,
                    suggestions,
                    questions,
                    answer: Answer::Pending,
                });
            }
            "control_request" => {
                // Anything else we don't implement: answer so Claude doesn't wait forever.
                if let Some(id) = v["request_id"].as_str() {
                    let id = id.to_string();
                    self.write_line(json!({"type": "control_response", "response": {"subtype": "error", "request_id": id, "error": "Not supported by Polyglot"}}));
                }
            }
            "control_cancel_request" => {
                let id = v["request_id"].as_str().unwrap_or("");
                for e in &mut self.entries {
                    if let Entry::Ask { request_id, answer, .. } = e {
                        if request_id == id && *answer == Answer::Pending {
                            *answer = Answer::Cancelled;
                        }
                    }
                }
            }
            "result" => {
                self.busy = false;
                self.streaming.clear();
                for e in &mut self.entries {
                    if let Entry::Ask { answer, .. } = e {
                        if *answer == Answer::Pending {
                            *answer = Answer::Cancelled;
                        }
                    }
                }
                if v["is_error"].as_bool().unwrap_or(false) {
                    let msg = v["result"].as_str().map(String::from).or_else(|| v["errors"].as_array().map(|e| e.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("\n"))).unwrap_or_else(|| "Claude Code reported an error.".into());
                    // The error text usually already arrived as an assistant message.
                    // so turn that message into the error card rather than showing it twice.
                    let n = self.entries.len();
                    match self.entries.iter().rposition(|e| matches!(e, Entry::Text(t) if t.trim() == msg.trim())) {
                        Some(i) if i + 2 >= n => self.entries[i] = Entry::Error(msg),
                        _ => self.entries.push(Entry::Error(msg)),
                    }
                } else {
                    let secs = v["duration_ms"].as_f64().map(|d| d / 1000.0).or_else(|| self.turn_started.map(|t| t.elapsed().as_secs_f64())).unwrap_or(0.0);
                    let turns = v["num_turns"].as_u64().unwrap_or(1);
                    let mut s = format!("Done in {}", fmt_secs(secs));
                    if turns > 1 {
                        s.push_str(&format!(" · {turns} steps"));
                    }
                    if let Some(c) = v["total_cost_usd"].as_f64().filter(|c| *c > 0.0) {
                        s.push_str(&format!(" · ${c:.2}"));
                    }
                    self.entries.push(Entry::Done(s));
                }
                actions.push(Action::FilesChanged);
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------- UI

    pub fn ui(&mut self, ui: &mut Ui, accent: Color32, editor: &EditorContext) -> Vec<Action> {
        let mut actions = vec![];
        let ctx = ui.ctx().clone();
        // Header
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
            icons::paint(ui.painter(), r.shrink(2.0), Icon::Sparkle, CLAUDE_COLOR);
            ui.label(RichText::new("Claude Code").size(14.0).strong());
            if let Some(m) = &self.model {
                ui.label(RichText::new(short_model(m)).size(11.0).weak());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if icons::button(ui, Icon::NewFile, 26.0, false, "New conversation").clicked() {
                    self.new_chat();
                }
            });
        });
        ui.add_space(4.0);

        // Transcript
        let footer_id = Id::new("claude-footer-h");
        let footer_h = ui.data(|d| d.get_temp::<f32>(footer_id)).unwrap_or(100.0);
        let avail = ui.available_height() - footer_h;
        let mut answer: Option<(usize, bool, bool)> = None;
        ScrollArea::vertical().id_salt("claude-scroll").max_height(avail.max(60.0)).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if self.entries.is_empty() {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                    icons::paint(ui.painter(), r, Icon::Sparkle, CLAUDE_COLOR);
                    ui.add_space(6.0);
                    ui.label(RichText::new("Ask Claude to explain, fix or build something").size(13.0));
                    ui.label(RichText::new("Runs your installed Claude Code in this folder").size(11.5).weak());
                });
            }
            let n = self.entries.len();
            for i in 0..n {
                ui.add_space(6.0);
                match &mut self.entries[i] {
                    Entry::User(t) => {
                        egui::Frame::new().fill(accent.gamma_multiply(0.14)).corner_radius(10.0).inner_margin(egui::Margin::symmetric(10, 7)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(RichText::new(t.as_str()).size(13.0)).wrap());
                        });
                    }
                    Entry::Text(t) => markdown(ui, t),
                    Entry::Tool { name, summary, path, detail, result } => {
                        let color = match result {
                            Some((_, true)) => ui.visuals().error_fg_color,
                            Some(_) => Color32::from_rgb(0x6C, 0xC6, 0x7A),
                            None => ui.visuals().text_color().gamma_multiply(0.5),
                        };
                        let id = Id::new(("claude-tool", i));
                        let mut open = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(matches!(name.as_str(), "Edit" | "MultiEdit"));
                        let has_body = !matches!(detail, Detail::None) || result.as_ref().map(|r| !r.0.trim().is_empty()).unwrap_or(false);
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 3.5, color);
                            let label = RichText::new(format!("{name}  ")).size(12.0).strong();
                            ui.label(label);
                            let resp = ui.add(egui::Label::new(RichText::new(summary.as_str()).size(12.0).monospace().weak()).truncate().sense(Sense::click()));
                            if resp.clicked() {
                                if let Some(p) = path.as_ref().filter(|p| p.is_file()) {
                                    actions.push(Action::OpenFile(p.clone()));
                                } else if has_body {
                                    open = !open;
                                }
                            }
                            if path.is_some() {
                                resp.on_hover_text("Open file");
                            }
                            if has_body {
                                let icon = if open { Icon::ChevronDown } else { Icon::ChevronRight };
                                if icons::button(ui, icon, 18.0, false, "Details").clicked() {
                                    open = !open;
                                }
                            }
                        });
                        ui.data_mut(|d| d.insert_temp(id, open));
                        if open {
                            detail_ui(ui, detail);
                            if let Some((r, err)) = result {
                                if !r.trim().is_empty() {
                                    code_block(ui, r, if *err { Some(ui.visuals().error_fg_color) } else { None });
                                }
                            }
                        }
                    }
                    Entry::Ask { tool, summary, detail, questions, answer: state, suggestions, .. } => {
                        let pending = *state == Answer::Pending;
                        let stroke = if pending { CLAUDE_COLOR } else { ui.visuals().widgets.noninteractive.bg_stroke.color };
                        egui::Frame::new().stroke(egui::Stroke::new(1.0, stroke)).corner_radius(10.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let title = match tool.as_str() {
                                "ExitPlanMode" => "Claude has a plan".to_string(),
                                "AskUserQuestion" => "Claude has a question".to_string(),
                                _ => format!("Allow {tool}?"),
                            };
                            ui.label(RichText::new(title).strong().size(13.0));
                            if tool != "ExitPlanMode" && tool != "AskUserQuestion" {
                                ui.add(egui::Label::new(RichText::new(summary.as_str()).monospace().size(12.0)).wrap());
                            }
                            if tool == "ExitPlanMode" {
                                if let Detail::Text(t) = detail {
                                    markdown(ui, t);
                                }
                            } else {
                                detail_ui(ui, detail);
                            }
                            for (qi, q) in questions.iter_mut().enumerate() {
                                ui.add_space(4.0);
                                ui.add(egui::Label::new(RichText::new(q.question.as_str()).size(13.0)).wrap());
                                for (oi, (label, desc)) in q.options.iter().enumerate() {
                                    let r = ui.add_enabled(pending, egui::Button::selectable(q.chosen == Some(oi), label.as_str()));
                                    let r = if desc.is_empty() { r } else { r.on_hover_text(desc.as_str()) };
                                    if r.clicked() {
                                        q.chosen = Some(oi);
                                    }
                                }
                                let _ = qi;
                            }
                            ui.add_space(4.0);
                            match state {
                                Answer::Pending => {
                                    ui.horizontal(|ui| {
                                        let ready = questions.iter().all(|q| q.chosen.is_some());
                                        let (yes, no) = match tool.as_str() {
                                            "ExitPlanMode" => ("Approve plan", "Keep planning"),
                                            "AskUserQuestion" => ("Answer", "Skip"),
                                            _ => ("Allow", "Deny"),
                                        };
                                        let allow = ui.add_enabled(ready, egui::Button::new(RichText::new(yes).color(Color32::WHITE)).fill(CLAUDE_COLOR));
                                        if allow.clicked() {
                                            answer = Some((i, true, false));
                                        }
                                        if suggestions.is_some() && ui.button("Always allow").on_hover_text("Allow this for the rest of the conversation").clicked() {
                                            answer = Some((i, true, true));
                                        }
                                        if ui.button(no).clicked() {
                                            answer = Some((i, false, false));
                                        }
                                    });
                                }
                                Answer::Allowed => {
                                    ui.label(RichText::new("Allowed").size(11.5).weak());
                                }
                                Answer::Denied => {
                                    ui.label(RichText::new("Denied").size(11.5).weak());
                                }
                                Answer::Cancelled => {
                                    ui.label(RichText::new("No longer needed").size(11.5).weak());
                                }
                            }
                        });
                    }
                    Entry::Done(s) => {
                        ui.label(RichText::new(s.as_str()).size(11.0).weak());
                    }
                    Entry::Error(s) => {
                        egui::Frame::new().fill(ui.visuals().error_fg_color.gamma_multiply(0.12)).corner_radius(8.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(RichText::new(s.as_str()).size(12.5).color(ui.visuals().error_fg_color)).wrap());
                        });
                    }
                }
            }
            if self.busy {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(12.0).color(CLAUDE_COLOR));
                    let waiting = self.entries.iter().any(|e| matches!(e, Entry::Ask { answer: Answer::Pending, .. }));
                    let secs = self.turn_started.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                    let msg = if waiting { "Waiting for you".to_string() } else if self.starting { "Starting Claude Code…".to_string() } else { format!("Working… {}", fmt_secs(secs)) };
                    ui.label(RichText::new(msg).size(12.0).weak());
                });
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
            ui.add_space(4.0);
        });
        if let Some((i, allow, always)) = answer {
            self.answer(i, allow, always);
        }

        // Prompt box
        let footer_top = ui.cursor().top();
        ui.add_space(6.0);
        let input_id = Id::new("claude-input");
        let mut send = false;
        if ctx.memory(|m| m.has_focus(input_id)) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            send = true;
        }
        egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(10.0)
            .stroke(egui::Stroke::new(1.0, if ctx.memory(|m| m.has_focus(input_id)) { accent.gamma_multiply(0.7) } else { ui.visuals().widgets.noninteractive.bg_stroke.color }))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let hint = if self.busy { "Queue another message…" } else { "Ask Claude… (Enter to send, Shift+Enter for a new line)" };
                let r = ScrollArea::vertical().id_salt("claude-input-scroll").max_height(90.0).show(ui, |ui| {
                    ui.add(TextEdit::multiline(&mut self.input).id(input_id).frame(egui::Frame::NONE).desired_rows(2).desired_width(f32::INFINITY).hint_text(hint).font(FontId::proportional(13.0)))
                });
                if self.focus_input {
                    // Put the cursor after whatever was just added.
                    let mut st = egui::text_edit::TextEditState::load(ui.ctx(), input_id).unwrap_or_default();
                    let end = egui::text::CCursor::new(self.input.chars().count());
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
                    st.store(ui.ctx(), input_id);
                    r.inner.request_focus();
                    self.focus_input = false;
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // Context chip: the file (and selection) Claude will be told about.
                    if let Some(f) = &editor.file {
                        let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let label = match &editor.selection {
                            Some((a, b, _)) if a == b => format!("{name}:{a}"),
                            Some((a, b, _)) => format!("{name}:{a}-{b}"),
                            None => name,
                        };
                        let on = self.include_context;
                        let txt = RichText::new(label).size(11.0).color(if on { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() });
                        let txt = if on { txt } else { txt.strikethrough() };
                        if ui.add(egui::Button::new(txt).corner_radius(8.0).small()).on_hover_text(if on { "Claude sees this file and selection. Click to leave it out." } else { "Click to tell Claude about the open file" }).clicked() {
                            self.include_context = !on;
                        }
                    }
                    let mut mode = self.mode;
                    egui::ComboBox::from_id_salt("claude-mode").selected_text(RichText::new(mode.label()).size(11.0)).width(130.0).show_ui(ui, |ui| {
                        for m in [Mode::Ask, Mode::AcceptEdits, Mode::Plan] {
                            ui.selectable_value(&mut mode, m, m.label());
                        }
                    });
                    self.set_mode(mode);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.busy {
                            if ui.add(egui::Button::new(RichText::new("Stop").size(12.0))).on_hover_text("Interrupt Claude").clicked() {
                                self.interrupt();
                            }
                        }
                        let can_send = !self.input.trim().is_empty();
                        if ui.add_enabled(can_send, egui::Button::new(RichText::new("Send").size(12.0).color(Color32::WHITE)).fill(CLAUDE_COLOR)).clicked() {
                            send = true;
                        }
                    });
                });
            });
        let h = ui.min_rect().bottom() - footer_top;
        if (h - footer_h).abs() > 0.5 {
            ui.data_mut(|d| d.insert_temp(footer_id, h));
            ctx.request_repaint();
        }
        if send {
            self.send_prompt(&ctx, editor);
            self.focus_input = true;
        }
        actions
    }
}

// ------------------------------------------------------------------ helpers

const NOT_FOUND: &str = "Claude Code isn't installed, or Polyglot can't find it.\n\nInstall it with:\ncurl -fsSL https://claude.ai/install.sh | bash\n\nthen run `claude` once in a terminal to sign in. If it lives somewhere unusual, set its path with “Claude Code: Set Path to claude…” in the command palette.";

/// PATH as the user's login shell sets it. Apps started from the Dock or Finder get a minimal
/// PATH, so `claude` (and the `node` it may need) wouldn't be found otherwise.
pub fn login_path() -> Option<String> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        if cfg!(windows) {
            return std::env::var("PATH").ok();
        }
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let out = Command::new(shell).args(["-l", "-c", "printf %s \"$PATH\""]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let mut parts: Vec<String> = p.split(':').filter(|s| !s.is_empty()).map(String::from).collect();
        if let Ok(cur) = std::env::var("PATH") {
            for s in cur.split(':') {
                if !s.is_empty() && !parts.iter().any(|x| x == s) {
                    parts.push(s.into());
                }
            }
        }
        (!parts.is_empty()).then(|| parts.join(":"))
    })
    .clone()
}

pub fn find_claude() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "claude.exe" } else { "claude" };
    let mut dirs: Vec<PathBuf> = vec![];
    if let Some(p) = login_path().or_else(|| std::env::var("PATH").ok()) {
        dirs.extend(std::env::split_paths(&p));
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from) {
        for d in [".claude/local", ".local/bin", ".npm-global/bin", ".bun/bin", ".volta/bin"] {
            dirs.push(home.join(d));
        }
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].iter().map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

fn context_note(e: &EditorContext) -> Option<String> {
    let f = e.file.as_ref()?;
    let rel = e.root.as_ref().and_then(|r| f.strip_prefix(r).ok()).unwrap_or(f).display().to_string();
    Some(match &e.selection {
        Some((a, b, text)) if !text.is_empty() && text.len() <= 6000 => {
            format!("(Context from my editor: I have {rel} open with lines {a}-{b} selected:\n```\n{text}\n```)")
        }
        Some((a, b, _)) if a != b => format!("(Context from my editor: I have {rel} open with lines {a}-{b} selected.)"),
        _ => format!("(Context from my editor: I have {rel} open.)"),
    })
}

fn clip(s: &str) -> String {
    let mut out: String = s.lines().take(MAX_RESULT_LINES).collect::<Vec<_>>().join("\n");
    if out.len() > MAX_RESULT_CHARS {
        let mut cut = MAX_RESULT_CHARS;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    if out.len() < s.trim_end().len() {
        out.push_str("\n…");
    }
    out
}

fn fmt_secs(s: f64) -> String {
    if s < 60.0 {
        format!("{s:.0}s")
    } else {
        format!("{}m {:02}s", (s / 60.0) as u64, (s % 60.0) as u64)
    }
}

/// `claude-opus-5-5-20261101` -> `Opus 5.5`.
fn short_model(m: &str) -> String {
    let parts: Vec<&str> = m.split('[').next().unwrap_or(m).trim_start_matches("claude-").split('-').filter(|p| !p.is_empty() && p.len() < 8).collect();
    let (names, nums): (Vec<&str>, Vec<&str>) = parts.iter().partition(|p| !p.chars().all(|c| c.is_ascii_digit()));
    let mut name: String = names.join(" ");
    if let Some(f) = name.get(0..1) {
        name = f.to_uppercase() + &name[1..];
    }
    if nums.is_empty() { name } else { format!("{name} {}", nums.join(".")) }
}

fn first_line(s: &str, max: usize) -> String {
    let l = s.lines().next().unwrap_or("");
    if l.chars().count() > max {
        format!("{}…", l.chars().take(max).collect::<String>())
    } else if s.lines().nth(1).is_some() {
        format!("{l} …")
    } else {
        l.to_string()
    }
}

fn diff_lines(old: &str, new: &str) -> Vec<(char, String)> {
    let mut v: Vec<(char, String)> = old.lines().map(|l| ('-', l.to_string())).collect();
    v.extend(new.lines().map(|l| ('+', l.to_string())));
    v.truncate(60);
    v
}

/// One-line summary, file path (if any) and expandable detail for a tool call.
pub fn describe_tool(name: &str, input: &Value, rel: impl Fn(&str) -> String) -> (String, Option<String>, Detail) {
    let s = |k: &str| input[k].as_str().unwrap_or("").to_string();
    let file = input["file_path"].as_str().or(input["notebook_path"].as_str()).map(String::from);
    match name {
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let p = file.clone().unwrap_or_default();
            let detail = match name {
                "Edit" => Detail::Diff(diff_lines(&s("old_string"), &s("new_string"))),
                "MultiEdit" => Detail::Diff(input["edits"].as_array().map(|es| es.iter().flat_map(|e| diff_lines(e["old_string"].as_str().unwrap_or(""), e["new_string"].as_str().unwrap_or(""))).take(60).collect()).unwrap_or_default()),
                "Write" => Detail::Diff(s("content").lines().take(60).map(|l| ('+', l.to_string())).collect()),
                _ => Detail::None,
            };
            (rel(&p), file, detail)
        }
        "Bash" => {
            let cmd = s("command");
            let desc = s("description");
            let detail = if cmd.lines().count() > 1 || cmd.len() > 60 { Detail::Text(cmd.clone()) } else { Detail::None };
            let summary = if desc.is_empty() { format!("$ {}", first_line(&cmd, 80)) } else { format!("$ {}  · {desc}", first_line(&cmd, 60)) };
            (summary, None, detail)
        }
        "Grep" => (format!("\"{}\"{}", s("pattern"), input["path"].as_str().map(|p| format!(" in {}", rel(p))).unwrap_or_default()), None, Detail::None),
        "Glob" => (s("pattern"), None, Detail::None),
        "LS" => (rel(&s("path")), None, Detail::None),
        "WebFetch" => (s("url"), None, Detail::None),
        "WebSearch" => (s("query"), None, Detail::None),
        "Task" | "Agent" => (s("description"), None, Detail::Text(s("prompt"))),
        "TodoWrite" => {
            let todos = input["todos"].as_array().cloned().unwrap_or_default();
            let lines: Vec<String> = todos
                .iter()
                .map(|t| {
                    let mark = match t["status"].as_str() {
                        Some("completed") => "✓",
                        Some("in_progress") => "•",
                        _ => "○",
                    };
                    format!("{mark} {}", t["content"].as_str().unwrap_or(""))
                })
                .collect();
            (format!("{} items", todos.len()), None, Detail::Text(lines.join("\n")))
        }
        "ExitPlanMode" => ("Plan ready".into(), None, Detail::Text(s("plan"))),
        "AskUserQuestion" => ("Question".into(), None, Detail::None),
        _ => {
            let compact = input.to_string();
            (first_line(&compact, 80), None, if compact.len() > 80 { Detail::Text(serde_json::to_string_pretty(input).unwrap_or(compact)) } else { Detail::None })
        }
    }
}

fn detail_ui(ui: &mut Ui, d: &Detail) {
    match d {
        Detail::None => {}
        Detail::Text(t) if !t.trim().is_empty() => code_block(ui, t, None),
        Detail::Text(_) => {}
        Detail::Diff(lines) if !lines.is_empty() => {
            let font = FontId::monospace(11.5);
            let (add, del) = (Color32::from_rgb(0x6C, 0xC6, 0x7A), Color32::from_rgb(0xE0, 0x6C, 0x75));
            let mut job = LayoutJob::default();
            for (k, l) in lines {
                let c = if *k == '+' { add } else { del };
                job.append(&format!("{k} {l}\n"), 0.0, TextFormat { font_id: font.clone(), color: c, background: c.gamma_multiply(0.08), ..Default::default() });
            }
            block_frame(ui, |ui| {
                ScrollArea::horizontal().id_salt(ui.next_auto_id()).show(ui, |ui| {
                    ui.add(egui::Label::new(job).extend());
                });
            });
        }
        Detail::Diff(_) => {}
    }
}

fn block_frame(ui: &mut Ui, f: impl FnOnce(&mut Ui)) {
    egui::Frame::new().fill(ui.visuals().extreme_bg_color).corner_radius(8.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        f(ui)
    });
}

fn code_block(ui: &mut Ui, text: &str, color: Option<Color32>) {
    block_frame(ui, |ui| {
        ScrollArea::horizontal().id_salt(ui.next_auto_id()).show(ui, |ui| {
            let mut t = RichText::new(text.trim_end()).monospace().size(11.5);
            if let Some(c) = color {
                t = t.color(c);
            }
            ui.add(egui::Label::new(t).extend());
        });
    });
}

/// Tiny Markdown renderer: fenced code, headings, bullets, `code` and **bold**.
fn markdown(ui: &mut Ui, text: &str) {
    let mut para: Vec<&str> = vec![];
    let mut code: Option<Vec<&str>> = None;
    let flush = |ui: &mut Ui, para: &mut Vec<&str>| {
        if !para.is_empty() {
            inline(ui, &para.join("\n"), 13.0, false);
            para.clear();
        }
    };
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            match code.take() {
                Some(lines) => code_block(ui, &lines.join("\n"), None),
                None => {
                    flush(ui, &mut para);
                    code = Some(vec![]);
                }
            }
            continue;
        }
        if let Some(c) = &mut code {
            c.push(line);
            continue;
        }
        let t = line.trim_start();
        if t.starts_with('#') {
            flush(ui, &mut para);
            inline(ui, t.trim_start_matches('#').trim(), 14.0, true);
        } else if t.is_empty() {
            flush(ui, &mut para);
            ui.add_space(2.0);
        } else {
            para.push(line);
        }
    }
    if let Some(lines) = code {
        code_block(ui, &lines.join("\n"), None);
    }
    flush(ui, &mut para);
}

fn inline(ui: &mut Ui, text: &str, size: f32, heading: bool) {
    let color = if heading { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
    let normal = FontId::proportional(size);
    let bold = FontId::new(size, egui::FontFamily::Name("bold".into()));
    let bold = if ui.ctx().fonts(|f| f.families().contains(&egui::FontFamily::Name("bold".into()))) { bold } else { normal.clone() };
    let mono = FontId::monospace(size - 1.0);
    let code_bg = ui.visuals().extreme_bg_color;
    let mut job = LayoutJob::default();
    job.wrap.max_width = ui.available_width();
    let (mut in_code, mut in_bold) = (false, heading);
    let mut buf = String::new();
    let push = |job: &mut LayoutJob, buf: &mut String, in_code: bool, in_bold: bool| {
        if buf.is_empty() {
            return;
        }
        let fmt = if in_code {
            TextFormat { font_id: mono.clone(), color, background: code_bg, ..Default::default() }
        } else {
            TextFormat { font_id: if in_bold { bold.clone() } else { normal.clone() }, color, ..Default::default() }
        };
        job.append(buf, 0.0, fmt);
        buf.clear();
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            push(&mut job, &mut buf, in_code, in_bold);
            in_code = !in_code;
        } else if c == '*' && !in_code && chars.peek() == Some(&'*') {
            chars.next();
            push(&mut job, &mut buf, in_code, in_bold);
            in_bold = !in_bold;
        } else {
            buf.push(c);
        }
    }
    push(&mut job, &mut buf, in_code, in_bold);
    ui.add(egui::Label::new(job).wrap());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(p: &mut ClaudePanel, lines: &[Value]) -> Vec<Action> {
        let mut actions = vec![];
        for l in lines {
            p.handle(l, &mut actions);
        }
        actions
    }

    #[test]
    fn streams_text_then_replaces_with_final() {
        let mut p = ClaudePanel::default();
        feed(&mut p, &[
            json!({"type":"system","subtype":"init","session_id":"abc","model":"claude-opus-5-5"}),
            json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}}),
        ]);
        assert!(matches!(&p.entries[..], [Entry::Text(t)] if t == "Hello"));
        feed(&mut p, &[json!({"type":"assistant","message":{"content":[{"type":"text","text":"Hello!"}]}})]);
        assert!(matches!(&p.entries[..], [Entry::Text(t)] if t == "Hello!"));
        assert_eq!(p.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn tool_call_and_result() {
        let mut p = ClaudePanel::default();
        p.cwd = Some(PathBuf::from("/w"));
        p.busy = true;
        let a = feed(&mut p, &[
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/w/src/a.rs","old_string":"a","new_string":"b"}}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}),
            json!({"type":"result","subtype":"success","is_error":false,"duration_ms":2500,"num_turns":2}),
        ]);
        match &p.entries[0] {
            Entry::Tool { summary, path, result, detail, .. } => {
                assert_eq!(summary, "src/a.rs");
                assert_eq!(path.as_deref(), Some(Path::new("/w/src/a.rs")));
                assert_eq!(result.as_ref().unwrap().0, "ok");
                assert_eq!(detail, &Detail::Diff(vec![('-', "a".into()), ('+', "b".into())]));
            }
            e => panic!("{e:?}"),
        }
        assert!(matches!(&p.entries[1], Entry::Done(s) if s.starts_with("Done in")));
        assert!(!p.busy());
        assert!(a.iter().any(|a| matches!(a, Action::FilesChanged)));
    }

    #[test]
    fn permission_round_trip() {
        let mut p = ClaudePanel::default();
        feed(&mut p, &[json!({"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}})]);
        assert!(matches!(&p.entries[0], Entry::Ask { answer: Answer::Pending, .. }));
        p.answer(0, true, false);
        assert!(matches!(&p.entries[0], Entry::Ask { answer: Answer::Allowed, .. }));
        // No process: the response is queued for when Claude starts.
        let v: Value = serde_json::from_str(&p.outbox[0]).unwrap();
        assert_eq!(v["type"], "control_response");
        assert_eq!(v["response"]["request_id"], "r1");
        assert_eq!(v["response"]["response"]["behavior"], "allow");
        assert_eq!(v["response"]["response"]["updatedInput"]["command"], "ls");
    }

    #[test]
    fn ask_user_question_answers() {
        let mut p = ClaudePanel::default();
        feed(&mut p, &[json!({"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which?","options":[{"label":"A","description":""},{"label":"B","description":""}]}]}}})]);
        if let Entry::Ask { questions, .. } = &mut p.entries[0] {
            questions[0].chosen = Some(1);
        }
        p.answer(0, true, false);
        let v: Value = serde_json::from_str(&p.outbox[0]).unwrap();
        assert_eq!(v["response"]["response"]["updatedInput"]["answers"]["Which?"], "B");
    }

    #[test]
    fn model_names() {
        assert_eq!(short_model("claude-opus-5-5"), "Opus 5.5");
        assert_eq!(short_model("claude-sonnet-4-5-20250929"), "Sonnet 4.5");
        assert_eq!(short_model("claude-haiku-5-5[1m]"), "Haiku 5.5");
    }

    #[test]
    fn subagent_messages_are_skipped_and_clip_works() {
        let mut p = ClaudePanel::default();
        feed(&mut p, &[json!({"type":"assistant","parent_tool_use_id":"x","message":{"content":[{"type":"text","text":"inner"}]}})]);
        assert!(p.entries.is_empty());
        let long = "x\n".repeat(100);
        assert!(clip(&long).ends_with('…'));
        assert_eq!(clip("short"), "short");
    }
}
