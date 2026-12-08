//! The editor window: explorer, tabs, editor, search, command palette, status bar.
#![allow(deprecated)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use eframe::egui::{
    self, text::CCursor, text::CCursorRange, text::LayoutJob, Align, Color32, FontId, Id, Key, KeyboardShortcut,
    Layout, Modifiers, RichText, ScrollArea, Sense, TextEdit, TextFormat, Ui, Vec2,
};
use serde::{Deserialize, Serialize};

use crate::edit_ops::{self, Edit};
use crate::icons::{self, Icon};
use crate::split::{self, Edge, GroupId};
use crate::highlight::{to_color, DocHighlight, Highlighting};
use crate::terminal::{PanelAction, Terminal};
use crate::git::{self, Kind, LineMark};
use crate::workspace::{self, fuzzy, FileHits, SearchJob, SearchOptions, Workspace};

// ------------------------------------------------------------------ settings

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Settings {
    pub theme: String,
    pub font_size: f32,
    pub word_wrap: bool,
    pub tab_size: usize,
    pub insert_spaces: bool,
    pub show_sidebar: bool,
    pub last_folder: Option<PathBuf>,
    pub recent: Vec<PathBuf>,
    pub auto_save: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "Catppuccin Mocha".into(),
            font_size: 14.0,
            word_wrap: false,
            tab_size: 4,
            insert_spaces: true,
            show_sidebar: true,
            last_folder: None,
            recent: vec![],
            auto_save: false,
        }
    }
}

// ------------------------------------------------------------------ documents

pub struct Doc {
    id: Id,
    path: Option<PathBuf>,
    title: String,
    text: String,
    saved: String,
    syntax: String,
    hl: DocHighlight,
    /// Selection to apply on the next frame (char indices) + whether to scroll there.
    jump: Option<(usize, usize)>,
    line_ending_crlf: bool,
    last_edit: f64,
    /// Committed version of the file (for change markers), loaded lazily.
    head: Option<Option<String>>,
    marks: (u64, Vec<Option<LineMark>>),
}
impl Doc {
    fn dirty(&self) -> bool {
        self.text != self.saved
    }
}

// ------------------------------------------------------------------ commands

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cmd {
    NewFile, OpenFolder, OpenFile, Save, SaveAs, SaveAll, CloseTab, CloseAll, Revert,
    QuickOpen, Palette, GotoLine, Find, FindInFiles, ToggleSidebar, ShowExplorer, NextTab, PrevTab,
    PickTheme, PickLanguage, ZoomIn, ZoomOut, ZoomReset, ToggleWrap, ToggleAutoSave, ToggleComment,
    Indent, Outdent, MoveLineUp, MoveLineDown, DuplicateLine, DeleteLine, TabSize, IndentWithTabs,
    RefreshExplorer, NewFolder, ShowLanguages, Shortcuts, Quit,
    ToggleTerminal, NewTerminal, KillTerminal, ClearTerminal,
    ShowGit, GitCommit, GitPull, GitPush, GitRefresh, GitStageAll,
    SplitRight, SplitDown, JoinGroups, FocusNextGroup, FocusGroup1, FocusGroup2, FocusGroup3, MoveToNextGroup, MoveToPrevGroup,
}

const fn sc(m: Modifiers, k: Key) -> Option<KeyboardShortcut> {
    Some(KeyboardShortcut::new(m, k))
}
const CMD: Modifiers = Modifiers::COMMAND;
const CMD_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::COMMAND };
const ALT: Modifiers = Modifiers::ALT;
const CMD_ALT: Modifiers = Modifiers { alt: true, ..Modifiers::COMMAND };
const ALT_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::ALT };
/// The terminal keeps Ctrl+` on every platform, like other editors.
const CTRL: Modifiers = Modifiers::CTRL;
const CTRL_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::CTRL };

/// (command, palette label, shortcut). Order matters for shortcut matching (more modifiers first).
const COMMANDS: &[(Cmd, &str, Option<KeyboardShortcut>)] = &[
    (Cmd::MoveToNextGroup, "View: Move Editor into Next Group", sc(CMD_ALT, Key::ArrowRight)),
    (Cmd::MoveToPrevGroup, "View: Move Editor into Previous Group", sc(CMD_ALT, Key::ArrowLeft)),
    (Cmd::Palette, "Show All Commands", sc(CMD_SHIFT, Key::P)),
    (Cmd::NewTerminal, "Terminal: Create New Terminal", sc(CTRL_SHIFT, Key::Backtick)),
    (Cmd::ToggleTerminal, "View: Toggle Terminal", sc(CTRL, Key::Backtick)),
    (Cmd::KillTerminal, "Terminal: Kill the Active Terminal", None),
    (Cmd::ClearTerminal, "Terminal: Clear", None),
    (Cmd::FindInFiles, "Search: Find in Files", sc(CMD_SHIFT, Key::F)),
    (Cmd::ShowExplorer, "View: Show Explorer", sc(CMD_SHIFT, Key::E)),
    (Cmd::ShowGit, "Git: Show Changes", sc(CMD_SHIFT, Key::G)),
    (Cmd::SaveAs, "File: Save As…", sc(CMD_SHIFT, Key::S)),
    (Cmd::DeleteLine, "Edit: Delete Line", sc(CMD_SHIFT, Key::K)),
    (Cmd::PrevTab, "View: Previous Editor", sc(CMD_SHIFT, Key::Tab)),
    (Cmd::DuplicateLine, "Edit: Duplicate Line Down", sc(ALT_SHIFT, Key::ArrowDown)),
    (Cmd::MoveLineUp, "Edit: Move Line Up", sc(ALT, Key::ArrowUp)),
    (Cmd::MoveLineDown, "Edit: Move Line Down", sc(ALT, Key::ArrowDown)),
    (Cmd::ToggleWrap, "View: Toggle Word Wrap", sc(ALT, Key::Z)),
    (Cmd::QuickOpen, "Go to File…", sc(CMD, Key::P)),
    (Cmd::SplitRight, "View: Split Editor Right", sc(CMD, Key::Backslash)),
    (Cmd::SplitDown, "View: Split Editor Down", None),
    (Cmd::JoinGroups, "View: Join All Editor Groups", None),
    (Cmd::FocusNextGroup, "View: Focus Next Editor Group", None),
    (Cmd::FocusGroup1, "View: Focus First Editor Group", sc(CMD, Key::Num1)),
    (Cmd::FocusGroup2, "View: Focus Second Editor Group", sc(CMD, Key::Num2)),
    (Cmd::FocusGroup3, "View: Focus Third Editor Group", sc(CMD, Key::Num3)),
    (Cmd::NewFile, "File: New Untitled File", sc(CMD, Key::N)),
    (Cmd::OpenFolder, "File: Open Folder…", sc(CMD, Key::O)),
    (Cmd::OpenFile, "File: Open File…", None),
    (Cmd::Save, "File: Save", sc(CMD, Key::S)),
    (Cmd::SaveAll, "File: Save All", None),
    (Cmd::CloseTab, "View: Close Editor", sc(CMD, Key::W)),
    (Cmd::CloseAll, "View: Close All Editors", None),
    (Cmd::Revert, "File: Revert File", None),
    (Cmd::GotoLine, "Go to Line/Column…", sc(CMD, Key::G)),
    (Cmd::Find, "Edit: Find", sc(CMD, Key::F)),
    (Cmd::ToggleSidebar, "View: Toggle Side Bar", sc(CMD, Key::B)),
    (Cmd::NextTab, "View: Next Editor", sc(CMD, Key::Tab)),
    (Cmd::ToggleComment, "Edit: Toggle Line Comment", sc(CMD, Key::Slash)),
    (Cmd::Indent, "Edit: Indent Line", sc(CMD, Key::CloseBracket)),
    (Cmd::Outdent, "Edit: Outdent Line", sc(CMD, Key::OpenBracket)),
    (Cmd::ZoomIn, "View: Zoom In", sc(CMD, Key::Equals)),
    (Cmd::ZoomOut, "View: Zoom Out", sc(CMD, Key::Minus)),
    (Cmd::ZoomReset, "View: Reset Zoom", sc(CMD, Key::Num0)),
    (Cmd::PickTheme, "Preferences: Color Theme", None),
    (Cmd::PickLanguage, "Change Language Mode", None),
    (Cmd::TabSize, "Indentation: Change Tab Size", None),
    (Cmd::IndentWithTabs, "Indentation: Toggle Tabs / Spaces", None),
    (Cmd::ToggleAutoSave, "File: Toggle Auto Save", None),
    (Cmd::RefreshExplorer, "Explorer: Refresh", None),
    (Cmd::NewFolder, "File: New Folder…", None),
    (Cmd::ShowLanguages, "Help: Supported Languages", None),
    (Cmd::Shortcuts, "Help: Keyboard Shortcuts", None),
    (Cmd::GitCommit, "Git: Commit", None),
    (Cmd::GitStageAll, "Git: Stage All Changes", None),
    (Cmd::GitPull, "Git: Pull", None),
    (Cmd::GitPush, "Git: Push", None),
    (Cmd::GitRefresh, "Git: Refresh", None),
    (Cmd::Quit, "File: Quit", sc(CMD, Key::Q)),
];

// ------------------------------------------------------------------ overlays

#[derive(Clone, PartialEq)]
enum PalMode {
    Files,
    Commands,
    Themes { original: String },
    Languages,
    GotoLine,
    TabSize,
    Info { shortcuts: bool },
}

#[derive(Clone)]
enum PalAction {
    Open(PathBuf),
    Run(Cmd),
    Theme(String),
    Language(String),
    Line(usize, usize),
    TabSize(usize),
    None,
}

#[derive(Clone)]
struct PalItem {
    label: String,
    detail: String,
    hint: String,
    matches: Vec<usize>,
    action: PalAction,
}

struct Palette {
    mode: PalMode,
    query: String,
    sel: usize,
    items: Vec<PalItem>,
    last_query: Option<String>,
    focus: bool,
}

enum Modal {
    Input { title: String, value: String, kind: InputKind, focus: bool },
    ConfirmDelete(PathBuf),
    ConfirmDiscard(PathBuf),
    UnsavedClose(usize),
    UnsavedQuit,
    Message(String),
}
enum InputKind {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
}

#[derive(Default)]
struct FindBar {
    query: String,
    case: bool,
    focus: bool,
}

#[derive(PartialEq, Clone, Copy)]
enum SideView {
    Explorer,
    Search,
    Git,
}

#[derive(Default)]
struct GitPanel {
    root: Option<PathBuf>,
    checked_for: Option<PathBuf>,
    status: Option<git::Status>,
    rx: Option<std::sync::mpsc::Receiver<Result<git::Status, String>>>,
    op: Option<(String, std::sync::mpsc::Receiver<Result<String, String>>)>,
    last: f64,
    message: String,
    error: Option<String>,
}

struct SearchPanel {
    query: String,
    replace: String,
    include: String,
    case: bool,
    word: bool,
    regex: bool,
    job: Option<SearchJob>,
    results: Vec<FileHits>,
    error: Option<String>,
    changed_at: Option<f64>,
    collapsed: std::collections::HashSet<PathBuf>,
    focus: bool,
}

/// A tab being dragged (egui drag-and-drop payload).
#[derive(Clone, Copy, Debug)]
struct TabDrag {
    from: GroupId,
    doc: usize,
}

/// Things the editor groups ask for while drawing, applied after the frame's panes are drawn.
#[derive(Clone, Copy, Debug)]
enum GroupAction {
    Focus(GroupId),
    Activate(GroupId, usize),
    Close(GroupId, usize),
    Split(GroupId, Edge),
    /// Show this tab in a new pane on that side (the tab stays here too).
    SplitWith(GroupId, usize, Edge),
    Move { from: GroupId, doc: usize, to: GroupId, index: Option<usize> },
    /// Split `target` on `edge` and move the tab into the new pane.
    MoveSplit { from: GroupId, doc: usize, target: GroupId, edge: Edge },
}

// ------------------------------------------------------------------ app

pub struct App {
    hl: Highlighting,
    settings: Settings,
    ws: Option<Workspace>,
    docs: Vec<Doc>,
    /// Editor groups (split panes) and which tabs each one shows.
    layout: split::Layout,
    next_id: u64,
    palette: Option<Palette>,
    modal: Option<Modal>,
    find: Option<FindBar>,
    side: SideView,
    search: SearchPanel,
    selected: Option<PathBuf>,
    toast: Option<(String, f64)>,
    theme_applied: String,
    last_accent: Color32,
    allow_quit: bool,
    pending_cmds: Vec<Cmd>,
    pending_open: Vec<PathBuf>,
    term: Terminal,
    git: GitPanel,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start: crate::Start) -> Self {
        install_fonts(&cc.egui_ctx);
        let settings: Settings = cc.storage.and_then(|s| eframe::get_value(s, eframe::APP_KEY)).unwrap_or_default();
        let mut app = Self {
            hl: Highlighting::new(),
            settings,
            ws: None,
            docs: vec![],
            layout: split::Layout::new(),
            next_id: 1,
            palette: None,
            modal: None,
            find: None,
            side: SideView::Explorer,
            search: SearchPanel {
                query: String::new(), replace: String::new(), include: String::new(), case: false, word: false, regex: false,
                job: None, results: vec![], error: None, changed_at: None, collapsed: Default::default(), focus: false,
            },
            selected: None,
            toast: None,
            theme_applied: String::new(),
            last_accent: Color32::TRANSPARENT,
            allow_quit: false,
            pending_cmds: vec![],
            pending_open: vec![],
            term: Terminal::default(),
            git: GitPanel::default(),
        };
        let folder = start.folder.clone().or_else(|| app.settings.last_folder.clone().filter(|p| p.is_dir())).or_else(|| std::env::current_dir().ok());
        if let Some(f) = &start.file {
            // Open the file first so the folder's README doesn't take the focus.
            app.docs.clear();
            if let Some(dir) = folder {
                let mut ws = Workspace::open(dir.canonicalize().unwrap_or(dir.clone()));
                ws.expanded.insert(ws.root.clone());
                app.settings.last_folder = Some(ws.root.clone());
                app.ws = Some(ws);
            }
            app.open_file(f);
            if let Some(ws) = &mut app.ws {
                let mut d = f.parent();
                while let Some(p) = d {
                    if !p.starts_with(&ws.root) { break; }
                    ws.expanded.insert(p.to_path_buf());
                    d = p.parent();
                }
            }
        } else if let Some(dir) = folder {
            app.open_folder(dir);
        }
        app.refresh_git();
        app
    }

    // -------------------------------------------------------------- files & docs

    fn open_folder(&mut self, dir: PathBuf) {
        let dir = dir.canonicalize().unwrap_or(dir);
        let mut ws = Workspace::open(dir.clone());
        ws.expanded.insert(dir.clone());
        self.ws = Some(ws);
        self.settings.last_folder = Some(dir.clone());
        self.search.results.clear();
        self.git.checked_for = None;
        self.git.rx = None;
        self.refresh_git();
        // Open the README like most editors do on a fresh folder.
        if self.docs.is_empty() {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                if let Some(readme) = rd.filter_map(Result::ok).map(|e| e.path()).find(|p| {
                    p.file_name().map(|n| n.to_string_lossy().to_lowercase().starts_with("readme")).unwrap_or(false)
                }) {
                    self.open_file(&readme);
                }
            }
        }
    }

    fn open_file(&mut self, path: &Path) -> Option<usize> {
        if let Some(i) = self.docs.iter().position(|d| d.path.as_deref() == Some(path)) {
            self.set_active(Some(i));
            self.selected = Some(path.to_path_buf());
            return Some(i);
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.notify(format!("Cannot open {}: {e}", path.display()));
                return None;
            }
        };
        if bytes.iter().take(8000).any(|b| *b == 0) {
            self.notify(format!("{} looks like a binary file", path.display()));
            return None;
        }
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let crlf = raw.contains("\r\n");
        let text = if crlf { raw.replace("\r\n", "\n") } else { raw };
        let syntax = self.hl.detect(Some(path), &text);
        let title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let doc = Doc {
            id: Id::new(("doc", self.next_id)),
            path: Some(path.to_path_buf()),
            title,
            saved: text.clone(),
            text,
            syntax,
            hl: DocHighlight::default(),
            jump: Some((0, 0)),
            line_ending_crlf: crlf,
            last_edit: 0.0,
            head: None,
            marks: (0, vec![]),
        };
        self.next_id += 1;
        self.docs.push(doc);
        let at = self.docs.len() - 1;
        self.set_active(Some(at));
        self.settings.recent.retain(|p| p != path);
        self.settings.recent.insert(0, path.to_path_buf());
        self.settings.recent.truncate(30);
        self.selected = Some(path.to_path_buf());
        Some(at)
    }

    fn new_untitled(&mut self) {
        let n = (1..).find(|n| !self.docs.iter().any(|d| d.path.is_none() && d.title == format!("Untitled-{n}"))).unwrap();
        self.docs.push(Doc {
            id: Id::new(("doc", self.next_id)),
            path: None,
            title: format!("Untitled-{n}"),
            text: String::new(),
            saved: String::new(),
            syntax: "Plain Text".into(),
            hl: DocHighlight::default(),
            jump: Some((0, 0)),
            line_ending_crlf: false,
            last_edit: 0.0,
            head: None,
            marks: (0, vec![]),
        });
        self.next_id += 1;
        self.set_active(Some(self.docs.len() - 1));
    }

    fn save(&mut self, i: usize, save_as: bool) -> bool {
        let need_path = save_as || self.docs[i].path.is_none();
        if need_path {
            let mut dlg = rfd::FileDialog::new().set_file_name(&self.docs[i].title);
            if let Some(ws) = &self.ws {
                dlg = dlg.set_directory(&ws.root);
            }
            match dlg.save_file() {
                Some(p) => {
                    let d = &mut self.docs[i];
                    d.title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    d.syntax = self.hl.detect(Some(&p), &d.text);
                    d.path = Some(p);
                }
                None => return false,
            }
        }
        let d = &mut self.docs[i];
        let path = d.path.clone().unwrap();
        let out = if d.line_ending_crlf { d.text.replace('\n', "\r\n") } else { d.text.clone() };
        match std::fs::write(&path, out) {
            Ok(()) => {
                d.saved = d.text.clone();
                self.git.last = 0.0;
                if need_path {
                    if let Some(ws) = &mut self.ws {
                        ws.refresh();
                    }
                }
                true
            }
            Err(e) => {
                self.notify(format!("Save failed: {e}"));
                false
            }
        }
    }

    fn close_doc(&mut self, i: usize, force: bool) {
        if !force && self.docs[i].dirty() {
            self.modal = Some(Modal::UnsavedClose(i));
            return;
        }
        self.docs.remove(i);
        self.layout.doc_removed(i);
    }

    /// Close a tab in one group. The document itself only closes (asking about
    /// unsaved changes) when no other group still shows it.
    fn close_tab(&mut self, gid: GroupId, i: usize) {
        if self.layout.views_of(i) > 1 {
            self.layout.remove_tab(gid, i);
            self.layout.prune();
        } else {
            self.close_doc(i, false);
        }
    }

    /// The document in the focused group's active tab.
    fn active(&self) -> Option<usize> {
        self.layout.focused().active
    }

    /// Show a document in the focused group (adding a tab if needed).
    fn set_active(&mut self, i: Option<usize>) {
        match i {
            Some(i) => self.layout.show(self.layout.focused, i),
            None => self.layout.focused_mut().active = None,
        }
    }

    /// The text editor widget id of a document as shown in a group. Every group
    /// has its own view (cursor, selection, scroll) of the shared text.
    fn view_id(&self, gid: GroupId, i: usize) -> Id {
        self.docs[i].id.with(("view", gid))
    }

    /// Split the focused group. The active document opens in the new pane too.
    fn split_focused(&mut self, edge: Edge, ctx: &egui::Context) {
        let from = self.layout.focused;
        let doc = self.active();
        let new = self.layout.split(from, edge);
        self.layout.focused = new;
        if let Some(d) = doc {
            self.layout.show(new, d);
            self.copy_view(from, new, d, ctx);
        }
    }

    /// Start a document's view in group `to` where its view in group `from` is
    /// (cursor, selection, scroll), and focus it.
    fn copy_view(&mut self, from: GroupId, to: GroupId, d: usize, ctx: &egui::Context) {
        let (a, b) = (self.view_id(from, d), self.view_id(to, d));
        if a != b {
            if let Some(st) = egui::text_edit::TextEditState::load(ctx, a) {
                st.store(ctx, b);
            }
            if let Some(off) = ctx.data(|m| m.get_temp::<f32>(a.with("offset"))) {
                ctx.data_mut(|m| m.insert_temp(b.with("init-offset"), off));
            }
            let cursor = self.layout.group(from).filter(|g| g.active == Some(d)).map(|g| g.cursor);
            if let (Some(c), Some(g)) = (cursor, self.layout.group_mut(to)) {
                g.cursor = c;
            }
        }
        ctx.memory_mut(|m| m.request_focus(b));
    }

    fn notify(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), 0.0));
    }

    fn indent_unit(&self) -> String {
        if self.settings.insert_spaces { " ".repeat(self.settings.tab_size) } else { "\t".into() }
    }

    /// Apply an edit to the active document and move its selection.
    fn apply_edit(&mut self, f: impl FnOnce(&str, (usize, usize)) -> Option<Edit>, ctx: &egui::Context) {
        let Some(i) = self.active() else { return };
        let view = self.view_id(self.layout.focused, i);
        let d = &mut self.docs[i];
        let sel = TextEditStateExt::selection(ctx, view);
        if let Some(e) = f(&d.text, sel) {
            d.text = e.text;
            d.jump = Some(e.sel);
        }
    }

    // -------------------------------------------------------------- commands

    fn run(&mut self, cmd: Cmd, ctx: &egui::Context) {
        let unit = self.indent_unit();
        match cmd {
            Cmd::NewFile => self.new_untitled(),
            Cmd::OpenFolder => {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.open_folder(dir);
                }
            }
            Cmd::OpenFile => {
                if let Some(files) = rfd::FileDialog::new().pick_files() {
                    for f in files {
                        self.open_file(&f);
                    }
                }
            }
            Cmd::Save => {
                if let Some(i) = self.active() {
                    if self.save(i, false) {
                        self.notify("Saved");
                    }
                }
            }
            Cmd::SaveAs => {
                if let Some(i) = self.active() {
                    self.save(i, true);
                }
            }
            Cmd::SaveAll => {
                for i in 0..self.docs.len() {
                    if self.docs[i].dirty() {
                        self.save(i, false);
                    }
                }
                self.notify("All files saved");
            }
            Cmd::CloseTab => {
                if let Some(i) = self.active() {
                    self.close_tab(self.layout.focused, i);
                }
            }
            Cmd::CloseAll => {
                for i in (0..self.docs.len()).rev() {
                    if !self.docs[i].dirty() {
                        self.close_doc(i, true);
                    }
                }
                if !self.docs.is_empty() {
                    self.notify("Files with unsaved changes were kept open");
                }
            }
            Cmd::Revert => {
                if let Some(i) = self.active() {
                    let d = &mut self.docs[i];
                    d.text = d.saved.clone();
                }
            }
            Cmd::QuickOpen => self.open_palette(PalMode::Files, ""),
            Cmd::Palette => self.open_palette(PalMode::Commands, ""),
            Cmd::GotoLine => self.open_palette(PalMode::GotoLine, ""),
            Cmd::PickTheme => self.open_palette(PalMode::Themes { original: self.settings.theme.clone() }, ""),
            Cmd::PickLanguage => self.open_palette(PalMode::Languages, ""),
            Cmd::TabSize => self.open_palette(PalMode::TabSize, ""),
            Cmd::ShowLanguages | Cmd::Shortcuts => self.open_palette(PalMode::Info { shortcuts: cmd == Cmd::Shortcuts }, ""),
            Cmd::Find => {
                let sel = self.selected_text(ctx);
                let fb = self.find.get_or_insert_with(FindBar::default);
                if let Some(s) = sel.filter(|s| !s.contains('\n') && !s.is_empty()) {
                    fb.query = s;
                }
                fb.focus = true;
            }
            Cmd::FindInFiles => {
                self.settings.show_sidebar = true;
                self.side = SideView::Search;
                if let Some(s) = self.selected_text(ctx).filter(|s| !s.contains('\n') && !s.is_empty()) {
                    self.search.query = s;
                    self.search.changed_at = Some(0.0);
                }
                self.search.focus = true;
            }
            Cmd::ShowExplorer => {
                self.settings.show_sidebar = true;
                self.side = SideView::Explorer;
            }
            Cmd::ToggleSidebar => self.settings.show_sidebar = !self.settings.show_sidebar,
            Cmd::NextTab | Cmd::PrevTab => {
                let g = self.layout.focused();
                if let Some(p) = g.active.and_then(|a| g.tabs.iter().position(|t| *t == a)) {
                    let n = g.tabs.len();
                    let next = g.tabs[if cmd == Cmd::NextTab { (p + 1) % n } else { (p + n - 1) % n }];
                    self.set_active(Some(next));
                }
            }
            Cmd::ZoomIn => self.settings.font_size = (self.settings.font_size + 1.0).min(40.0),
            Cmd::ZoomOut => self.settings.font_size = (self.settings.font_size - 1.0).max(8.0),
            Cmd::ZoomReset => self.settings.font_size = 14.0,
            Cmd::ToggleWrap => self.settings.word_wrap = !self.settings.word_wrap,
            Cmd::ToggleAutoSave => {
                self.settings.auto_save = !self.settings.auto_save;
                self.notify(if self.settings.auto_save { "Auto Save on" } else { "Auto Save off" });
            }
            Cmd::IndentWithTabs => {
                self.settings.insert_spaces = !self.settings.insert_spaces;
                self.notify(if self.settings.insert_spaces { "Indent using spaces" } else { "Indent using tabs" });
            }
            Cmd::ToggleComment => {
                let syntax = self.active().map(|i| self.docs[i].syntax.clone()).unwrap_or_default();
                let (line, block) = edit_ops::comment_tokens(&syntax);
                self.apply_edit(|t, s| Some(edit_ops::toggle_comment(t, s, line, block)), ctx);
            }
            Cmd::Indent => self.apply_edit(|t, s| Some(edit_ops::indent(t, if s.0 == s.1 { (s.0, s.0) } else { s }, &unit)).map(|mut e| {
                if s.0 == s.1 {
                    // Ctrl+] on a single line indents the whole line
                    let r = edit_ops::indent(t, (s.0, s.0 + 0), &unit);
                    let ls = t[..edit_ops::char_to_byte(t, s.0)].rfind('\n').map(|i| i + 1).unwrap_or(0);
                    let text = format!("{}{}{}", &t[..ls], unit, &t[ls..]);
                    let c = s.0 + unit.chars().count();
                    e = Edit { text, sel: (c, c) };
                    let _ = r;
                }
                e
            }), ctx),
            Cmd::Outdent => self.apply_edit(|t, s| Some(edit_ops::outdent(t, s, &unit)), ctx),
            Cmd::MoveLineUp => self.apply_edit(|t, s| edit_ops::move_lines(t, s, -1), ctx),
            Cmd::MoveLineDown => self.apply_edit(|t, s| edit_ops::move_lines(t, s, 1), ctx),
            Cmd::DuplicateLine => self.apply_edit(|t, s| Some(edit_ops::duplicate_lines(t, s)), ctx),
            Cmd::DeleteLine => self.apply_edit(|t, s| Some(edit_ops::delete_lines(t, s)), ctx),
            Cmd::RefreshExplorer => {
                if let Some(ws) = &mut self.ws {
                    ws.refresh();
                }
            }
            Cmd::NewFolder => {
                if let Some(dir) = self.target_dir() {
                    self.modal = Some(Modal::Input { title: "New folder name".into(), value: String::new(), kind: InputKind::NewFolder(dir), focus: true });
                }
            }
            Cmd::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Cmd::ToggleTerminal => {
                let cwd = self.terminal_cwd();
                self.term.toggle(cwd.as_deref(), ctx);
            }
            Cmd::NewTerminal => {
                let cwd = self.terminal_cwd();
                self.term.new_session(cwd.as_deref(), ctx);
            }
            Cmd::KillTerminal => self.term.kill_active(),
            Cmd::ClearTerminal => self.term.clear_active(),
            Cmd::ShowGit => {
                self.settings.show_sidebar = true;
                self.side = SideView::Git;
                self.git.last = 0.0;
            }
            Cmd::GitCommit => self.git_commit(),
            Cmd::GitStageAll => self.git_op("Stage all", &["add", "-A"]),
            Cmd::GitPull | Cmd::GitPush => {
                let push = cmd == Cmd::GitPush;
                match self.git.root.clone() {
                    None => self.notify("This folder isn't a Git repository"),
                    Some(_) if self.git.op.is_some() => self.notify("Git is busy, try again in a moment"),
                    Some(root) => {
                        self.git.error = None;
                        self.git.op = Some((if push { "Push" } else { "Pull" }.to_string(), git::sync_async(root, push)));
                    }
                }
            }
            Cmd::GitRefresh => self.refresh_git(),
            Cmd::SplitRight => self.split_focused(Edge::Right, ctx),
            Cmd::SplitDown => self.split_focused(Edge::Bottom, ctx),
            Cmd::JoinGroups => {
                // Tabs coming from other groups keep their cursor and scroll position.
                let keep = self.layout.focused;
                let mut moved = vec![];
                for g in self.layout.groups.iter().filter(|g| g.id != keep) {
                    for &t in &g.tabs {
                        if !self.layout.focused().tabs.contains(&t) && !moved.iter().any(|(_, x)| *x == t) {
                            moved.push((g.id, t));
                        }
                    }
                }
                for (g, t) in moved {
                    let (a, b) = (self.view_id(g, t), self.view_id(keep, t));
                    if let Some(st) = egui::text_edit::TextEditState::load(ctx, a) {
                        st.store(ctx, b);
                    }
                    if let Some(off) = ctx.data(|m| m.get_temp::<f32>(a.with("offset"))) {
                        ctx.data_mut(|m| m.insert_temp(b.with("init-offset"), off));
                    }
                }
                self.layout.join_all();
            }
            Cmd::FocusNextGroup => {
                let n = self.layout.neighbour(self.layout.focused, true);
                let p = self.layout.order().iter().position(|g| *g == n).unwrap_or(0);
                self.focus_group(p + 1, ctx);
            }
            Cmd::FocusGroup1 => self.focus_group(1, ctx),
            Cmd::FocusGroup2 => self.focus_group(2, ctx),
            Cmd::FocusGroup3 => self.focus_group(3, ctx),
            Cmd::MoveToNextGroup => self.move_to_group(true, ctx),
            Cmd::MoveToPrevGroup => self.move_to_group(false, ctx),
        }
    }

    /// Find the repository for the open folder (once per folder) and start a status refresh.
    pub fn refresh_git(&mut self) {
        let Some(ws) = &self.ws else { return };
        if self.git.checked_for.as_ref() != Some(&ws.root) {
            self.git.checked_for = Some(ws.root.clone());
            self.git.root = git::discover(&ws.root);
            self.git.status = None;
            for d in &mut self.docs {
                d.head = None;
            }
        }
        if let (Some(root), None) = (&self.git.root, &self.git.rx) {
            self.git.rx = Some(git::status_async(root.clone()));
        }
    }

    fn git_op(&mut self, name: &str, args: &[&str]) {
        let Some(root) = self.git.root.clone() else {
            self.notify("This folder isn't a Git repository");
            return;
        };
        if self.git.op.is_some() {
            self.notify("Git is busy, try again in a moment");
            return;
        }
        self.git.error = None;
        self.git.op = Some((name.to_string(), git::run_async(root, args.iter().map(|a| a.to_string()).collect())));
    }

    fn git_commit(&mut self) {
        let msg = self.git.message.trim().to_string();
        if msg.is_empty() {
            self.git.error = Some("Write a commit message first".into());
            self.settings.show_sidebar = true;
            self.side = SideView::Git;
            return;
        }
        // Save open files so the commit includes what's on screen.
        for i in 0..self.docs.len() {
            if self.docs[i].dirty() && self.docs[i].path.is_some() {
                self.save(i, false);
            }
        }
        let staged = self.git.status.as_ref().map(|s| s.changes.iter().any(|c| c.staged.is_some())).unwrap_or(false);
        let Some(root) = self.git.root.clone() else { return };
        if !staged {
            // Nothing staged: commit everything, like VS Code's "smart commit".
            if let Err(e) = git::git(&root, &["add", "-A"]) {
                self.git.error = Some(e);
                return;
            }
        }
        self.git_op("Commit", &["commit", "-q", "-m", &msg]);
    }

    fn poll_git(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        if let Some(rx) = &self.git.rx {
            if let Ok(r) = rx.try_recv() {
                self.git.rx = None;
                self.git.last = now;
                match r {
                    Ok(st) => self.git.status = Some(st),
                    Err(e) => self.git.error = Some(e),
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        if let Some((name, rx)) = &self.git.op {
            if let Ok(r) = rx.try_recv() {
                let name = name.clone();
                self.git.op = None;
                match r {
                    Ok(_) => {
                        if name == "Pull" {
                            // Bring open, unmodified files up to date with what was pulled.
                            for d in &mut self.docs {
                                if d.dirty() { continue; }
                                if let Some(t) = d.path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
                                    let t = t.replace("\r\n", "\n");
                                    if t != d.text { d.text = t.clone(); d.saved = t; }
                                }
                                d.head = None;
                            }
                            if let Some(ws) = &mut self.ws { ws.refresh(); }
                        }
                        if name == "Commit" {
                            self.git.message.clear();
                            for d in &mut self.docs {
                                d.head = None; // committed text changed
                            }
                        }
                        if name != "Stage" && name != "Unstage" && name != "Stage all" {
                            self.notify(format!("{name} done"));
                        }
                    }
                    Err(e) => self.git.error = Some(format!("{name} failed: {e}")),
                }
                self.git.last = 0.0;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        // Periodic refresh so changes made in a terminal show up too.
        if self.git.root.is_some() && self.git.rx.is_none() && now - self.git.last > 3.0 {
            self.git.last = now;
            self.refresh_git();
        }
        if self.git.root.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs(3));
        }
    }

    fn git_ui(&mut self, ui: &mut Ui, accent: Color32) {
        let Some(root) = self.git.root.clone() else {
            ui.add_space(10.0);
            ui.label("This folder isn't a Git repository yet.");
            ui.add_space(8.0);
            if ui.button("Initialize repository").clicked() {
                if let Some(ws) = &self.ws {
                    match git::git(&ws.root, &["init", "-q"]) {
                        Ok(_) => {
                            self.git.checked_for = None;
                            self.refresh_git();
                        }
                        Err(e) => self.git.error = Some(e),
                    }
                }
            }
            if let Some(e) = &self.git.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            return;
        };
        let st = self.git.status.clone();
        let busy = self.git.op.as_ref().map(|(n, _)| n.clone());
        // Branch + sync
        ui.horizontal(|ui| {
            icons::paint(ui.painter(), egui::Rect::from_center_size(ui.cursor().min + Vec2::new(8.0, 10.0), Vec2::splat(15.0)), Icon::Branch, accent);
            ui.add_space(20.0);
            let b = st.as_ref().map(|s| s.branch.clone()).unwrap_or_else(|| "…".into());
            ui.label(RichText::new(b).strong());
            if let Some(s) = &st {
                if s.ahead > 0 || s.behind > 0 {
                    ui.label(RichText::new(format!("↑{} ↓{}", s.ahead, s.behind)).small().weak());
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::small(ui, Icon::Refresh, "Refresh").clicked() {
                    self.pending_cmds.push(Cmd::GitRefresh);
                }
                if ui.small_button("Push").on_hover_text("git push").clicked() {
                    self.pending_cmds.push(Cmd::GitPush);
                }
                if ui.small_button("Pull").on_hover_text("git pull --ff-only").clicked() {
                    self.pending_cmds.push(Cmd::GitPull);
                }
            });
        });
        ui.add_space(6.0);
        // Commit box
        let te = ui.add(TextEdit::multiline(&mut self.git.message).hint_text("Message (Ctrl+Enter to commit)").desired_rows(2).desired_width(f32::INFINITY));
        if te.has_focus() && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)) {
            self.pending_cmds.push(Cmd::GitCommit);
        }
        let staged_n = st.as_ref().map(|s| s.changes.iter().filter(|c| c.staged.is_some()).count()).unwrap_or(0);
        let total = st.as_ref().map(|s| s.changes.len()).unwrap_or(0);
        let label = if let Some(b) = &busy { format!("{b}…") } else if staged_n > 0 { format!("Commit {staged_n} staged") } else if total > 0 { format!("Commit all {total} changes") } else { "Nothing to commit".into() };
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
        let enabled = busy.is_none() && total > 0;
        ui.painter().rect_filled(rect, 8.0, if enabled { if resp.hovered() { accent } else { accent.gamma_multiply(0.85) } } else { ui.visuals().faint_bg_color });
        let txt = if enabled { Color32::from_gray(18) } else { ui.visuals().text_color().gamma_multiply(0.5) };
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, FontId::proportional(13.0), txt);
        if enabled && resp.clicked() {
            self.pending_cmds.push(Cmd::GitCommit);
        }
        if let Some(e) = &self.git.error {
            ui.add_space(4.0);
            ui.colored_label(ui.visuals().error_fg_color, RichText::new(e).small());
        }
        ui.add_space(8.0);
        let Some(st) = st else {
            ui.weak("Reading status…");
            return;
        };
        if st.changes.is_empty() {
            ui.weak("No changes. Everything is committed.");
            return;
        }
        let mut action: Option<(&'static str, PathBuf)> = None;
        let mut open = None;
        ScrollArea::vertical().auto_shrink(false).id_salt("git-changes").show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for staged in [true, false] {
                let list: Vec<&git::Change> = st.changes.iter().filter(|c| if staged { c.staged.is_some() } else { c.unstaged.is_some() }).collect();
                if list.is_empty() {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} ({})", if staged { "Staged" } else { "Changes" }, list.len())).size(11.5).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if staged {
                            if ui.small_button("Unstage all").clicked() {
                                action = Some(("unstage-all", root.clone()));
                            }
                        } else if ui.small_button("Stage all").clicked() {
                            action = Some(("stage-all", root.clone()));
                        }
                    });
                });
                ui.add_space(2.0);
                for c in list {
                    let kind = if staged { c.staged.unwrap() } else { c.unstaged.unwrap() };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), Sense::click());
                    let vis = ui.visuals();
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 6.0, vis.widgets.hovered.weak_bg_fill);
                    }
                    let name = c.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let dir = c.rel.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
                    let col = kind_color(kind);
                    let mut job = LayoutJob::default();
                    job.append(&name, 0.0, TextFormat::simple(FontId::proportional(13.0), if kind == Kind::Deleted { vis.text_color().gamma_multiply(0.6) } else { vis.text_color() }));
                    job.append(&dir, 8.0, TextFormat::simple(FontId::proportional(11.5), vis.text_color().gamma_multiply(0.5)));
                    job.wrap.max_width = rect.width() - 80.0;
                    job.wrap.max_rows = 1;
                    let g = ui.painter().layout_job(job);
                    ui.painter().galley(rect.left_center() + Vec2::new(6.0, -g.size().y / 2.0), g, vis.text_color());
                    ui.painter().text(rect.right_center() - Vec2::new(8.0, 0.0), egui::Align2::RIGHT_CENTER, kind.letter(), FontId::monospace(12.0), col);
                    // Hover actions
                    if resp.hovered() || ui.rect_contains_pointer(rect) {
                        let b1 = egui::Rect::from_center_size(rect.right_center() - Vec2::new(30.0, 0.0), Vec2::splat(20.0));
                        let b2 = egui::Rect::from_center_size(rect.right_center() - Vec2::new(52.0, 0.0), Vec2::splat(20.0));
                        let r1 = ui.interact(b1, Id::new(("git-act", &c.rel, staged, 1)), Sense::click());
                        ui.painter().rect_filled(b1, 5.0, if r1.hovered() { accent.gamma_multiply(0.3) } else { vis.faint_bg_color });
                        ui.painter().text(b1.center(), egui::Align2::CENTER_CENTER, if staged { "−" } else { "+" }, FontId::proportional(15.0), vis.strong_text_color());
                        if r1.on_hover_text(if staged { "Unstage" } else { "Stage" }).clicked() {
                            action = Some((if staged { "unstage" } else { "stage" }, c.path.clone()));
                        } else if !staged {
                            let r2 = ui.interact(b2, Id::new(("git-act", &c.rel, staged, 2)), Sense::click());
                            ui.painter().rect_filled(b2, 5.0, if r2.hovered() { Color32::from_rgb(200, 80, 80).gamma_multiply(0.4) } else { vis.faint_bg_color });
                            ui.painter().text(b2.center(), egui::Align2::CENTER_CENTER, "↺", FontId::proportional(13.0), vis.strong_text_color());
                            if r2.on_hover_text("Discard changes").clicked() {
                                action = Some(("discard", c.path.clone()));
                            } else if resp.clicked() {
                                open = Some(c.path.clone());
                            }
                        } else if resp.clicked() {
                            open = Some(c.path.clone());
                        }
                    }
                }
                ui.add_space(8.0);
            }
        });
        if let Some(p) = open.filter(|p| p.is_file()) {
            self.open_file(&p);
        }
        if let Some((what, path)) = action {
            let rel = path.strip_prefix(&root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
            match what {
                "stage" => self.git_op("Stage", &["add", "--", &rel]),
                "unstage" => self.git_op("Unstage", &["restore", "--staged", "--", &rel]),
                "stage-all" => self.git_op("Stage all", &["add", "-A"]),
                "unstage-all" => self.git_op("Unstage", &["reset", "-q"]),
                "discard" => self.modal = Some(Modal::ConfirmDiscard(path)),
                _ => {}
            }
        }
    }

    /// New terminals start in the open folder, else the active file's folder, else the home folder.
    fn terminal_cwd(&self) -> Option<PathBuf> {
        self.ws.as_ref().map(|w| w.root.clone())
            .or_else(|| self.active().and_then(|i| self.docs[i].path.as_ref()?.parent().map(Path::to_path_buf)))
            .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from))
    }

    fn target_dir(&self) -> Option<PathBuf> {
        let ws = self.ws.as_ref()?;
        Some(match &self.selected {
            Some(p) if p.is_dir() => p.clone(),
            Some(p) => p.parent().map(Path::to_path_buf).unwrap_or_else(|| ws.root.clone()),
            None => ws.root.clone(),
        })
    }

    fn selected_text(&self, ctx: &egui::Context) -> Option<String> {
        let i = self.active()?;
        let d = &self.docs[i];
        let (a, b) = TextEditStateExt::selection(ctx, self.view_id(self.layout.focused, i));
        if a == b {
            return None;
        }
        let (a, b) = (a.min(b), a.max(b));
        Some(d.text.chars().skip(a).take(b - a).collect())
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.modal.is_some() {
            return;
        }
        let palette_open = self.palette.is_some();
        // While the terminal has the keyboard, keys belong to the shell: only the palette, the
        // terminal's own shortcuts and (on macOS) Cmd shortcuts still reach the editor.
        let in_term = self.term.open && self.term.focused;
        let mut fired = None;
        ctx.input_mut(|i| {
            for (cmd, _, shortcut) in COMMANDS {
                if let Some(s) = shortcut {
                    if palette_open && !matches!(cmd, Cmd::Palette | Cmd::QuickOpen) {
                        continue;
                    }
                    let term_cmd = matches!(cmd, Cmd::Palette | Cmd::QuickOpen | Cmd::ToggleTerminal | Cmd::NewTerminal);
                    if in_term && !term_cmd && !(cfg!(target_os = "macos") && s.modifiers.mac_cmd) {
                        continue;
                    }
                    if i.consume_shortcut(s) {
                        fired = Some(*cmd);
                        break;
                    }
                }
            }
            // Tab / Shift+Tab with a multi-line selection indent the block (handled before the TextEdit sees it).
        });
        if let Some(c) = fired {
            self.run(c, ctx);
        }
        // Chord-free extras: Ctrl+K Ctrl+T style chords are replaced by palette entries.
    }

    // -------------------------------------------------------------- palette

    fn open_palette(&mut self, mode: PalMode, query: &str) {
        self.palette = Some(Palette { mode, query: query.into(), sel: 0, items: vec![], last_query: None, focus: true });
    }

    fn palette_items(&mut self, ctx: &egui::Context) {
        let Some(p) = &mut self.palette else { return };
        // Typing ">" in quick open switches to commands, like VS Code; ":" goes to a line.
        if p.mode == PalMode::Files && p.query.starts_with('>') {
            p.mode = PalMode::Commands;
            p.query = p.query[1..].to_string();
            p.last_query = None;
        }
        if p.mode == PalMode::Files && p.query.starts_with(':') {
            p.mode = PalMode::GotoLine;
            p.query = p.query[1..].to_string();
            p.last_query = None;
        }
        if p.last_query.as_deref() == Some(&p.query) && p.mode != PalMode::GotoLine {
            return;
        }
        p.last_query = Some(p.query.clone());
        p.sel = 0;
        let q = p.query.trim().to_string();
        let mut items: Vec<(i32, PalItem)> = Vec::new();
        let item = |label: String, detail: String, hint: String, matches: Vec<usize>, action: PalAction| PalItem { label, detail, hint, matches, action };
        match &p.mode {
            PalMode::Files => {
                if let Some(ws) = &self.ws {
                    let recent: Vec<&PathBuf> = self.settings.recent.iter().filter(|r| r.starts_with(&ws.root) && r.is_file()).collect();
                    if q.is_empty() {
                        for r in &recent {
                            let name = r.file_name().unwrap().to_string_lossy().into_owned();
                            let rel = ws.rel(r.parent().unwrap_or(r));
                            items.push((0, item(name, rel, "recently opened".into(), vec![], PalAction::Open((*r).clone()))));
                        }
                    }
                    for f in &ws.files {
                        if q.is_empty() && recent.contains(&f) {
                            continue;
                        }
                        let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let rel = ws.rel(f);
                        let m = fuzzy(&q, &name).map(|(s, m)| (s + 50, m)).or_else(|| fuzzy(&q, &rel).map(|(s, _)| (s, vec![])));
                        if let Some((score, m)) = m {
                            let dir = ws.rel(f.parent().unwrap_or(f));
                            items.push((score, item(name, dir, String::new(), m, PalAction::Open(f.clone()))));
                        }
                        if q.is_empty() && items.len() > 400 {
                            break;
                        }
                    }
                }
            }
            PalMode::Commands => {
                for (cmd, label, shortcut) in COMMANDS {
                    if let Some((score, m)) = fuzzy(&q, label) {
                        let hint = shortcut.map(|s| ctx.format_shortcut(&s)).unwrap_or_default();
                        items.push((score, item(label.to_string(), String::new(), hint, m, PalAction::Run(*cmd))));
                    }
                }
            }
            PalMode::Themes { original } => {
                for name in &self.hl.theme_names {
                    if let Some((score, m)) = fuzzy(&q, name) {
                        let dark = is_dark(self.hl.theme(name));
                        let hint = if name == original { "current".into() } else { String::new() };
                        items.push((score, item(name.clone(), if dark { "dark" } else { "light" }.into(), hint, m, PalAction::Theme(name.clone()))));
                    }
                }
            }
            PalMode::Languages => {
                let cur = self.layout.focused().active.map(|i| self.docs[i].syntax.clone()).unwrap_or_default();
                for s in self.hl.languages() {
                    if let Some((score, m)) = fuzzy(&q, &s.name) {
                        let exts = s.file_extensions.iter().take(5).map(|e| e.as_str()).collect::<Vec<_>>().join(" ");
                        let hint = if s.name == cur { "current".into() } else { String::new() };
                        items.push((score, item(s.name.clone(), exts, hint, m, PalAction::Language(s.name.clone()))));
                    }
                }
            }
            PalMode::GotoLine => {
                if let Some(i) = self.layout.focused().active {
                    let total = self.docs[i].text.split('\n').count();
                    let mut parts = q.split([':', ',']).map(|s| s.trim().parse::<usize>().ok());
                    match (parts.next().flatten(), parts.next().flatten()) {
                        (Some(l), c) => items.push((0, item(format!("Go to line {}{}", l.min(total), c.map(|c| format!(", column {c}")).unwrap_or_default()), String::new(), String::new(), vec![], PalAction::Line(l.min(total).max(1), c.unwrap_or(1))))),
                        _ => items.push((0, item(format!("Current line: {}. Type a line number between 1 and {total}.", self.layout.focused().cursor.0), String::new(), String::new(), vec![], PalAction::None))),
                    }
                }
            }
            PalMode::TabSize => {
                for n in [2, 3, 4, 6, 8] {
                    let hint = if n == self.settings.tab_size { "current".into() } else { String::new() };
                    items.push((0, item(format!("{n}"), "spaces per indent".into(), hint, vec![], PalAction::TabSize(n))));
                }
            }
            PalMode::Info { shortcuts } => {
                if *shortcuts {
                    for (cmd, label, shortcut) in COMMANDS {
                        if let (Some(s), Some((score, m))) = (shortcut, fuzzy(&q, label)) {
                            items.push((score, item(label.to_string(), String::new(), ctx.format_shortcut(s), m, PalAction::Run(*cmd))));
                        }
                    }
                } else {
                    for s in self.hl.languages() {
                        if let Some((score, m)) = fuzzy(&q, &s.name) {
                            let exts = s.file_extensions.iter().take(8).map(|e| e.as_str()).collect::<Vec<_>>().join(" ");
                            items.push((score, item(s.name.clone(), exts, String::new(), m, PalAction::None)));
                        }
                    }
                }
            }
        }
        if !q.is_empty() {
            items.sort_by(|a, b| b.0.cmp(&a.0));
        }
        p.items = items.into_iter().take(500).map(|(_, i)| i).collect();
        // Keep the current theme/language highlighted when the picker opens.
        if q.is_empty() {
            if let Some(idx) = p.items.iter().position(|i| i.hint == "current") {
                p.sel = idx;
            }
        }
    }

    fn palette_ui(&mut self, ctx: &egui::Context) {
        self.palette_items(ctx);
        let Some(p) = &mut self.palette else { return };
        let (mut pick, mut close, mut preview) = (None, false, None);
        // Keyboard navigation before the text field sees the keys
        ctx.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) && !p.items.is_empty() {
                p.sel = (p.sel + 1) % p.items.len();
                preview = Some(p.sel);
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) && !p.items.is_empty() {
                p.sel = (p.sel + p.items.len() - 1) % p.items.len();
                preview = Some(p.sel);
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown) {
                p.sel = (p.sel + 12).min(p.items.len().saturating_sub(1));
                preview = Some(p.sel);
            }
            if i.consume_key(Modifiers::NONE, Key::PageUp) {
                p.sel = p.sel.saturating_sub(12);
                preview = Some(p.sel);
            }
            if i.consume_key(Modifiers::NONE, Key::Enter) {
                pick = Some(p.sel);
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                close = true;
            }
        });
        let screen = ctx.content_rect();
        let width = (screen.width() - 40.0).min(640.0);
        let placeholder = match p.mode {
            PalMode::Files => "Search files by name (type > for commands, : for a line)",
            PalMode::Commands => "Type the name of a command to run",
            PalMode::Themes { .. } => "Select Color Theme (Up/Down to preview)",
            PalMode::Languages => "Select Language Mode",
            PalMode::GotoLine => "Type a line number, optionally :column",
            PalMode::TabSize => "Select Tab Size",
            PalMode::Info { shortcuts: true } => "Keyboard shortcuts (type to filter)",
            PalMode::Info { shortcuts: false } => "Languages with syntax highlighting (type to filter)",
        };
        let mut clicked_outside = false;
        let resp = egui::Area::new(Id::new("palette"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(screen.center().x - width / 2.0, screen.top() + 44.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).inner_margin(6.0).show(ui, |ui| {
                    ui.set_width(width);
                    let prefix = match p.mode { PalMode::Commands => ">", PalMode::GotoLine => ":", _ => "" };
                    ui.horizontal(|ui| {
                        if !prefix.is_empty() {
                            ui.label(RichText::new(prefix).monospace().strong());
                        }
                        let te = ui.add(TextEdit::singleline(&mut p.query).hint_text(placeholder).desired_width(f32::INFINITY).id(Id::new("palette-input")));
                        if p.focus {
                            te.request_focus();
                            p.focus = false;
                        }
                        // Backspace on an empty command query goes back to file search
                        if p.query.is_empty() && p.mode == PalMode::Commands && ui.input(|i| i.key_pressed(Key::Backspace)) {
                            p.mode = PalMode::Files;
                            p.last_query = None;
                        }
                    });
                    ui.add_space(4.0);
                    let row_h = 24.0;
                    ScrollArea::vertical().max_height(420.0).min_scrolled_height((p.items.len() as f32 * row_h).min(420.0)).auto_shrink([false, true]).show_rows(ui, row_h, p.items.len(), |ui, range| {
                        for idx in range {
                            let it = &p.items[idx];
                            let selected = idx == p.sel;
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());
                            if selected {
                                ui.painter().rect_filled(rect, 3.0, ui.visuals().selection.bg_fill);
                                if preview.is_some() {
                                    ui.scroll_to_rect(rect, None);
                                }
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, 3.0, ui.visuals().widgets.hovered.weak_bg_fill);
                            }
                            let fg = if selected { ui.visuals().selection.stroke.color } else { ui.visuals().text_color() };
                            let accent = ui.visuals().hyperlink_color;
                            let mut job = LayoutJob::default();
                            let font = FontId::proportional(13.5);
                            for (ci, ch) in it.label.chars().enumerate() {
                                let mut f = TextFormat::simple(font.clone(), if it.matches.contains(&ci) && !selected { accent } else { fg });
                                if it.matches.contains(&ci) && selected {
                                    f.underline = egui::Stroke::new(1.0, fg);
                                }
                                job.append(&ch.to_string(), 0.0, f);
                            }
                            if !it.detail.is_empty() {
                                job.append(&it.detail, 10.0, TextFormat::simple(FontId::proportional(12.0), fg.gamma_multiply(0.6)));
                            }
                            let g = ui.painter().layout_job(job);
                            ui.painter().galley(rect.left_center() + Vec2::new(8.0, -g.size().y / 2.0), g, fg);
                            if !it.hint.is_empty() {
                                ui.painter().text(rect.right_center() - Vec2::new(8.0, 0.0), egui::Align2::RIGHT_CENTER, &it.hint, FontId::proportional(11.5), fg.gamma_multiply(0.7));
                            }
                            if resp.clicked() {
                                pick = Some(idx);
                            }
                            if resp.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) && matches!(p.mode, PalMode::Themes { .. }) {
                                p.sel = idx;
                                preview = Some(idx);
                            }
                        }
                    });
                    if p.items.is_empty() {
                        ui.weak("No matching results");
                    }
                });
            });
        if ctx.input(|i| i.pointer.any_pressed()) {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !resp.response.rect.contains(pos) {
                    clicked_outside = true;
                }
            }
        }
        // Live theme preview
        if let (Some(idx), PalMode::Themes { .. }) = (preview, &p.mode) {
            if let Some(PalAction::Theme(t)) = p.items.get(idx).map(|i| i.action.clone()) {
                self.settings.theme = t;
            }
        }
        let p = self.palette.as_ref().unwrap();
        if close || clicked_outside {
            if let PalMode::Themes { original } = &p.mode {
                self.settings.theme = original.clone();
            }
            self.palette = None;
            return;
        }
        if let Some(idx) = pick {
            let action = p.items.get(idx).map(|i| i.action.clone());
            let mode = p.mode.clone();
            self.palette = None;
            match action {
                Some(PalAction::Open(path)) => {
                    self.open_file(&path);
                }
                Some(PalAction::Run(c)) => self.run(c, ctx),
                Some(PalAction::Theme(t)) => self.settings.theme = t,
                Some(PalAction::Language(l)) => {
                    if let Some(i) = self.active() {
                        self.docs[i].syntax = l;
                    }
                }
                Some(PalAction::Line(l, c)) => {
                    if let Some(i) = self.active() {
                        let d = &mut self.docs[i];
                        let start = edit_ops::line_start_char(&d.text, l);
                        let line_len = d.text.split('\n').nth(l - 1).map(|s| s.chars().count()).unwrap_or(0);
                        let ci = start + (c - 1).min(line_len);
                        d.jump = Some((ci, ci));
                    }
                }
                Some(PalAction::TabSize(n)) => self.settings.tab_size = n,
                Some(PalAction::None) | None => {
                    if mode == PalMode::GotoLine {
                        self.palette = None;
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------- explorer

    fn explorer_ui(&mut self, ui: &mut Ui) {
        let Some(ws) = &mut self.ws else {
            ui.add_space(12.0);
            ui.vertical_centered(|ui| {
                ui.label("No folder open");
                if ui.button("Open Folder…").clicked() {
                    self.pending_cmds.push(Cmd::OpenFolder);
                }
            });
            return;
        };
        let root = ws.root.clone();
        ui.horizontal(|ui| {
            ui.label(RichText::new(ws.name()).size(12.0).weak());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::small(ui, Icon::Refresh, "Refresh").clicked() {
                    self.pending_cmds.push(Cmd::RefreshExplorer);
                }
                if icons::small(ui, Icon::NewFolder, "New Folder").clicked() {
                    self.pending_cmds.push(Cmd::NewFolder);
                }
                if icons::small(ui, Icon::NewFile, "New File").clicked() {
                    let dir = match &self.selected { Some(p) if p.is_dir() => p.clone(), Some(p) => p.parent().unwrap_or(&root).to_path_buf(), None => root.clone() };
                    self.modal = Some(Modal::Input { title: "New file name".into(), value: String::new(), kind: InputKind::NewFile(dir), focus: true });
                }
            });
        });
        let dirty: Vec<PathBuf> = self.docs.iter().filter(|d| d.dirty()).filter_map(|d| d.path.clone()).collect();
        let git_marks = self.git.status.as_ref().map(|s| s.by_path.clone()).unwrap_or_default();
        let active_path = self.layout.focused().active.and_then(|i| self.docs[i].path.clone());
        let mut open = None;
        let mut toggle = None;
        let mut modal = None;
        ScrollArea::both().auto_shrink(false).id_salt("tree").show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut stack = vec![(root.clone(), 0usize)];
            let mut rows = Vec::new();
            // Depth-first walk of expanded folders
            fn walk(ws: &mut Workspace, dir: &Path, depth: usize, rows: &mut Vec<(workspace::Entry, usize)>) {
                for e in ws.children(dir) {
                    let open = e.is_dir && ws.expanded.contains(&e.path);
                    let p = e.path.clone();
                    rows.push((e, depth));
                    if open {
                        walk(ws, &p, depth + 1, rows);
                    }
                }
            }
            stack.clear();
            walk(ws, &root, 0, &mut rows);
            if rows.is_empty() {
                ui.weak("This folder is empty.");
            }
            for (e, depth) in rows {
                let selected = self.selected.as_ref() == Some(&e.path) || (self.selected.is_none() && active_path.as_ref() == Some(&e.path));
                let row_h = 22.0;
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width().max(200.0), row_h), Sense::click());
                let vis = ui.visuals();
                if selected {
                    ui.painter().rect_filled(rect, 0.0, vis.selection.bg_fill.gamma_multiply(0.7));
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 0.0, vis.widgets.hovered.weak_bg_fill);
                }
                let x = rect.left() + 8.0 + depth as f32 * 12.0;
                for d in 0..depth {
                    let gx = rect.left() + 14.0 + d as f32 * 12.0;
                    ui.painter().vline(gx, rect.y_range(), egui::Stroke::new(1.0, vis.widgets.noninteractive.bg_stroke.color.gamma_multiply(0.6)));
                }
                let fg = vis.text_color();
                let is_open = e.is_dir && ws.expanded.contains(&e.path);
                if e.is_dir {
                    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(x + 5.0, rect.center().y), Vec2::splat(13.0)), if is_open { Icon::ChevronDown } else { Icon::ChevronRight }, fg.gamma_multiply(0.8));
                } else {
                    let (label, color) = file_badge(&e.name);
                    let badge = egui::Rect::from_center_size(egui::pos2(x + 6.0, rect.center().y), Vec2::new(16.0, 14.0));
                    ui.painter().rect_filled(badge, 3.0, color);
                    ui.painter().text(badge.center(), egui::Align2::CENTER_CENTER, label, FontId::proportional(7.5), Color32::WHITE);
                }
                let is_dirty = dirty.contains(&e.path);
                let name = if is_dirty { format!("{} ●", e.name) } else { e.name.clone() };
                let gk = git_marks.get(&e.path).copied();
                let color = match gk { Some(k) => kind_color(k), None if e.name.starts_with('.') => fg.gamma_multiply(0.65), None => fg };
                ui.painter().text(egui::pos2(x + 18.0, rect.center().y), egui::Align2::LEFT_CENTER, name, FontId::proportional(13.0), color);
                if let Some(k) = gk {
                    if e.is_dir {
                        ui.painter().circle_filled(egui::pos2(rect.right() - 12.0, rect.center().y), 3.0, kind_color(k).gamma_multiply(0.8));
                    } else {
                        ui.painter().text(egui::pos2(rect.right() - 8.0, rect.center().y), egui::Align2::RIGHT_CENTER, k.letter(), FontId::monospace(11.5), kind_color(k));
                    }
                }
                if resp.clicked() {
                    self.selected = Some(e.path.clone());
                    if e.is_dir { toggle = Some(e.path.clone()) } else { open = Some(e.path.clone()) }
                }
                let path = e.path.clone();
                let is_dir = e.is_dir;
                resp.context_menu(|ui| {
                    let dir = if is_dir { path.clone() } else { path.parent().unwrap_or(&root).to_path_buf() };
                    if ui.button("New File…").clicked() {
                        modal = Some(Modal::Input { title: "New file name".into(), value: String::new(), kind: InputKind::NewFile(dir.clone()), focus: true });
                    }
                    if ui.button("New Folder…").clicked() {
                        modal = Some(Modal::Input { title: "New folder name".into(), value: String::new(), kind: InputKind::NewFolder(dir), focus: true });
                    }
                    ui.separator();
                    if ui.button("Rename…").clicked() {
                        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        modal = Some(Modal::Input { title: "Rename to".into(), value: name, kind: InputKind::Rename(path.clone()), focus: true });
                    }
                    if ui.button("Delete").clicked() {
                        modal = Some(Modal::ConfirmDelete(path.clone()));
                    }
                    ui.separator();
                    if ui.button("Copy Path").clicked() {
                        ui.ctx().copy_text(path.display().to_string());
                    }
                });
            }
        });
        if let Some(t) = toggle {
            if !ws.expanded.remove(&t) {
                ws.expanded.insert(t);
            }
        }
        if let Some(m) = modal {
            self.modal = Some(m);
        }
        if let Some(p) = open {
            self.open_file(&p);
        }
    }

    // -------------------------------------------------------------- search panel

    fn search_ui(&mut self, ui: &mut Ui) {
        let s = &mut self.search;
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let r = ui.add(TextEdit::singleline(&mut s.query).hint_text("Search").desired_width((ui.available_width() - 104.0).max(60.0)));
            if s.focus {
                r.request_focus();
                s.focus = false;
            }
            changed |= r.changed();
            changed |= ui.toggle_value(&mut s.case, "Aa").on_hover_text("Match Case").changed();
            changed |= ui.toggle_value(&mut s.word, "ab").on_hover_text("Match Whole Word").changed();
            changed |= ui.toggle_value(&mut s.regex, ".*").on_hover_text("Use Regular Expression").changed();
        });
        let mut replace_all = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.add(TextEdit::singleline(&mut s.replace).hint_text("Replace").desired_width((ui.available_width() - 104.0).max(60.0)));
            replace_all = ui.add_enabled(!s.results.is_empty(), egui::Button::new("Replace all").min_size(Vec2::new(96.0, 0.0))).clicked();
        });
        changed |= ui.add(TextEdit::singleline(&mut s.include).hint_text("files to include, e.g. *.rs, src/").desired_width(f32::INFINITY)).changed();
        let now = ui.input(|i| i.time);
        if changed {
            s.changed_at = Some(now);
        }
        // Debounced search start
        if let Some(t) = s.changed_at {
            if now - t > 0.25 {
                s.changed_at = None;
                s.results.clear();
                s.error = None;
                s.job = None;
                if !s.query.is_empty() {
                    if let Some(ws) = &self.ws {
                        let open: HashMap<PathBuf, String> = self.docs.iter().filter_map(|d| d.path.clone().map(|p| (p, d.text.clone()))).collect();
                        let o = SearchOptions { query: s.query.clone(), case_sensitive: s.case, whole_word: s.word, regex: s.regex, include: s.include.clone() };
                        match workspace::start_search(ws.root.clone(), &o, open) {
                            Ok(j) => s.job = Some(j),
                            Err(e) => s.error = Some(e),
                        }
                    }
                }
            } else {
                ui.ctx().request_repaint();
            }
        }
        if let Some(j) = &s.job {
            while let Ok(r) = j.rx.try_recv() {
                s.results.push(r);
            }
            if j.done.load(Ordering::Relaxed) {
                while let Ok(r) = j.rx.try_recv() {
                    s.results.push(r);
                }
                s.job = None;
            } else {
                ui.ctx().request_repaint();
            }
        }
        let total: usize = s.results.iter().map(|r| r.hits.len()).sum();
        ui.add_space(2.0);
        if let Some(e) = &s.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        } else if !s.query.is_empty() {
            let searching = if s.job.is_some() { " (searching…)" } else { "" };
            ui.weak(if total == 0 && s.job.is_none() { "No results found.".to_string() } else { format!("{total} results in {} files{searching}", s.results.len()) });
        }
        if replace_all && total > 0 {
            self.replace_all();
            return;
        }
        let mut jump = None;
        let root = self.ws.as_ref().map(|w| w.root.clone()).unwrap_or_default();
        let s = &mut self.search;
        ScrollArea::vertical().auto_shrink(false).id_salt("results").show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for fh in &s.results {
                let collapsed = s.collapsed.contains(&fh.path);
                let name = fh.path.file_name().unwrap_or_default().to_string_lossy();
                let rel = fh.path.parent().and_then(|p| p.strip_prefix(&root).ok()).map(|p| p.display().to_string()).unwrap_or_default();
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::click());
                if resp.hovered() {
                    ui.painter().rect_filled(rect, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
                }
                let fg = ui.visuals().text_color();
                let mut job = LayoutJob::default();
                icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 9.0, rect.center().y), Vec2::splat(12.0)), if collapsed { Icon::ChevronRight } else { Icon::ChevronDown }, fg.gamma_multiply(0.8));
                job.append(&name, 0.0, TextFormat::simple(FontId::proportional(13.0), fg));
                job.append(&rel, 8.0, TextFormat::simple(FontId::proportional(11.5), fg.gamma_multiply(0.55)));
                job.append(&format!("  {}", fh.hits.len()), 0.0, TextFormat::simple(FontId::proportional(11.5), fg.gamma_multiply(0.8)));
                let g = ui.painter().layout_job(job);
                ui.painter().galley(rect.left_center() + Vec2::new(20.0, -g.size().y / 2.0), g, fg);
                if resp.clicked() {
                    if collapsed { s.collapsed.remove(&fh.path); } else { s.collapsed.insert(fh.path.clone()); }
                }
                if collapsed {
                    continue;
                }
                for h in fh.hits.iter().take(300) {
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
                    }
                    let mut job = LayoutJob::default();
                    let f = FontId::proportional(12.5);
                    let pre = h.text[..h.match_start].trim_start();
                    job.append(pre, 0.0, TextFormat::simple(f.clone(), fg.gamma_multiply(0.85)));
                    let mut m = TextFormat::simple(f.clone(), fg);
                    m.background = Color32::from_rgba_unmultiplied(234, 92, 0, 90);
                    job.append(&h.text[h.match_start..h.match_end], 0.0, m);
                    if !s.replace.is_empty() {
                        let mut r = TextFormat::simple(f.clone(), fg);
                        r.background = Color32::from_rgba_unmultiplied(63, 185, 80, 70);
                        job.append(&s.replace, 0.0, r);
                    }
                    job.append(&h.text[h.match_end..], 0.0, TextFormat::simple(f, fg.gamma_multiply(0.85)));
                    job.wrap.max_width = rect.width() - 30.0;
                    job.wrap.max_rows = 1;
                    let g = ui.painter().layout_job(job);
                    ui.painter().with_clip_rect(rect).galley(rect.left_center() + Vec2::new(26.0, -g.size().y / 2.0), g, fg);
                    if resp.on_hover_text(format!("{}:{}", fh.path.display(), h.line)).clicked() {
                        jump = Some((fh.path.clone(), h.line, h.col_char, h.text[h.match_start..h.match_end].chars().count()));
                    }
                }
                if fh.hits.len() > 300 {
                    ui.weak(format!("      …and {} more", fh.hits.len() - 300));
                }
            }
        });
        if let Some((path, line, col, len)) = jump {
            if let Some(i) = self.open_file(&path) {
                let d = &mut self.docs[i];
                let start = edit_ops::line_start_char(&d.text, line) + col;
                d.jump = Some((start, start + len));
            }
        }
    }

    fn replace_all(&mut self) {
        let s = &self.search;
        let o = SearchOptions { query: s.query.clone(), case_sensitive: s.case, whole_word: s.word, regex: s.regex, include: s.include.clone() };
        let Ok(re) = workspace::build_regex(&o) else { return };
        let rep = s.replace.clone();
        let paths: Vec<PathBuf> = s.results.iter().map(|r| r.path.clone()).collect();
        let mut n = 0;
        for p in paths {
            if let Some(d) = self.docs.iter_mut().find(|d| d.path.as_ref() == Some(&p)) {
                n += re.find_iter(&d.text).count();
                d.text = re.replace_all(&d.text, rep.as_str()).into_owned();
                let i = self.docs.iter().position(|d| d.path.as_ref() == Some(&p)).unwrap();
                self.save(i, false);
            } else if let Ok(t) = std::fs::read_to_string(&p) {
                n += re.find_iter(&t).count();
                let _ = std::fs::write(&p, re.replace_all(&t, rep.as_str()).as_ref());
            }
        }
        self.notify(format!("Replaced {n} occurrences"));
        self.search.changed_at = Some(0.0);
    }

    // -------------------------------------------------------------- editor

    /// The pill tabs of one group. Tabs can be reordered and dragged to other
    /// groups (or to the edge of a pane to split it). Returns each tab's rect.
    fn tabs_ui(&mut self, ui: &mut Ui, gid: GroupId, accent: Color32, actions: &mut Vec<GroupAction>) -> Vec<(usize, egui::Rect)> {
        let Some(g) = self.layout.group(gid) else { return vec![] };
        let (tabs, group_active, focused) = (g.tabs.clone(), g.active, self.layout.focused == gid);
        let multi = self.layout.groups.len() > 1;
        let dragging = egui::DragAndDrop::payload::<TabDrag>(ui.ctx());
        let mut rects = vec![];
        ScrollArea::horizontal().id_salt(("tabs", gid)).auto_shrink([false, true]).scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for &i in &tabs {
                    let d = &self.docs[i];
                    let active = group_active == Some(i);
                    // The active tab of a group that doesn't have focus is drawn quieter.
                    let strong = active && (focused || !multi);
                    let being_dragged = dragging.as_ref().map(|p| p.from == gid && p.doc == i).unwrap_or(false);
                    let vis = ui.visuals().clone();
                    let mut fg = if active { vis.strong_text_color() } else { vis.text_color().gamma_multiply(0.62) };
                    if being_dragged {
                        fg = fg.gamma_multiply(0.4);
                    }
                    let font = FontId::proportional(13.0);
                    let title_w = ui.painter().layout_no_wrap(d.title.clone(), font.clone(), fg).size().x;
                    let w = title_w + 54.0;
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::click_and_drag());
                    rects.push((i, rect));
                    let lang = lang_color(&d.title, accent);
                    if active {
                        ui.painter().rect_filled(rect, 9.0, lang.gamma_multiply(if strong { 0.16 } else { 0.07 }));
                        ui.painter().rect_stroke(rect, 9.0, egui::Stroke::new(1.0, lang.gamma_multiply(if strong { 0.45 } else { 0.2 })), egui::StrokeKind::Inside);
                    } else if resp.hovered() && dragging.is_none() {
                        ui.painter().rect_filled(rect, 9.0, vis.widgets.hovered.weak_bg_fill);
                    }
                    ui.painter().circle_filled(egui::pos2(rect.left() + 14.0, rect.center().y), 4.0, if strong { lang } else { lang.gamma_multiply(0.55) });
                    ui.painter().text(egui::pos2(rect.left() + 26.0, rect.center().y), egui::Align2::LEFT_CENTER, &d.title, font.clone(), fg);
                    let xr = egui::Rect::from_center_size(egui::pos2(rect.right() - 14.0, rect.center().y), Vec2::splat(18.0));
                    let hovering_x = dragging.is_none() && ui.rect_contains_pointer(xr);
                    if hovering_x {
                        ui.painter().rect_filled(xr, 5.0, vis.widgets.hovered.weak_bg_fill);
                    }
                    if d.dirty() && !hovering_x {
                        ui.painter().circle_stroke(xr.center(), 3.5, egui::Stroke::new(1.5, lang));
                    } else if active || resp.hovered() || hovering_x {
                        ui.painter().text(xr.center(), egui::Align2::CENTER_CENTER, "×", FontId::proportional(15.0), fg);
                    }
                    if resp.clicked() {
                        actions.push(if hovering_x { GroupAction::Close(gid, i) } else { GroupAction::Activate(gid, i) });
                    }
                    if resp.middle_clicked() {
                        actions.push(GroupAction::Close(gid, i));
                    }
                    if resp.drag_started() {
                        egui::DragAndDrop::set_payload(ui.ctx(), TabDrag { from: gid, doc: i });
                    }
                    if being_dragged {
                        // A ghost of the tab follows the pointer.
                        if let Some(p) = ui.ctx().pointer_interact_pos() {
                            let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::new("tab-ghost")));
                            let ghost = egui::Rect::from_min_size(p + Vec2::new(10.0, 6.0), rect.size());
                            painter.rect_filled(ghost, 9.0, ui.visuals().window_fill.lerp_to_gamma(lang, 0.18));
                            painter.rect_stroke(ghost, 9.0, egui::Stroke::new(1.0, lang.gamma_multiply(0.6)), egui::StrokeKind::Inside);
                            painter.circle_filled(egui::pos2(ghost.left() + 14.0, ghost.center().y), 4.0, lang);
                            painter.text(egui::pos2(ghost.left() + 26.0, ghost.center().y), egui::Align2::LEFT_CENTER, &d.title, font, ui.visuals().strong_text_color());
                        }
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                    let path = d.path.clone();
                    let resp = if dragging.is_none() { resp.on_hover_text(path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| d.title.clone())) } else { resp };
                    resp.context_menu(|ui| {
                        if ui.button("Close").clicked() {
                            actions.push(GroupAction::Close(gid, i));
                        }
                        if tabs.len() > 1 && ui.button("Close Others").clicked() {
                            for &t in tabs.iter().filter(|t| **t != i) {
                                actions.push(GroupAction::Close(gid, t));
                            }
                        }
                        ui.separator();
                        if ui.button("Split Right").clicked() {
                            actions.push(GroupAction::SplitWith(gid, i, Edge::Right));
                        }
                        if ui.button("Split Down").clicked() {
                            actions.push(GroupAction::SplitWith(gid, i, Edge::Bottom));
                        }
                        if multi && ui.button("Move to Next Group").clicked() {
                            let to = self.layout.neighbour(gid, true);
                            actions.push(GroupAction::Move { from: gid, doc: i, to, index: None });
                        }
                        if let Some(p) = &path {
                            ui.separator();
                            if ui.button("Copy Path").clicked() {
                                ui.ctx().copy_text(p.display().to_string());
                            }
                        }
                    });
                }
            });
        });
        rects
    }

    /// One editor group: a floating card with its own tabs, editor and status chips.
    /// While a tab is dragged, the card shows where it would land.
    fn group_ui(&mut self, ui: &mut Ui, gid: GroupId, accent: Color32, actions: &mut Vec<GroupAction>) {
        let multi = self.layout.groups.len() > 1;
        let focused = self.layout.focused == gid;
        let editor_bg = ui.visuals().extreme_bg_color;
        let outline = if multi && focused { accent.gamma_multiply(0.35) } else { Color32::TRANSPARENT };
        let card = ui.max_rect();
        let mut tab_bar = None;
        let mut tab_rects = vec![];
        let mut body = card;
        egui::Frame::new().fill(editor_bg).corner_radius(14.0).stroke(egui::Stroke::new(1.0, outline)).inner_margin(egui::Margin { left: 0, right: 0, top: 8, bottom: 6 }).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let has_tabs = self.layout.group(gid).map(|g| !g.tabs.is_empty()).unwrap_or(false);
            if has_tabs {
                let r = ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let w = (ui.available_width() - 64.0).max(40.0);
                    tab_rects = ui.allocate_ui(Vec2::new(w, 30.0), |ui| self.tabs_ui(ui, gid, accent, actions)).inner;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(6.0);
                        ui.spacing_mut().item_spacing.x = 0.0;
                        if icons::small(ui, Icon::SplitDown, "Split Down").clicked() {
                            actions.push(GroupAction::Split(gid, Edge::Bottom));
                        }
                        let kb = COMMANDS.iter().find(|c| c.0 == Cmd::SplitRight).and_then(|c| c.2).map(|s| ui.ctx().format_shortcut(&s)).unwrap_or_default();
                        if icons::small(ui, Icon::SplitRight, &format!("Split Right ({kb})")).clicked() {
                            actions.push(GroupAction::Split(gid, Edge::Right));
                        }
                    });
                });
                tab_bar = Some(r.response.rect);
                ui.add_space(4.0);
            }
            if focused && self.find.is_some() {
                self.find_bar_ui(ui);
            }
            let footer_h = 28.0;
            let has_doc = self.layout.group(gid).and_then(|g| g.active).is_some();
            let avail = ui.available_size();
            body = egui::Rect::from_min_size(ui.cursor().min, Vec2::new(avail.x, (avail.y - footer_h).max(50.0)));
            ui.allocate_ui(Vec2::new(avail.x, (avail.y - footer_h).max(50.0)), |ui| {
                ui.set_min_size(ui.available_size());
                self.editor_ui(ui, gid, accent);
            });
            if has_doc {
                ui.allocate_ui(Vec2::new(avail.x, footer_h), |ui| self.status_ui(ui, gid, accent));
            }
        });
        // Clicking anywhere in a pane focuses it.
        if !focused && ui.input(|i| i.pointer.any_pressed()) && ui.rect_contains_pointer(card) {
            actions.push(GroupAction::Focus(gid));
        }

        // ---- Dropping a dragged tab
        let Some(drag) = egui::DragAndDrop::payload::<TabDrag>(ui.ctx()) else { return };
        let Some(pos) = ui.ctx().pointer_hover_pos() else { return };
        if !card.contains(pos) {
            return;
        }
        let released = ui.input(|i| i.pointer.any_released());
        let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new(("drop", gid))));
        let fill = accent.gamma_multiply(0.14);
        let stroke = egui::Stroke::new(1.5, accent.gamma_multiply(0.7));
        let source_tabs = self.layout.group(drag.from).map(|g| g.tabs.len()).unwrap_or(0);
        let over_tabs = tab_bar.map(|r| r.expand2(Vec2::new(0.0, 4.0)).contains(pos)).unwrap_or(false);
        let target = if over_tabs {
            // Insert between tabs: a bar shows the spot.
            let index = tab_rects.iter().filter(|(_, r)| r.center().x < pos.x).count();
            let x = match (tab_rects.get(index.wrapping_sub(1)), tab_rects.get(index)) {
                (_, Some((_, r))) => r.left() - 2.0,
                (Some((_, r)), None) => r.right() + 2.0,
                (None, None) => tab_bar.map(|r| r.left() + 8.0).unwrap_or(pos.x),
            };
            let y = tab_rects.first().map(|(_, r)| r.y_range()).unwrap_or(tab_bar.unwrap().y_range());
            painter.rect_filled(egui::Rect::from_x_y_ranges(x - 1.5..=x + 1.5, y), 1.5, accent);
            Some(GroupAction::Move { from: drag.from, doc: drag.doc, to: gid, index: Some(index) })
        } else if body.contains(pos) {
            // Middle of the pane: move into this group. Near an edge: split.
            let rel = (pos - body.min) / body.size();
            let edge_zone = 0.28;
            let edge = [
                (rel.x, Edge::Left),
                (1.0 - rel.x, Edge::Right),
                (rel.y, Edge::Top),
                (1.0 - rel.y, Edge::Bottom),
            ]
            .into_iter()
            .filter(|(d, _)| *d < edge_zone)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, e)| e);
            // A pane's only tab can't be split off from itself, and dropping it back is a no-op.
            let pointless = drag.from == gid && (edge.is_none() || source_tabs <= 1);
            if pointless {
                None
            } else {
                let preview = match edge {
                    None => body,
                    Some(Edge::Left) => egui::Rect::from_min_max(body.min, egui::pos2(body.center().x, body.bottom())),
                    Some(Edge::Right) => egui::Rect::from_min_max(egui::pos2(body.center().x, body.top()), body.max),
                    Some(Edge::Top) => egui::Rect::from_min_max(body.min, egui::pos2(body.right(), body.center().y)),
                    Some(Edge::Bottom) => egui::Rect::from_min_max(egui::pos2(body.left(), body.center().y), body.max),
                };
                let preview = preview.shrink(6.0);
                painter.rect_filled(preview, 12.0, fill);
                painter.rect_stroke(preview, 12.0, stroke, egui::StrokeKind::Inside);
                let label = match edge {
                    None => "Move here",
                    Some(Edge::Left) => "Split left",
                    Some(Edge::Right) => "Split right",
                    Some(Edge::Top) => "Split up",
                    Some(Edge::Bottom) => "Split down",
                };
                let font = FontId::proportional(12.5);
                let galley = painter.layout_no_wrap(label.into(), font, ui.visuals().strong_text_color());
                let chip = egui::Rect::from_center_size(preview.center(), galley.size() + Vec2::new(24.0, 12.0));
                painter.rect_filled(chip, chip.height() / 2.0, ui.visuals().window_fill);
                painter.rect_stroke(chip, chip.height() / 2.0, stroke, egui::StrokeKind::Inside);
                painter.galley(chip.center() - galley.size() / 2.0, galley, Color32::WHITE);
                Some(match edge {
                    None => GroupAction::Move { from: drag.from, doc: drag.doc, to: gid, index: None },
                    Some(e) => GroupAction::MoveSplit { from: drag.from, doc: drag.doc, target: gid, edge: e },
                })
            }
        } else {
            None
        };
        if released {
            egui::DragAndDrop::clear_payload(ui.ctx());
            if let Some(a) = target {
                actions.push(a);
            }
        }
    }

    /// Apply what the groups asked for this frame (after drawing, so indices stay valid while drawing).
    fn apply_group_actions(&mut self, actions: Vec<GroupAction>, ctx: &egui::Context) {
        for a in actions {
            match a {
                GroupAction::Focus(g) => {
                    if self.layout.group(g).is_some() {
                        self.layout.focused = g;
                    }
                }
                GroupAction::Activate(g, i) => {
                    self.layout.focused = g;
                    self.layout.show(g, i);
                    self.selected = self.docs[i].path.clone();
                    ctx.memory_mut(|m| m.request_focus(self.view_id(g, i)));
                }
                GroupAction::Close(g, i) => {
                    if i < self.docs.len() && self.layout.group(g).map(|x| x.tabs.contains(&i)).unwrap_or(false) {
                        self.close_tab(g, i);
                        // Only the first unsaved close can ask; the rest wait for the next click.
                        if self.modal.is_some() {
                            break;
                        }
                    }
                }
                GroupAction::Split(g, edge) => {
                    self.layout.focused = g;
                    self.split_focused(edge, ctx);
                }
                GroupAction::SplitWith(g, i, edge) => {
                    self.layout.focused = g;
                    self.layout.show(g, i);
                    self.split_focused(edge, ctx);
                }
                GroupAction::Move { from, doc, to, index } => {
                    // Copy the view before the move: the source group may close.
                    let keep_view = !self.layout.group(to).map(|g| g.tabs.contains(&doc)).unwrap_or(false);
                    if keep_view {
                        self.copy_view(from, to, doc, ctx);
                    }
                    self.layout.move_tab(from, doc, to, index);
                    ctx.memory_mut(|m| m.request_focus(self.view_id(to, doc)));
                }
                GroupAction::MoveSplit { from, doc, target, edge } => {
                    let new = self.layout.split(target, edge);
                    self.copy_view(from, new, doc, ctx);
                    self.layout.move_tab(from, doc, new, None);
                }
            }
        }
    }

    /// Move the active tab to the next or previous group, splitting if there is none.
    fn move_to_group(&mut self, forward: bool, ctx: &egui::Context) {
        let Some(doc) = self.active() else { return };
        let from = self.layout.focused;
        if self.layout.groups.len() == 1 {
            if self.layout.focused().tabs.len() <= 1 {
                return;
            }
            let new = self.layout.split(from, if forward { Edge::Right } else { Edge::Left });
            self.copy_view(from, new, doc, ctx);
            self.layout.move_tab(from, doc, new, None);
            return;
        }
        let to = self.layout.neighbour(from, forward);
        if !self.layout.group(to).map(|g| g.tabs.contains(&doc)).unwrap_or(false) {
            self.copy_view(from, to, doc, ctx);
        }
        self.layout.move_tab(from, doc, to, None);
        ctx.memory_mut(|m| m.request_focus(self.view_id(to, doc)));
    }

    /// Focus group `n` (1-based, reading order). Asking for the next one past the end splits.
    fn focus_group(&mut self, n: usize, ctx: &egui::Context) {
        let order = self.layout.order();
        if let Some(&g) = order.get(n - 1) {
            self.layout.focused = g;
            if let Some(i) = self.layout.focused().active {
                ctx.memory_mut(|m| m.request_focus(self.view_id(g, i)));
            }
        } else if n == order.len() + 1 && self.active().is_some() {
            self.layout.focused = *order.last().unwrap();
            self.split_focused(Edge::Right, ctx);
        }
    }

    fn find_bar_ui(&mut self, ui: &mut Ui) {
        let Some(i) = self.active() else { return };
        let view = self.view_id(self.layout.focused, i);
        let Some(fb) = &mut self.find else { return };
        let d = &mut self.docs[i];
        let mut close = false;
        let (mut next, mut prev) = (false, false);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let r = ui.add(TextEdit::singleline(&mut fb.query).hint_text("Find").desired_width(240.0).id(Id::new("findbar")));
            if fb.focus {
                r.request_focus();
                fb.focus = false;
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                if ui.input(|i| i.modifiers.shift) { prev = true } else { next = true }
                r.request_focus();
            }
            ui.toggle_value(&mut fb.case, "Aa").on_hover_text("Match Case");
            let count = if fb.query.is_empty() {
                0
            } else if fb.case {
                d.text.matches(&fb.query).count()
            } else {
                d.text.to_lowercase().matches(&fb.query.to_lowercase()).count()
            };
            ui.weak(if fb.query.is_empty() { String::new() } else if count == 0 { "No results".into() } else { format!("{count} matches") });
            prev |= ui.small_button("↑").on_hover_text("Previous (Shift+Enter)").clicked();
            next |= ui.small_button("↓").on_hover_text("Next (Enter)").clicked();
            close = ui.small_button("×").clicked() || ui.input(|i| i.key_pressed(Key::Escape));
        });
        if (next || prev) && !fb.query.is_empty() {
            let (hay, needle) = if fb.case { (d.text.clone(), fb.query.clone()) } else { (d.text.to_lowercase(), fb.query.to_lowercase()) };
            let sel = TextEditStateExt::selection(ui.ctx(), view);
            let cur = edit_ops::char_to_byte(&d.text, if next { sel.0.max(sel.1) } else { sel.0.min(sel.1) });
            let found = if next {
                hay[cur.min(hay.len())..].find(&needle).map(|x| x + cur).or_else(|| hay.find(&needle))
            } else {
                hay[..cur.min(hay.len())].rfind(&needle).or_else(|| hay.rfind(&needle))
            };
            if let Some(b) = found {
                let a = edit_ops::byte_to_char(&d.text, b);
                d.jump = Some((a, a + needle.chars().count()));
            }
        }
        if close {
            self.find = None;
        }
    }

    fn editor_ui(&mut self, ui: &mut Ui, gid: GroupId, accent: Color32) {
        let Some(i) = self.layout.group(gid).and_then(|g| g.active) else {
            if self.layout.groups.len() == 1 {
                self.welcome_ui(ui);
            }
            return;
        };
        let is_focused = self.layout.focused == gid;
        let view = self.view_id(gid, i);
        let cursor_line = self.layout.group(gid).map(|g| g.cursor.0).unwrap_or(1);
        let theme = self.hl.theme(&self.settings.theme);
        let line_hl = accent.gamma_multiply(0.07);
        let gutter_fg = theme.settings.gutter_foreground.map(to_color).unwrap_or(ui.visuals().text_color().gamma_multiply(0.45));
        let fg = theme.settings.foreground.map(to_color).unwrap_or(ui.visuals().text_color());
        let unit = self.indent_unit();
        let settings = self.settings.clone();
        let git_root = self.git.root.clone();
        let hl = &self.hl;
        let d = &mut self.docs[i];
        let font = FontId::monospace(settings.font_size);
        let row_h = ui.fonts_mut(|f| f.row_height(&font));
        let line_count = d.text.split('\n').count();

        // Apply a pending selection (go to line, search result, edit command)
        let mut scroll_to = None;
        // Only the focused pane follows jumps; other views of the same file keep their place.
        if let Some((a, b)) = if is_focused { d.jump.take() } else { None } {
            let mut st = egui::text_edit::TextEditState::load(ui.ctx(), view).unwrap_or_default();
            st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
            st.store(ui.ctx(), view);
            ui.memory_mut(|m| m.request_focus(view));
            scroll_to = Some(edit_ops::line_col(&d.text, b.max(a)).0);
        }

        // Tab / Shift+Tab: indent with spaces, block indent for multi-line selections.
        let focused = ui.memory(|m| m.has_focus(view));
        let mut take_focus = false;
        if focused && self.palette.is_none() {
            let (tab, shift_tab) = ui.input_mut(|inp| (inp.consume_key(Modifiers::NONE, Key::Tab), inp.consume_key(Modifiers::SHIFT, Key::Tab)));
            if tab || shift_tab {
                let sel = TextEditStateExt::selection(ui.ctx(), view);
                let e = if tab { edit_ops::indent(&d.text, sel, &unit) } else { edit_ops::outdent(&d.text, sel, &unit) };
                d.text = e.text;
                let mut st = egui::text_edit::TextEditState::load(ui.ctx(), view).unwrap_or_default();
                st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(e.sel.0), CCursor::new(e.sel.1))));
                st.store(ui.ctx(), view);
            }
        }

        // Git change markers against the last commit
        if let (Some(root), Some(path)) = (&git_root, &d.path) {
            if d.head.is_none() {
                d.head = Some(git::head_text(root, path));
            }
        }
        let marks: Vec<Option<LineMark>> = match &d.head {
            Some(Some(head)) if d.text.len() < 2_000_000 => {
                let h = { use std::hash::{Hash, Hasher}; let mut s = std::collections::hash_map::DefaultHasher::new(); d.text.hash(&mut s); s.finish() };
                if d.marks.0 != h {
                    d.marks = (h, git::line_marks(head, &d.text));
                }
                d.marks.1.clone()
            }
            // Tracked repo but file not in HEAD: everything is new
            Some(None) if git_root.is_some() && d.path.is_some() => vec![Some(LineMark::Added); line_count],
            _ => vec![],
        };
        let prev_len = d.text.len();
        let mut scroll = ScrollArea::both().id_salt(view.with("scroll")).auto_shrink(false);
        if let Some(line) = scroll_to {
            let visible = ui.available_height();
            let cur = ui.ctx().data(|m| m.get_temp::<f32>(view.with("offset"))).unwrap_or(0.0);
            let y = (line as f32 - 1.0) * row_h;
            if y < cur || y > cur + visible - row_h * 3.0 {
                scroll = scroll.vertical_scroll_offset((y - visible / 3.0).max(0.0));
            }
        }
        // A new split starts scrolled where the pane it came from was.
        if let Some(y) = ui.ctx().data_mut(|m| m.remove_temp::<f32>(view.with("init-offset"))) {
            scroll = scroll.vertical_scroll_offset(y);
        }
        let out = scroll.show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                // Gutter with line numbers
                let digits = line_count.to_string().len().max(3);
                let char_w = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
                let gutter_w = digits as f32 * char_w + 28.0;
                let (gutter_rect, _) = ui.allocate_exact_size(Vec2::new(gutter_w, line_count as f32 * row_h + 4.0), Sense::hover());
                let clip = ui.clip_rect();
                let first = (((clip.top() - gutter_rect.top()) / row_h).floor().max(0.0)) as usize;
                let last = (((clip.bottom() - gutter_rect.top()) / row_h).ceil() as usize + 1).min(line_count);
                let text_left = gutter_rect.right();
                // Current line highlight across the editor width
                if !settings.word_wrap {
                    let y = gutter_rect.top() + 2.0 + (cursor_line as f32 - 1.0) * row_h;
                    let r = egui::Rect::from_min_size(egui::pos2(clip.left(), y), Vec2::new(clip.width() + 10_000.0, row_h));
                    ui.painter().rect_filled(r, 0.0, line_hl);
                    ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(gutter_rect.left() + 6.0, y + 3.0), Vec2::new(3.0, row_h - 6.0)), 1.5, accent);
                }
                if !settings.word_wrap {
                    for ln in first..last {
                        let y = gutter_rect.top() + 2.0 + ln as f32 * row_h;
                        let color = if ln + 1 == cursor_line { accent } else { gutter_fg.gamma_multiply(0.8) };
                        ui.painter().text(egui::pos2(gutter_rect.right() - 16.0, y), egui::Align2::RIGHT_TOP, (ln + 1).to_string(), font.clone(), color);
                        if let Some(Some(m)) = marks.get(ln) {
                            let x = gutter_rect.right() - 7.0;
                            match m {
                                LineMark::Added => { ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(x, y), Vec2::new(3.0, row_h)), 1.0, kind_color(Kind::Added)); }
                                LineMark::Modified => { ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(x, y), Vec2::new(3.0, row_h)), 1.0, kind_color(Kind::Modified)); }
                                LineMark::DeletedAbove => {
                                    let c = kind_color(Kind::Deleted);
                                    ui.painter().add(egui::Shape::convex_polygon(vec![egui::pos2(x - 1.0, y - 4.0), egui::pos2(x + 5.0, y), egui::pos2(x - 1.0, y + 4.0)], c, egui::Stroke::NONE));
                                }
                            }
                        }
                    }
                }
                let _ = text_left;
                let syntax = d.syntax.clone();
                let theme_name = settings.theme.clone();
                let wrap = settings.word_wrap;
                let cache = &mut d.hl;
                let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
                    let job = hl.layout(cache, &syntax, &theme_name, buf.as_str(), font.clone(), if wrap { wrap_width } else { f32::INFINITY });
                    ui.fonts_mut(|f| f.layout_job(job))
                };
                TextEdit::multiline(&mut d.text)
                    .id(view)
                    .code_editor()
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::symmetric(0, 2))
                    .desired_width(if wrap { ui.available_width() } else { f32::INFINITY })
                    .desired_rows(1)
                    .lock_focus(true)
                    .layouter(&mut layouter)
                    .show(ui)
            })
            .inner
        });
        ui.ctx().data_mut(|m| m.insert_temp(view.with("offset"), out.state.clamped_offset().y));
        let te = out.inner;
        if te.response.changed() {
            d.last_edit = ui.input(|i| i.time);
            // Auto-indent after Enter
            if let Some(r) = te.cursor_range {
                let c = r.primary.index.0;
                if d.text.len() == prev_len + 1 {
                    if let Some(e) = edit_ops::auto_indent(&d.text, c, &unit) {
                        d.text = e.text;
                        let mut st = te.state.clone();
                        st.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(e.sel.0))));
                        st.store(ui.ctx(), view);
                    }
                }
            }
        }
        let cursor = te.cursor_range.map(|r| edit_ops::line_col(&d.text, r.primary.index.0));
        if is_focused && !ui.memory(|m| m.focused().is_some()) && self.palette.is_none() && self.modal.is_none() && self.find.is_none() {
            ui.memory_mut(|m| m.request_focus(view));
        }
        if !is_focused && te.response.has_focus() {
            take_focus = true;
        }
        if let Some(g) = self.layout.group_mut(gid) {
            if let Some(c) = cursor {
                g.cursor = c;
            }
        }
        if take_focus {
            self.layout.focused = gid;
        }
        // Auto save one second after the last keystroke
        if settings.auto_save && d.dirty() && d.path.is_some() {
            let now = ui.input(|i| i.time);
            if now - d.last_edit > 1.0 {
                self.save(i, false);
            } else {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
            }
        }
    }

    fn welcome_ui(&mut self, ui: &mut Ui) {
        let accent = ui.visuals().hyperlink_color;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() / 2.0 - 190.0).max(20.0));
            let (r, _) = ui.allocate_exact_size(Vec2::new(120.0, 72.0), Sense::hover());
            paint_logo(ui.painter(), r.center(), 30.0, accent);
            ui.add_space(8.0);
            ui.label(RichText::new("polyglot").size(40.0).family(egui::FontFamily::Name("bold".into())));
            ui.label(RichText::new(format!("Speak any of {} languages. Start anywhere.", self.hl.languages().len())).weak());
            ui.add_space(26.0);
            let rows = [
                ("Find a file", Cmd::QuickOpen),
                ("Run a command", Cmd::Palette),
                ("Search everywhere", Cmd::FindInFiles),
                ("Open a folder", Cmd::OpenFolder),
                ("New scratch file", Cmd::NewFile),
                ("Change the colors", Cmd::PickTheme),
            ];
            for (label, cmd) in rows {
                let s = COMMANDS.iter().find(|c| c.0 == cmd).and_then(|c| c.2).map(|s| ui.ctx().format_shortcut(&s)).unwrap_or_default();
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(300.0, 34.0), Sense::click());
                let vis = ui.visuals();
                let bg = if resp.hovered() { accent.gamma_multiply(0.16) } else { vis.faint_bg_color };
                ui.painter().rect_filled(rect, 10.0, bg);
                ui.painter().text(rect.left_center() + Vec2::new(14.0, 0.0), egui::Align2::LEFT_CENTER, label, FontId::proportional(13.5), vis.text_color());
                ui.painter().text(rect.right_center() - Vec2::new(14.0, 0.0), egui::Align2::RIGHT_CENTER, s, FontId::monospace(12.0), vis.text_color().gamma_multiply(0.55));
                if resp.clicked() {
                    self.pending_cmds.push(cmd);
                }
                ui.add_space(6.0);
            }
        });
    }

    fn status_ui(&mut self, ui: &mut Ui, gid: GroupId, accent: Color32) {
        let (active, cursor) = self.layout.group(gid).map(|g| (g.active, g.cursor)).unwrap_or((None, (1, 1)));
        let is_focused = self.layout.focused == gid;
        let chip = |ui: &mut Ui, text: String, color: Option<Color32>, tip: &str| -> bool {
            let font = FontId::proportional(11.5);
            let fg = ui.visuals().text_color().gamma_multiply(0.8);
            let w = ui.painter().layout_no_wrap(text.clone(), font.clone(), fg).size().x + if color.is_some() { 30.0 } else { 18.0 };
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), Sense::click());
            let bg = if resp.hovered() { ui.visuals().widgets.hovered.weak_bg_fill } else { ui.visuals().faint_bg_color };
            ui.painter().rect_filled(rect, 11.0, bg);
            let mut x = rect.left() + 9.0;
            if let Some(c) = color {
                ui.painter().circle_filled(egui::pos2(x + 4.0, rect.center().y), 4.0, c);
                x += 12.0;
            }
            ui.painter().text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, text, font, fg);
            resp.on_hover_text(tip).clicked()
        };
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if let (Some(i), Some(ws)) = (active, &self.ws) {
                if let Some(p) = &self.docs[i].path {
                    ui.add_space(6.0);
                    ui.label(RichText::new(ws.rel(p).replace('/', "  /  ")).size(11.5).weak());
                }
            }
            if self.ws.as_ref().map(|w| w.indexing()).unwrap_or(false) {
                ui.label(RichText::new("indexing…").size(11.0).weak());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(4.0);
                if let Some(i) = active {
                    let d = &self.docs[i];
                    let (syntax, crlf, cur) = (d.syntax.clone(), d.line_ending_crlf, cursor);
                    // Status chips act on the focused pane, so clicking one focuses this pane first.
                    let accent = if is_focused { accent } else { lang_color(&d.title, accent).gamma_multiply(0.6) };
                    if chip(ui, syntax, Some(accent), "Language mode") {
                        self.layout.focused = gid;
                        self.pending_cmds.push(Cmd::PickLanguage);
                    }
                    let ind = if self.settings.insert_spaces { format!("{} spaces", self.settings.tab_size) } else { format!("tabs {}", self.settings.tab_size) };
                    if chip(ui, ind, None, "Indentation") {
                        self.layout.focused = gid;
                        self.pending_cmds.push(Cmd::TabSize);
                    }
                    chip(ui, if crlf { "CRLF".into() } else { "LF".into() }, None, "Line endings");
                    if chip(ui, format!("{}:{}", cur.0, cur.1), None, "Go to line") {
                        self.layout.focused = gid;
                        self.pending_cmds.push(Cmd::GotoLine);
                    }
                }
            });
        });
    }

    fn modal_ui(&mut self, ctx: &egui::Context) {
        let Some(m) = &mut self.modal else { return };
        let mut done: Option<bool> = None; // Some(true) = confirm, Some(false) = cancel
        let mut discard = false;
        let resp = egui::Modal::new(Id::new("modal")).show(ctx, |ui| {
            ui.set_width(380.0);
            match m {
                Modal::Input { title, value, focus, .. } => {
                    ui.label(title.as_str());
                    let r = ui.add(TextEdit::singleline(value).desired_width(f32::INFINITY));
                    if *focus {
                        r.request_focus();
                        *focus = false;
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        done = Some(true);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() { done = Some(true) }
                        if ui.button("Cancel").clicked() { done = Some(false) }
                    });
                }
                Modal::ConfirmDelete(p) => {
                    ui.label(format!("Delete \"{}\"{}? This cannot be undone.", p.file_name().unwrap_or_default().to_string_lossy(), if p.is_dir() { " and everything in it" } else { "" }));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Delete").clicked() { done = Some(true) }
                        if ui.button("Cancel").clicked() { done = Some(false) }
                    });
                }
                Modal::ConfirmDiscard(p) => {
                    ui.label(format!("Discard your changes to \"{}\"? This can't be undone.", p.file_name().unwrap_or_default().to_string_lossy()));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Discard").clicked() { done = Some(true) }
                        if ui.button("Cancel").clicked() { done = Some(false) }
                    });
                }
                Modal::UnsavedClose(i) => {
                    let name = self.docs.get(*i).map(|d| d.title.clone()).unwrap_or_default();
                    ui.label(format!("Do you want to save the changes you made to {name}?"));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Save").clicked() { done = Some(true) }
                        if ui.button("Don't Save").clicked() { discard = true; done = Some(true) }
                        if ui.button("Cancel").clicked() { done = Some(false) }
                    });
                }
                Modal::UnsavedQuit => {
                    let n = self.docs.iter().filter(|d| d.dirty()).count();
                    ui.label(format!("{n} file(s) have unsaved changes. Save before quitting?"));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Save All").clicked() { done = Some(true) }
                        if ui.button("Don't Save").clicked() { discard = true; done = Some(true) }
                        if ui.button("Cancel").clicked() { done = Some(false) }
                    });
                }
                Modal::Message(msg) => {
                    ui.label(msg.as_str());
                    if ui.button("OK").clicked() { done = Some(false) }
                }
            }
        });
        if resp.should_close() && done.is_none() {
            done = Some(false);
        }
        let Some(ok) = done else { return };
        let m = self.modal.take().unwrap();
        if !ok {
            return;
        }
        match m {
            Modal::Input { value, kind, .. } => {
                let value = value.trim().to_string();
                if value.is_empty() {
                    return;
                }
                let res = match &kind {
                    InputKind::NewFile(dir) => {
                        let p = dir.join(&value);
                        if p.exists() { Err(std::io::Error::other("A file with that name already exists")) } else {
                            p.parent().map(std::fs::create_dir_all).transpose().and_then(|_| std::fs::write(&p, "")).map(|_| Some(p))
                        }
                    }
                    InputKind::NewFolder(dir) => std::fs::create_dir_all(dir.join(&value)).map(|_| None),
                    InputKind::Rename(p) => {
                        let to = p.with_file_name(&value);
                        if to.exists() { Err(std::io::Error::other("That name is already taken")) } else {
                            std::fs::rename(p, &to).map(|_| {
                                for d in &mut self.docs {
                                    if let Some(dp) = &d.path {
                                        if let Ok(rest) = dp.strip_prefix(p) {
                                            let np = if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) };
                                            d.title = np.file_name().unwrap_or_default().to_string_lossy().into_owned();
                                            d.path = Some(np);
                                        }
                                    }
                                }
                                None
                            })
                        }
                    }
                };
                match res {
                    Ok(new_file) => {
                        if let Some(ws) = &mut self.ws {
                            if let InputKind::NewFile(d) | InputKind::NewFolder(d) = &kind {
                                ws.expanded.insert(d.clone());
                            }
                            ws.refresh();
                        }
                        if let Some(p) = new_file {
                            self.open_file(&p);
                        }
                    }
                    Err(e) => self.modal = Some(Modal::Message(e.to_string())),
                }
            }
            Modal::ConfirmDelete(p) => {
                let r = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
                match r {
                    Ok(()) => {
                        let idxs: Vec<usize> = self.docs.iter().enumerate().filter(|(_, d)| d.path.as_ref().map(|dp| dp.starts_with(&p)).unwrap_or(false)).map(|(i, _)| i).collect();
                        for i in idxs.into_iter().rev() {
                            self.close_doc(i, true);
                        }
                        if let Some(ws) = &mut self.ws {
                            ws.refresh();
                        }
                    }
                    Err(e) => self.modal = Some(Modal::Message(format!("Could not delete: {e}"))),
                }
            }
            Modal::ConfirmDiscard(p) => {
                if let Some(root) = self.git.root.clone() {
                    let rel = p.strip_prefix(&root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
                    let untracked = self.git.status.as_ref().and_then(|s| s.changes.iter().find(|c| c.path == p)).map(|c| c.unstaged == Some(Kind::Untracked)).unwrap_or(false);
                    let r = if untracked { std::fs::remove_file(&p).map(|_| String::new()).map_err(|e| e.to_string()) } else { git::git(&root, &["checkout", "--", &rel]) };
                    match r {
                        Ok(_) => {
                            // Reload the open buffer from disk
                            if let Some(i) = self.docs.iter().position(|d| d.path.as_ref() == Some(&p)) {
                                if untracked {
                                    self.close_doc(i, true);
                                } else if let Ok(t) = std::fs::read_to_string(&p) {
                                    self.docs[i].text = t.clone();
                                    self.docs[i].saved = t;
                                }
                            }
                            if let Some(ws) = &mut self.ws {
                                ws.refresh();
                            }
                            self.git.last = 0.0;
                        }
                        Err(e) => self.git.error = Some(e),
                    }
                }
            }
            Modal::UnsavedClose(i) => {
                if discard || self.save(i, false) {
                    self.close_doc(i, true);
                }
            }
            Modal::UnsavedQuit => {
                if !discard {
                    for i in 0..self.docs.len() {
                        if self.docs[i].dirty() && !self.save(i, false) {
                            return;
                        }
                    }
                }
                self.allow_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Modal::Message(_) => {}
        }
    }

    /// The window's accent follows the language of the active file, easing between colors.
    fn accent_color(&mut self, ctx: &egui::Context) -> Color32 {
        let theme = self.hl.theme(&self.settings.theme);
        let fallback = theme.settings.caret.map(to_color).filter(|c| egui::ecolor::Hsva::from(*c).s > 0.25).unwrap_or(Color32::from_rgb(122, 162, 247));
        let target = self.active().map(|i| lang_color(&self.docs[i].title, fallback)).unwrap_or(fallback);
        let t = 0.35;
        let r = ctx.animate_value_with_time(Id::new("acc-r"), target.r() as f32, t);
        let g = ctx.animate_value_with_time(Id::new("acc-g"), target.g() as f32, t);
        let b = ctx.animate_value_with_time(Id::new("acc-b"), target.b() as f32, t);
        let accent = Color32::from_rgb(r as u8, g as u8, b as u8);
        if accent != self.last_accent {
            self.last_accent = accent;
            let mut style = (*ctx.global_style()).clone();
            style.visuals.selection.bg_fill = accent.gamma_multiply(0.38);
            style.visuals.selection.stroke.color = style.visuals.strong_text_color();
            style.visuals.text_cursor.stroke = egui::Stroke::new(2.0, accent);
            style.visuals.hyperlink_color = accent;
            style.visuals.widgets.active.bg_fill = accent.gamma_multiply(0.5);
            ctx.set_global_style(style);
        }
        accent
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.theme_applied == self.settings.theme {
            return;
        }
        self.theme_applied = self.settings.theme.clone();
        self.last_accent = Color32::TRANSPARENT;
        let t = self.hl.theme(&self.settings.theme);
        let dark = is_dark(t);
        let bg = t.settings.background.map(to_color).unwrap_or(if dark { Color32::from_gray(30) } else { Color32::WHITE });
        let fg = t.settings.foreground.map(to_color).unwrap_or(if dark { Color32::from_gray(210) } else { Color32::from_gray(40) });
        let sel = t.settings.selection.map(to_color).unwrap_or(Color32::from_rgba_unmultiplied(38, 79, 120, 200));
        let accent = t.settings.caret.map(to_color).unwrap_or(fg);
        let shade = |c: Color32, amt: f32| {
            let f = |x: u8| if dark { (x as f32 * (1.0 - amt)) as u8 } else { (x as f32 + (255.0 - x as f32) * -amt * 0.0 - x as f32 * amt * 0.6) as u8 };
            Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
        };
        let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
        v.extreme_bg_color = bg;
        v.panel_fill = shade(bg, 0.30);
        v.window_fill = shade(bg, 0.12);
        v.faint_bg_color = if dark { bg.lerp_to_gamma(fg, 0.06) } else { bg.lerp_to_gamma(Color32::BLACK, 0.04) };
        v.window_corner_radius = egui::CornerRadius::same(12);
        v.menu_corner_radius = egui::CornerRadius::same(10);
        v.widgets.inactive.corner_radius = egui::CornerRadius::same(7);
        v.widgets.hovered.corner_radius = egui::CornerRadius::same(7);
        v.widgets.active.corner_radius = egui::CornerRadius::same(7);
        v.override_text_color = Some(fg);
        v.selection.bg_fill = Color32::from_rgb(sel.r(), sel.g(), sel.b());
        v.selection.stroke.color = if dark { Color32::WHITE } else { Color32::BLACK };
        v.text_cursor.stroke = egui::Stroke::new(2.0, accent);
        v.hyperlink_color = accent;
        v.widgets.noninteractive.bg_stroke.color = fg.gamma_multiply(0.12);
        v.widgets.noninteractive.bg_fill = v.panel_fill;
        v.widgets.inactive.weak_bg_fill = shade(bg, -0.0).gamma_multiply(1.0);
        v.widgets.hovered.weak_bg_fill = fg.gamma_multiply(0.08);
        v.window_stroke.color = fg.gamma_multiply(0.18);
        let mut style = (*ctx.global_style()).clone();
        style.visuals = v;
        ctx.set_global_style(style);
    }
}

fn kind_color(k: Kind) -> Color32 {
    match k {
        Kind::Added | Kind::Untracked => Color32::from_rgb(115, 201, 145),
        Kind::Modified | Kind::Renamed => Color32::from_rgb(226, 192, 112),
        Kind::Deleted => Color32::from_rgb(232, 110, 110),
        Kind::Conflict => Color32::from_rgb(235, 120, 200),
    }
}

/// The logo: three overlapping speech bubbles ("many tongues"), tinted around the accent hue.
fn paint_logo(p: &egui::Painter, c: egui::Pos2, r: f32, accent: Color32) {
    let base = egui::ecolor::Hsva::from(accent);
    for (k, (dx, dy)) in [(-0.55f32, 0.25f32), (0.55, 0.25), (0.0, -0.45)].iter().enumerate() {
        let h = (base.h + k as f32 * 0.09).fract();
        let col: Color32 = egui::ecolor::Hsva::new(h, base.s.max(0.45), base.v.max(0.7), 0.85).into();
        p.circle_filled(c + Vec2::new(dx * r, dy * r), r * 0.72, col);
    }
}

/// Accent for a file: its language color, adjusted so it reads on the current background.
fn lang_color(name: &str, fallback: Color32) -> Color32 {
    let (_, c) = file_badge(name);
    let mut hsva = egui::ecolor::Hsva::from(c);
    if hsva.s < 0.25 {
        return fallback;
    }
    hsva.s = hsva.s.clamp(0.45, 0.85);
    hsva.v = hsva.v.clamp(0.72, 0.95);
    hsva.into()
}

/// Small colored badge for a file, using the extension and a hue derived from it.
fn file_badge(name: &str) -> (String, Color32) {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_else(|| name.chars().take(2).collect::<String>().to_lowercase());
    let known: &[(&str, (u8, u8, u8))] = &[
        ("rs", (222, 165, 132)), ("py", (53, 114, 165)), ("js", (241, 224, 90)), ("ts", (49, 120, 198)), ("tsx", (49, 120, 198)),
        ("jsx", (241, 224, 90)), ("go", (0, 173, 216)), ("java", (176, 114, 25)), ("c", (85, 85, 85)), ("h", (85, 85, 85)),
        ("cpp", (243, 75, 125)), ("cs", (23, 134, 0)), ("rb", (112, 21, 22)), ("php", (79, 93, 149)), ("swift", (240, 81, 56)),
        ("kt", (169, 123, 255)), ("md", (8, 63, 161)), ("json", (41, 41, 41)), ("html", (227, 76, 38)), ("css", (86, 61, 124)),
        ("scss", (198, 83, 140)), ("toml", (156, 66, 33)), ("yml", (203, 23, 30)), ("yaml", (203, 23, 30)), ("sh", (137, 224, 81)),
        ("lua", (0, 0, 128)), ("hs", (94, 80, 134)), ("ex", (110, 74, 126)), ("zig", (236, 145, 92)), ("sql", (227, 140, 0)),
        ("vue", (65, 184, 131)), ("svelte", (255, 62, 0)), ("dart", (0, 180, 171)), ("scala", (194, 45, 64)), ("clj", (219, 88, 85)),
    ];
    let color = known.iter().find(|(e, _)| *e == ext).map(|(_, (r, g, b))| Color32::from_rgb(*r, *g, *b)).unwrap_or_else(|| {
        let h = ext.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let hue = (h % 360) as f32 / 360.0;
        egui::ecolor::Hsva::new(hue, 0.45, 0.55, 1.0).into()
    });
    (ext.chars().take(3).collect::<String>().to_uppercase(), color)
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("inter".into(), std::sync::Arc::new(egui::FontData::from_static(include_bytes!("../assets/fonts/Inter-Regular.ttf"))));
    fonts.font_data.insert("inter-semibold".into(), std::sync::Arc::new(egui::FontData::from_static(include_bytes!("../assets/fonts/Inter-SemiBold.ttf"))));
    fonts.font_data.insert("jetbrains".into(), std::sync::Arc::new(egui::FontData::from_static(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"))));
    fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "inter".into());
    fonts.families.entry(egui::FontFamily::Monospace).or_default().insert(0, "jetbrains".into());
    let mut bold = vec!["inter-semibold".to_string()];
    bold.extend(fonts.families[&egui::FontFamily::Proportional].iter().cloned());
    fonts.families.insert(egui::FontFamily::Name("bold".into()), bold);
    ctx.set_fonts(fonts);
}

fn is_dark(t: &syntect::highlighting::Theme) -> bool {
    t.settings.background.map(|c| (0.299 * c.r as f32 + 0.587 * c.g as f32 + 0.114 * c.b as f32) < 128.0).unwrap_or(true)
}

/// Read the selection of a TextEdit from egui memory.
struct TextEditStateExt;
impl TextEditStateExt {
    fn selection(ctx: &egui::Context, id: Id) -> (usize, usize) {
        egui::text_edit::TextEditState::load(ctx, id)
            .and_then(|s| s.cursor.char_range())
            .map(|r| (r.secondary.index.0.min(r.primary.index.0), r.secondary.index.0.max(r.primary.index.0)))
            .unwrap_or((0, 0))
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_theme(&ctx);
        if let Some(ws) = &mut self.ws {
            if ws.poll() {
                ctx.request_repaint();
            } else if ws.indexing() {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        // Quit with unsaved changes
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_quit && self.docs.iter().any(|d| d.dirty()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.modal = Some(Modal::UnsavedQuit);
        }
        // Files dropped onto the window
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        for p in dropped {
            if p.is_dir() { self.open_folder(p) } else { self.pending_open.push(p) }
        }
        for p in std::mem::take(&mut self.pending_open) {
            self.open_file(&p);
        }

        self.handle_shortcuts(&ctx);
        self.poll_git(&ctx);

        let title = match self.active() {
            Some(i) => format!("{}{} — {} — Polyglot", if self.docs[i].dirty() { "● " } else { "" }, self.docs[i].title, self.ws.as_ref().map(|w| w.name()).unwrap_or_default()),
            None => "Polyglot".into(),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));

        let accent = self.accent_color(&ctx);
        let desk = ctx.global_style().visuals.panel_fill;
        let card = ctx.global_style().visuals.window_fill;
        let editor_bg = ctx.global_style().visuals.extreme_bg_color;

        // ---- Top bar: logo, workspace, a single search pill, a few icons. No menu bar.
        egui::Panel::top("topbar").exact_size(48.0).frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 14, right: 12, top: 8, bottom: 4 })).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::new(30.0, 30.0), Sense::hover());
                paint_logo(ui.painter(), r.center(), 11.0, accent);
                ui.label(RichText::new("polyglot").size(15.0).family(egui::FontFamily::Name("bold".into())));
                if let Some(ws) = &self.ws {
                    ui.label(RichText::new("/").weak());
                    let r = ui.add(egui::Label::new(RichText::new(ws.name()).size(13.0)).sense(Sense::click())).on_hover_text(ws.root.display().to_string());
                    if r.clicked() {
                        self.pending_cmds.push(Cmd::OpenFolder);
                    }
                }
                if let Some(st) = &self.git.status {
                    let n = st.changes.len();
                    let text = format!("{}{}", st.branch, if n > 0 { format!("  ·  {n}") } else { String::new() });
                    let font = FontId::proportional(12.0);
                    let tw = ui.painter().layout_no_wrap(text.clone(), font.clone(), Color32::WHITE).size().x;
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(tw + 34.0, 24.0), Sense::click());
                    ui.painter().rect_filled(rect, 12.0, if resp.hovered() { card.lerp_to_gamma(accent, 0.15) } else { card });
                    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.left_center() + Vec2::new(14.0, 0.0), Vec2::splat(14.0)), Icon::Branch, accent);
                    ui.painter().text(rect.left_center() + Vec2::new(25.0, 0.0), egui::Align2::LEFT_CENTER, text, font, ui.visuals().text_color());
                    if resp.on_hover_text("Git changes (Ctrl+Shift+G)").clicked() {
                        self.pending_cmds.push(Cmd::ShowGit);
                    }
                }
                // Search pill, centered in the window
                let full = ui.max_rect();
                let pill_w = (full.width() * 0.42).clamp(220.0, 520.0);
                let pill = egui::Rect::from_center_size(egui::pos2(full.center().x, full.center().y), Vec2::new(pill_w, 30.0));
                let resp = ui.interact(pill, Id::new("search-pill"), Sense::click());
                let vis = ui.visuals();
                ui.painter().rect_filled(pill, 15.0, if resp.hovered() { card.gamma_multiply(1.0).lerp_to_gamma(accent, 0.08) } else { card });
                ui.painter().rect_stroke(pill, 15.0, egui::Stroke::new(1.0, if resp.hovered() { accent.gamma_multiply(0.6) } else { vis.widgets.noninteractive.bg_stroke.color }), egui::StrokeKind::Inside);
                icons::paint(ui.painter(), egui::Rect::from_center_size(pill.left_center() + Vec2::new(18.0, 0.0), Vec2::splat(15.0)), Icon::Search, vis.text_color().gamma_multiply(0.6));
                ui.painter().text(pill.left_center() + Vec2::new(34.0, 0.0), egui::Align2::LEFT_CENTER, "Search files, commands, lines", FontId::proportional(13.0), vis.text_color().gamma_multiply(0.55));
                let kb = ui.ctx().format_shortcut(&KeyboardShortcut::new(CMD, Key::P));
                ui.painter().text(pill.right_center() - Vec2::new(14.0, 0.0), egui::Align2::RIGHT_CENTER, kb, FontId::monospace(11.5), vis.text_color().gamma_multiply(0.45));
                if resp.clicked() {
                    self.pending_cmds.push(Cmd::QuickOpen);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let r = icons::button(ui, Icon::Menu, 30.0, false, "Menu");
                    egui::Popup::menu(&r).show(|ui| {
                        ui.set_min_width(230.0);
                        let mut item = |ui: &mut Ui, label: &str, cmd: Cmd| {
                            let s = COMMANDS.iter().find(|c| c.0 == cmd).and_then(|c| c.2).map(|s| ui.ctx().format_shortcut(&s)).unwrap_or_default();
                            if ui.add(egui::Button::new(label).shortcut_text(s).frame(false)).clicked() {
                                self.pending_cmds.push(cmd);
                                ui.close();
                            }
                        };
                        item(ui, "New File", Cmd::NewFile);
                        item(ui, "Open File…", Cmd::OpenFile);
                        item(ui, "Open Folder…", Cmd::OpenFolder);
                        item(ui, "Save", Cmd::Save);
                        item(ui, "Save As…", Cmd::SaveAs);
                        item(ui, "Save All", Cmd::SaveAll);
                        ui.separator();
                        item(ui, "Find", Cmd::Find);
                        item(ui, "Go to Line…", Cmd::GotoLine);
                        item(ui, "Toggle Comment", Cmd::ToggleComment);
                        ui.separator();
                        item(ui, "Terminal", Cmd::ToggleTerminal);
                        item(ui, "New Terminal", Cmd::NewTerminal);
                        item(ui, "Git: Commit", Cmd::GitCommit);
                        item(ui, "Git: Pull", Cmd::GitPull);
                        item(ui, "Git: Push", Cmd::GitPush);
                        ui.separator();
                        item(ui, "Language Mode…", Cmd::PickLanguage);
                        item(ui, "Word Wrap", Cmd::ToggleWrap);
                        item(ui, "Auto Save", Cmd::ToggleAutoSave);
                        item(ui, "Zoom In", Cmd::ZoomIn);
                        item(ui, "Zoom Out", Cmd::ZoomOut);
                        ui.separator();
                        item(ui, "All Commands…", Cmd::Palette);
                        item(ui, "Keyboard Shortcuts", Cmd::Shortcuts);
                        item(ui, "Supported Languages", Cmd::ShowLanguages);
                        ui.separator();
                        item(ui, "Quit", Cmd::Quit);
                    });
                    let kb = ui.ctx().format_shortcut(&KeyboardShortcut::new(CTRL, Key::Backtick));
                    if icons::button(ui, Icon::Terminal, 30.0, self.term.open, &format!("Terminal ({kb})")).clicked() {
                        if self.term.open { self.term.open = false } else { self.pending_cmds.push(Cmd::ToggleTerminal) }
                    }
                    if icons::button(ui, Icon::Palette, 30.0, false, "Color theme").clicked() {
                        self.pending_cmds.push(Cmd::PickTheme);
                    }
                    let on = self.settings.show_sidebar && self.side == SideView::Git;
                    if icons::button(ui, Icon::Branch, 30.0, on, "Git").clicked() {
                        if on { self.settings.show_sidebar = false } else { self.pending_cmds.push(Cmd::ShowGit) }
                    }
                    let on = self.settings.show_sidebar && self.side == SideView::Search;
                    if icons::button(ui, Icon::Search, 30.0, on, "Search in files").clicked() {
                        if on { self.settings.show_sidebar = false } else { self.pending_cmds.push(Cmd::FindInFiles) }
                    }
                    let on = self.settings.show_sidebar && self.side == SideView::Explorer;
                    if icons::button(ui, Icon::Files, 30.0, on, "Files").clicked() {
                        if on { self.settings.show_sidebar = false } else { self.pending_cmds.push(Cmd::ShowExplorer) }
                    }
                });
            });
        });

        // ---- Sidebar: a floating card
        if self.settings.show_sidebar {
            egui::Panel::left("sidebar").default_size(270.0).size_range(180.0..=600.0).resizable(true).show_separator_line(false)
                .frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 10, right: 4, top: 4, bottom: 10 }))
                .show(ui, |ui| {
                    egui::Frame::new().fill(card).corner_radius(14.0).inner_margin(egui::Margin { left: 10, right: 6, top: 10, bottom: 6 }).show(ui, |ui| {
                        ui.set_min_height(ui.available_height());
                        ui.set_max_width(ui.available_width());
                        // Segmented switch
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let w = ((ui.available_width() - 8.0) / 3.0).floor();
                            let n = self.git.status.as_ref().map(|s| s.changes.len()).unwrap_or(0);
                            let git_label = if n > 0 { format!("Git · {n}") } else { "Git".to_string() };
                            for (label, view) in [("Files".to_string(), SideView::Explorer), ("Search".to_string(), SideView::Search), (git_label, SideView::Git)] {
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
                                let on = self.side == view;
                                if on {
                                    ui.painter().rect_filled(rect, 8.0, accent.gamma_multiply(0.18));
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(rect, 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
                                }
                                let fg = if on { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.6) };
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, FontId::proportional(12.5), fg);
                                if resp.clicked() {
                                    self.side = view;
                                    if view == SideView::Search { self.search.focus = true; }
                                }
                            }
                        });
                        ui.add_space(6.0);
                        match self.side {
                            SideView::Explorer => self.explorer_ui(ui),
                            SideView::Search => self.search_ui(ui),
                            SideView::Git => self.git_ui(ui, accent),
                        }
                    });
                });
        }

        // ---- Terminal: a floating card under the editor
        if self.term.open {
            let max_h = (ctx.content_rect().height() * 0.75).max(140.0);
            egui::Panel::bottom("terminal").default_size(260.0).size_range(120.0..=max_h).resizable(true).show_separator_line(false)
                .frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 6, right: 10, top: 2, bottom: 10 }))
                .show(ui, |ui| {
                    egui::Frame::new().fill(editor_bg).corner_radius(14.0).inner_margin(egui::Margin { left: 8, right: 8, top: 7, bottom: 6 }).show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        let cwd = self.terminal_cwd();
                        if let PanelAction::Hide = self.term.ui(ui, accent, self.settings.font_size, cwd.as_deref()) {
                            self.term.open = false;
                            self.term.focused = false;
                        }
                    });
                });
        } else {
            self.term.focused = false;
        }

        let editor_bottom = if self.term.open { 4 } else { 10 };
        // ---- Editors: one floating card per group, with pill tabs on top and status chips at the bottom
        let mut actions = vec![];
        egui::CentralPanel::default().frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 6, right: 10, top: 4, bottom: editor_bottom })).show(ui, |ui| {
            let area = ui.available_rect_before_wrap();
            ui.allocate_rect(area, Sense::hover());
            let gap = 8.0;
            let (panes, splitters) = self.layout.rects(area, gap);
            for (gid, r) in panes {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r).id_salt(("group", gid)));
                self.group_ui(&mut child, gid, accent, &mut actions);
            }
            // Dividers between panes: drag to resize.
            for sp in splitters {
                let resp = ui.interact(sp.rect.expand(2.0), Id::new(("splitter", sp.path.clone())), Sense::drag());
                let horizontal = sp.dir == split::Dir::Row;
                if resp.hovered() || resp.dragged() {
                    ui.ctx().set_cursor_icon(if horizontal { egui::CursorIcon::ResizeColumn } else { egui::CursorIcon::ResizeRow });
                    let c = sp.rect.center();
                    let handle = if horizontal { egui::Rect::from_center_size(c, Vec2::new(3.0, 36.0)) } else { egui::Rect::from_center_size(c, Vec2::new(36.0, 3.0)) };
                    ui.painter().rect_filled(handle, 1.5, accent.gamma_multiply(if resp.dragged() { 0.9 } else { 0.55 }));
                }
                if resp.dragged() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let ratio = if horizontal {
                            (p.x - sp.span.left() - gap / 2.0) / (sp.span.width() - gap)
                        } else {
                            (p.y - sp.span.top() - gap / 2.0) / (sp.span.height() - gap)
                        };
                        self.layout.set_ratio(&sp.path, ratio);
                    }
                }
                if resp.double_clicked() {
                    self.layout.set_ratio(&sp.path, 0.5);
                }
            }
        });
        self.apply_group_actions(actions, &ctx);

        if self.palette.is_some() {
            self.palette_ui(&ctx);
        }
        self.modal_ui(&ctx);

        // Toast
        if let Some((msg, t0)) = &mut self.toast {
            let now = ctx.input(|i| i.time);
            if *t0 == 0.0 {
                *t0 = now;
            }
            if now - *t0 > 2.5 {
                self.toast = None;
            } else {
                let msg = msg.clone();
                let screen = ctx.content_rect();
                egui::Area::new(Id::new("toast")).order(egui::Order::Foreground).anchor(egui::Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -36.0)).show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(msg));
                });
                let _ = screen;
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }

        for c in std::mem::take(&mut self.pending_cmds) {
            self.run(c, &ctx);
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let mut s = self.settings.clone();
        if let Some(Palette { mode: PalMode::Themes { original }, .. }) = &self.palette {
            s.theme = original.clone(); // don't persist a theme that is only being previewed
        }
        eframe::set_value(storage, eframe::APP_KEY, &s);
    }
}
