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

use crate::claude::{self, ClaudePanel};
use crate::edit_ops::{self, Edit};
use crate::multi_cursor::{self, Cursors, Sel};
use crate::icons::{self, Icon};
use crate::split::{self, Edge, GroupId};
use crate::extensions::{self as ext, Registry};
use crate::highlight::{to_color, DocHighlight, Highlighting};
use crate::syntax_tree::{self, FoldRange, FoldWorker, Lang};
use crate::outline::{self, Symbol};
use crate::terminal::{PanelAction, Terminal};
use crate::git::{self, Kind, LineMark};
use crate::lsp::{self, Lsp};
use crate::debugger::{self, Debugger};
use crate::remote::{self, fs as rfs};
use crate::remote_ui;
use crate::live_server::{self, LiveServer};
use crate::workspace::{self, fuzzy, FileHits, SearchJob, SearchOptions, Workspace};

#[path = "forge_ui.rs"]
mod forge_ui;
#[path = "debug_ui.rs"]
mod debug_ui;
use debug_ui::DebugUi;
use forge_ui::ForgeWindow;
#[path = "settings_ui.rs"]
mod settings_ui;
use settings_ui::SettingsScreen;
use crate::vim::{self, Vim};
#[path = "outline_ui.rs"]
mod outline_ui;
use outline_ui::OutlinePanel;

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
    /// Polyglot's own source checkout, used by "Build a feature".
    pub forge_source: Option<PathBuf>,
    pub show_claude: bool,
    /// The iOS / Android simulators panel.
    pub show_devices: bool,
    pub claude_mode: claude::Mode,
    pub claude_path: Option<String>,
    pub minimap: bool,
    /// Language servers for completions, go to definition, hover and diagnostics.
    pub lsp: bool,
    /// Breakpoints, per file.
    pub breakpoints: Vec<(PathBuf, Vec<debugger::Breakpoint>)>,
    /// Debug configuration picked in the Debug view (a launch.json name, or "Debug current file").
    pub debug_config: Option<String>,
    /// Vim keys in the editor (normal, insert and visual modes, `:` commands).
    pub vim_mode: bool,
    /// Line numbers counted from the cursor line (handy with Vim counts like `5j`).
    pub relative_line_numbers: bool,
    /// Shortcut overrides: command id -> shortcut ("Cmd+Shift+P"), "" for none.
    pub keybindings: std::collections::BTreeMap<String, String>,
    /// Remote folders opened recently, as `ssh://host/path`.
    pub recent_remotes: Vec<String>,
    /// Format the file with its language server when saving (File: Save).
    pub format_on_save: bool,
    /// Ids of installed extensions the user turned off.
    pub disabled_extensions: Vec<String>,
    /// The file > class > function bar above the editor.
    pub breadcrumbs: bool,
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
            forge_source: None,
            show_claude: false,
            show_devices: false,
            claude_mode: claude::Mode::Ask,
            claude_path: None,
            minimap: true,
            lsp: true,
            breakpoints: vec![],
            debug_config: None,
            vim_mode: false,
            relative_line_numbers: false,
            keybindings: Default::default(),
            recent_remotes: vec![],
            format_on_save: true,
            disabled_extensions: vec![],
            breadcrumbs: true,
        }
    }
}

// ------------------------------------------------------------------ documents

pub struct Doc {
    id: Id,
    path: Option<PathBuf>,
    title: String,
    text: String,
    /// Fingerprint of the text on disk, used for the unsaved-changes dot.
    /// (A full second copy of every open file would double its memory.)
    saved: Saved,
    syntax: String,
    hl: DocHighlight,
    /// Selection to apply on the next frame (char indices) + whether to scroll there.
    jump: Option<(usize, usize)>,
    line_ending_crlf: bool,
    last_edit: f64,
    /// Undo history depth chosen for this file's size (0 = not set yet).
    /// Committed version of the file (for change markers), loaded lazily.
    head: Option<Option<String>>,
    marks: (u64, Vec<Option<LineMark>>),
    /// Minimap cache per editor group showing this file (panes can differ in width).
    minimap: HashMap<GroupId, crate::minimap::Cache>,
    folds: Folds,
    /// Expand/shrink selection history: selections to go back to, and the last expanded one.
    sel_stack: Vec<(usize, usize)>,
    sel_last: Option<(usize, usize)>,
    outline: DocOutline,
}

/// Symbols of a document for breadcrumbs, the outline and Go to Symbol.
#[derive(Default)]
struct DocOutline {
    symbols: Vec<Symbol>,
    /// Line count the symbols were last shifted for.
    lines: usize,
    /// Text hash of the last language server request (files without a grammar).
    lsp_key: u64,
}

/// Code folding state of a document.
#[derive(Default)]
struct Folds {
    /// Foldable regions, computed in the background (Tree-sitter or indentation).
    ranges: Vec<FoldRange>,
    /// Text hash the ranges were computed for, and the hash of the job in flight.
    key: u64,
    pending: u64,
    /// Header lines (0-based) of folded regions.
    folded: std::collections::BTreeSet<usize>,
    /// Line count when ranges were last shifted for an edit.
    lines: usize,
}

impl Folds {
    fn range_at(&self, line: usize) -> Option<FoldRange> {
        self.ranges.binary_search_by_key(&line, |r| r.start).ok().map(|i| self.ranges[i])
    }
    /// Hidden line spans (inclusive, 0-based).
    fn hidden(&self) -> Vec<(usize, usize)> {
        syntax_tree::hidden_spans(&self.ranges, &self.folded)
    }
    /// Unfold everything that hides `line`.
    fn reveal(&mut self, line: usize) {
        let hiding: Vec<usize> = self.ranges.iter().filter(|r| self.folded.contains(&r.start) && r.start < line && line <= r.end).map(|r| r.start).collect();
        for s in hiding {
            self.folded.remove(&s);
        }
    }
    /// Keep folds attached to their lines when lines are inserted or removed after `at`.
    fn shift(&mut self, at: usize, new_lines: usize) {
        if self.lines == new_lines || self.lines == 0 {
            self.lines = new_lines;
            return;
        }
        let delta = new_lines as isize - self.lines as isize;
        let mv = |l: usize| if l > at { (l as isize + delta).max(at as isize + 1) as usize } else { l };
        self.folded = self.folded.iter().map(|&l| mv(l)).collect();
        for r in &mut self.ranges {
            r.start = mv(r.start);
            r.end = if r.end >= at { (r.end as isize + delta).max(r.start as isize) as usize } else { r.end };
        }
        self.ranges.retain(|r| r.end > r.start);
        self.ranges.sort_by_key(|r| r.start);
        self.ranges.dedup_by_key(|r| r.start);
        self.lines = new_lines;
    }
}
impl Doc {
    fn dirty(&self) -> bool {
        self.saved.len != self.text.len() || self.saved != Saved::of(&self.text)
    }
}

/// Length + hash of a saved text. Comparing lengths first keeps `dirty()` cheap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Saved {
    len: usize,
    hash: u64,
}
impl Saved {
    fn of(text: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        Self { len: text.len(), hash: h.finish() }
    }
}

/// Undo snapshots are full copies of the file, so big files get fewer of them.
fn undo_limit_for(len: usize) -> usize {
    const BUDGET: usize = 32 * 1024 * 1024;
    (BUDGET / len.max(1)).clamp(10, 100)
}

// ------------------------------------------------------------------ commands

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cmd {
    NewFile, OpenFolder, OpenFile, Save, SaveAs, SaveAll, CloseTab, CloseAll, Revert,
    QuickOpen, Palette, GotoLine, Find, FindInFiles, ToggleSidebar, ShowExplorer, NextTab, PrevTab,
    PickTheme, PickLanguage, ZoomIn, ZoomOut, ZoomReset, ToggleWrap, ToggleMinimap, ToggleAutoSave, ToggleComment,
    Indent, Outdent, MoveLineUp, MoveLineDown, DuplicateLine, DeleteLine, TabSize, IndentWithTabs,
    RefreshExplorer, NewFolder, ShowLanguages, Shortcuts, Quit,
    ToggleClaude, ClaudeNewChat, ClaudeAddSelection, ClaudeSetPath,
    Fold, Unfold, ToggleFold, FoldAll, UnfoldAll, ExpandSelection, ShrinkSelection,
    ToggleTerminal, NewTerminal, KillTerminal, ClearTerminal,
    ShowGit, GitCommit, GitPull, GitPush, GitRefresh, GitStageAll,
    BuildFeature, ConnectSsh,
    ToggleDevices, DevicesStop,
    SplitRight, SplitDown, JoinGroups, FocusNextGroup, FocusGroup1, FocusGroup2, FocusGroup3, MoveToNextGroup, MoveToPrevGroup,
    TriggerSuggest, GotoDefinition, NextProblem, LspServers, LspRestart, ToggleLsp,
    DebugStart, DebugStop, DebugRestart, DebugPause, DebugStepOver, DebugStepInto, DebugStepOut,
    ToggleBreakpoint, ShowDebug, ToggleDebugConsole, DebugSelect, DebugAdapters, DebugOpenLaunch, RemoveAllBreakpoints,
    OpenSettings, OpenKeybindings, ToggleVim, ToggleRelativeNumbers,
    AddNextOccurrence, SelectAllOccurrences, AddCursorAbove, AddCursorBelow, CursorsAtLineEnds, UndoCursor,
    FormatDocument, ToggleFormatOnSave, RenameSymbol,
    ShowExtensions, ReloadExtensions, InstallExtensionFolder, InstallExtensionGit, NewExtension, OpenExtensionsFolder,
    GotoSymbol, ShowOutline, ToggleBreadcrumbs,
    GoLive, StopLive, OpenLiveRoot,
}

const fn sc(m: Modifiers, k: Key) -> Option<KeyboardShortcut> {
    Some(KeyboardShortcut::new(m, k))
}
const CMD: Modifiers = Modifiers::COMMAND;
const CMD_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::COMMAND };
const ALT: Modifiers = Modifiers::ALT;
const CMD_ALT: Modifiers = Modifiers { alt: true, ..Modifiers::COMMAND };
const ALT_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::ALT };
// VS Code's keys: fold Cmd+Alt+[ / ] and expand selection Ctrl+Shift+Cmd+→ on macOS,
// Ctrl+Shift+[ / ] and Shift+Alt+→ elsewhere.
#[cfg(target_os = "macos")]
const FOLD_MODS: Modifiers = Modifiers { alt: true, ..Modifiers::COMMAND };
#[cfg(not(target_os = "macos"))]
const FOLD_MODS: Modifiers = CMD_SHIFT;
#[cfg(target_os = "macos")]
const SELECT_MODS: Modifiers = Modifiers { ctrl: true, shift: true, ..Modifiers::COMMAND };
#[cfg(not(target_os = "macos"))]
const SELECT_MODS: Modifiers = ALT_SHIFT;
/// The terminal keeps Ctrl+` on every platform, like other editors.
const CTRL: Modifiers = Modifiers::CTRL;
const CTRL_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::CTRL };
const NONE: Modifiers = Modifiers::NONE;

/// (command, palette label, shortcut). Order matters for shortcut matching (more modifiers first).
const COMMANDS: &[(Cmd, &str, Option<KeyboardShortcut>)] = &[
    (Cmd::DebugRestart, "Debug: Restart", sc(CMD_SHIFT, Key::F5)),
    (Cmd::DebugStop, "Debug: Stop", sc(Modifiers::SHIFT, Key::F5)),
    (Cmd::DebugStepOut, "Debug: Step Out", sc(Modifiers::SHIFT, Key::F11)),
    (Cmd::ShowDebug, "View: Show Run and Debug", None),
    (Cmd::ToggleDebugConsole, "View: Toggle Debug Console", sc(CMD_SHIFT, Key::Y)),
    (Cmd::MoveToNextGroup, "View: Move Editor into Next Group", sc(CMD_ALT, Key::ArrowRight)),
    (Cmd::MoveToPrevGroup, "View: Move Editor into Previous Group", sc(CMD_ALT, Key::ArrowLeft)),
    (Cmd::AddCursorAbove, "Selection: Add Cursor Above", sc(CMD_ALT, Key::ArrowUp)),
    (Cmd::AddCursorBelow, "Selection: Add Cursor Below", sc(CMD_ALT, Key::ArrowDown)),
    (Cmd::Palette, "Show All Commands", sc(CMD_SHIFT, Key::P)),
    (Cmd::OpenSettings, "Preferences: Open Settings", sc(CMD, Key::Comma)),
    (Cmd::OpenKeybindings, "Preferences: Keyboard Shortcuts", None),
    (Cmd::ToggleVim, "Preferences: Toggle Vim Mode", None),
    (Cmd::ToggleRelativeNumbers, "View: Toggle Relative Line Numbers", None),
    (Cmd::GotoSymbol, "Go to Symbol in Editor…", sc(CMD_SHIFT, Key::O)),
    (Cmd::SelectAllOccurrences, "Selection: Select All Occurrences", sc(CMD_SHIFT, Key::L)),
    (Cmd::ClaudeAddSelection, "Claude Code: Add Selection to Prompt", sc(Modifiers { alt: true, ..Modifiers::COMMAND }, Key::K)),
    (Cmd::ToggleClaude, "Claude Code: Toggle Panel", sc(CMD, Key::Escape)),
    (Cmd::ClaudeNewChat, "Claude Code: New Conversation", None),
    (Cmd::ClaudeSetPath, "Claude Code: Set Path to claude…", None),
    (Cmd::Fold, "Fold", sc(FOLD_MODS, Key::OpenBracket)),
    (Cmd::Unfold, "Unfold", sc(FOLD_MODS, Key::CloseBracket)),
    (Cmd::ExpandSelection, "Expand Selection", sc(SELECT_MODS, Key::ArrowRight)),
    (Cmd::ShrinkSelection, "Shrink Selection", sc(SELECT_MODS, Key::ArrowLeft)),
    (Cmd::NewTerminal, "Terminal: Create New Terminal", sc(CTRL_SHIFT, Key::Backtick)),
    (Cmd::ToggleTerminal, "View: Toggle Terminal", sc(CTRL, Key::Backtick)),
    (Cmd::KillTerminal, "Terminal: Kill the Active Terminal", None),
    (Cmd::ClearTerminal, "Terminal: Clear", None),
    (Cmd::FindInFiles, "Search: Find in Files", sc(CMD_SHIFT, Key::F)),
    (Cmd::ShowExtensions, "Extensions: Show Extensions", sc(CMD_SHIFT, Key::X)),
    (Cmd::BuildFeature, "Polyglot: Build a Feature…", sc(CMD_SHIFT, Key::B)),
    (Cmd::ToggleDevices, "Devices: Toggle iOS / Android Simulators", sc(CMD_SHIFT, Key::D)),
    (Cmd::DevicesStop, "Devices: Stop the Running App", None),
    (Cmd::ShowExplorer, "View: Show Explorer", sc(CMD_SHIFT, Key::E)),
    (Cmd::ShowGit, "Git: Show Changes", sc(CMD_SHIFT, Key::G)),
    (Cmd::SaveAs, "File: Save As…", sc(CMD_SHIFT, Key::S)),
    (Cmd::DeleteLine, "Edit: Delete Line", sc(CMD_SHIFT, Key::K)),
    (Cmd::PrevTab, "View: Previous Editor", sc(CMD_SHIFT, Key::Tab)),
    (Cmd::DuplicateLine, "Edit: Duplicate Line Down", sc(ALT_SHIFT, Key::ArrowDown)),
    (Cmd::CursorsAtLineEnds, "Selection: Add Cursors to Line Ends", sc(ALT_SHIFT, Key::I)),
    (Cmd::MoveLineUp, "Edit: Move Line Up", sc(ALT, Key::ArrowUp)),
    (Cmd::MoveLineDown, "Edit: Move Line Down", sc(ALT, Key::ArrowDown)),
    (Cmd::ToggleWrap, "View: Toggle Word Wrap", sc(ALT, Key::Z)),
    (Cmd::TriggerSuggest, "Trigger Suggest", sc(CTRL, Key::Space)),
    (Cmd::QuickOpen, "Go to File…", sc(CMD, Key::P)),
    (Cmd::AddNextOccurrence, "Selection: Add Next Occurrence", sc(CMD, Key::D)),
    (Cmd::UndoCursor, "Selection: Undo Last Cursor", sc(CMD, Key::U)),
    (Cmd::SplitRight, "View: Split Editor Right", sc(CMD, Key::Backslash)),
    (Cmd::SplitDown, "View: Split Editor Down", None),
    (Cmd::JoinGroups, "View: Join All Editor Groups", None),
    (Cmd::FocusNextGroup, "View: Focus Next Editor Group", None),
    (Cmd::FocusGroup1, "View: Focus First Editor Group", sc(CMD, Key::Num1)),
    (Cmd::FocusGroup2, "View: Focus Second Editor Group", sc(CMD, Key::Num2)),
    (Cmd::FocusGroup3, "View: Focus Third Editor Group", sc(CMD, Key::Num3)),
    (Cmd::ToggleMinimap, "View: Toggle Minimap", None),
    (Cmd::ToggleBreadcrumbs, "View: Toggle Breadcrumbs", None),
    (Cmd::ShowOutline, "View: Show Outline", None),
    (Cmd::NewFile, "File: New Untitled File", sc(CMD, Key::N)),
    (Cmd::OpenFolder, "File: Open Folder…", sc(CMD, Key::O)),
    (Cmd::OpenFile, "File: Open File…", None),
    (Cmd::ConnectSsh, "Remote: Connect to SSH Host…", None),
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
    (Cmd::ToggleFold, "Toggle Fold", None),
    (Cmd::FoldAll, "Fold All", None),
    (Cmd::UnfoldAll, "Unfold All", None),
    (Cmd::GitCommit, "Git: Commit", None),
    (Cmd::GitStageAll, "Git: Stage All Changes", None),
    (Cmd::GitPull, "Git: Pull", None),
    (Cmd::GitPush, "Git: Push", None),
    (Cmd::GitRefresh, "Git: Refresh", None),
    (Cmd::Quit, "File: Quit", sc(CMD, Key::Q)),
    (Cmd::GotoDefinition, "Go to Definition", sc(NONE, Key::F12)),
    (Cmd::NextProblem, "Go to Next Problem", sc(NONE, Key::F8)),
    (Cmd::RenameSymbol, "Rename Symbol", sc(NONE, Key::F2)),
    (Cmd::FormatDocument, "Format Document", sc(ALT_SHIFT, Key::F)),
    (Cmd::ToggleFormatOnSave, "Format on Save: Turn On / Off", None),
    (Cmd::LspServers, "Language Servers: Show Installed", None),
    (Cmd::LspRestart, "Language Servers: Restart", None),
    (Cmd::ToggleLsp, "Language Servers: Turn On / Off", None),
    (Cmd::DebugStart, "Debug: Start Debugging / Continue", sc(NONE, Key::F5)),
    (Cmd::DebugPause, "Debug: Pause", sc(NONE, Key::F6)),
    (Cmd::DebugStepOver, "Debug: Step Over", sc(NONE, Key::F10)),
    (Cmd::DebugStepInto, "Debug: Step Into", sc(NONE, Key::F11)),
    (Cmd::ToggleBreakpoint, "Debug: Toggle Breakpoint", sc(NONE, Key::F9)),
    (Cmd::DebugSelect, "Debug: Select and Start Debugging…", None),
    (Cmd::DebugOpenLaunch, "Debug: Open launch.json", None),
    (Cmd::DebugAdapters, "Debug: Show Installed Debuggers", None),
    (Cmd::RemoveAllBreakpoints, "Debug: Remove All Breakpoints", None),
    (Cmd::ReloadExtensions, "Extensions: Reload", None),
    (Cmd::InstallExtensionFolder, "Extensions: Install from Folder…", None),
    (Cmd::InstallExtensionGit, "Extensions: Install from Git URL…", None),
    (Cmd::NewExtension, "Extensions: Create New Extension…", None),
    (Cmd::OpenExtensionsFolder, "Extensions: Open Extensions Folder", None),
    (Cmd::GoLive, "Live Server: Open with Live Server", None),
    (Cmd::OpenLiveRoot, "Live Server: Open Project in Browser", None),
    (Cmd::StopLive, "Live Server: Stop", None),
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
    Servers,
    DebugConfigs,
    Debuggers,
    Symbols,
}

#[derive(Clone)]
enum PalAction {
    Open(PathBuf),
    Run(Cmd),
    /// An extension's command, by index into `Registry::commands`.
    RunExt(usize),
    Theme(String),
    Language(String),
    Line(usize, usize),
    TabSize(usize),
    Debug(String),
    /// 0-based line and char column of a symbol's name.
    Symbol(usize, usize),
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
    /// Uninstall an extension: its folder and name.
    ConfirmUninstall(PathBuf, String),
}
enum InputKind {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    BreakpointCondition(PathBuf, usize),
    Logpoint(PathBuf, usize),
    ExtensionGit,
    NewExtension,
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
    Debug,
    Outline,
    Extensions,
}

/// An extension command running in the background whose output goes back into a file.
struct ExtJob {
    rx: std::sync::mpsc::Receiver<ext::JobResult>,
    doc: usize,
    path: Option<PathBuf>,
    /// Text hash when the command started: if the file changed since, the output isn't applied.
    hash: u64,
    sel: (usize, usize),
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
    /// Last window title sent, so we only send a new one when it changes
    /// (sending a viewport command every frame keeps the app repainting nonstop).
    window_title: String,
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
    claude: ClaudePanel,
    devices: crate::devices::Devices,
    term: Terminal,
    git: GitPanel,
    forge: ForgeWindow,
    folding: FoldWorker,
    lsp: Lsp,
    /// Live Server for the open folder (serves it locally, reloads the browser on save, runs PHP).
    live: Option<LiveServer>,
    completion: Option<Completion>,
    hover: HoverState,
    debug: Debugger,
    dbg: DebugUi,
    /// Shortcuts in effect (defaults + the user's overrides), most specific first.
    keymap: Vec<(Cmd, KeyboardShortcut)>,
    /// The settings / keyboard shortcuts screen, when open.
    settings_screen: Option<SettingsScreen>,
    vim: Vim,
    /// The editor view Vim last worked in (switching views leaves visual mode).
    vim_view: Option<Id>,
    /// Things Vim asked for this frame (save, close, fold, …), run after the editors are drawn.
    vim_actions: Vec<vim::Action>,
    /// "Connect to SSH Host…" dialog, also shown while a remote folder connects.
    connect: Option<remote_ui::ConnectDialog>,
    /// A format request in flight (Format Document, or format on save).
    formatting: Option<PendingFormat>,
    /// The rename box (F2).
    rename: Option<RenameBox>,
    ext: Registry,
    ext_jobs: Vec<ExtJob>,
    ext_install: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    /// Extension panel: which card is open, and the filter text.
    ext_open: Option<String>,
    ext_filter: String,
    outline: OutlinePanel,
}

/// Formatting waits for the language server; saving waits for formatting, but not forever.
struct PendingFormat {
    path: PathBuf,
    /// Hash of the text the edits are for. If the text changed meanwhile they are dropped.
    hash: u64,
    since: f64,
    then_save: bool,
}
/// How long a save waits for the formatter before saving the file as it is.
const FORMAT_TIMEOUT: f64 = 2.0;

/// The inline box for Rename Symbol, under the symbol.
struct RenameBox {
    /// Editor view it belongs to, see `App::view_id`.
    view: Id,
    path: PathBuf,
    /// Cursor position the rename is for (char index).
    at: usize,
    /// Symbol range (chars), placed when the server answered prepareRename.
    start: usize,
    original: String,
    name: String,
    waiting: bool,
    focus: bool,
}

/// The suggestion list under the cursor.
struct Completion {
    /// The editor view (one pane's widget id for the file), see `App::view_id`.
    doc: Id,
    path: PathBuf,
    /// Start of the word being completed (char index).
    anchor: usize,
    /// Cursor position the request was sent for; answers for older requests are dropped.
    req_at: usize,
    waiting: bool,
    incomplete: bool,
    items: Vec<lsp::CompletionItem>,
    shown: Vec<usize>,
    sel: usize,
    prefix: Option<String>,
    enc: lsp::Enc,
    scroll: bool,
    /// Extension snippets for this file, added after the language server's suggestions.
    snippets: Vec<lsp::CompletionItem>,
}

#[derive(Default)]
struct HoverState {
    doc: Option<Id>,
    at: usize,
    req: usize,
    since: f64,
    requested: bool,
    text: Option<String>,
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Char index where the identifier ending at `cursor` starts.
fn word_start(text: &str, cursor: usize) -> usize {
    let before: Vec<char> = text.chars().take(cursor).collect();
    let n = before.iter().rev().take_while(|c| is_ident(**c)).count();
    cursor - n
}

fn text_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn severity_color(sev: u8) -> Color32 {
    match sev {
        1 => Color32::from_rgb(243, 90, 100),
        2 => Color32::from_rgb(232, 180, 60),
        3 => Color32::from_rgb(90, 160, 245),
        _ => Color32::from_gray(140),
    }
}

/// Short badge and color for a completion item kind.
fn completion_badge(kind: u8) -> (&'static str, Color32) {
    match kind {
        2 | 3 | 4 => ("ƒ", Color32::from_rgb(198, 160, 246)),
        5 | 10 => ("◆", Color32::from_rgb(125, 196, 228)),
        6 => ("x", Color32::from_rgb(125, 196, 228)),
        7 | 22 => ("C", Color32::from_rgb(238, 190, 110)),
        8 => ("I", Color32::from_rgb(238, 190, 110)),
        9 => ("M", Color32::from_rgb(160, 170, 190)),
        13 | 20 => ("E", Color32::from_rgb(238, 190, 110)),
        14 => ("k", Color32::from_rgb(243, 139, 168)),
        15 => ("{}", Color32::from_rgb(166, 218, 149)),
        17 | 19 => ("▤", Color32::from_rgb(160, 170, 190)),
        21 => ("π", Color32::from_rgb(250, 179, 135)),
        25 => ("T", Color32::from_rgb(238, 190, 110)),
        _ => ("·", Color32::from_rgb(160, 170, 190)),
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, start: crate::Start) -> Self {
        install_fonts(&cc.egui_ctx);
        let settings: Settings = cc.storage.and_then(|s| eframe::get_value(s, eframe::APP_KEY)).unwrap_or_default();
        let mut claude = ClaudePanel::default();
        claude.mode = settings.claude_mode;
        claude.claude_path = settings.claude_path.clone();
        let extensions = Registry::load(&settings.disabled_extensions);
        let mut app = Self {
            hl: Highlighting::with_extensions(&extensions.grammar_files, &extensions.theme_files),
            ext: extensions,
            ext_jobs: vec![],
            ext_install: None,
            ext_open: None,
            ext_filter: String::new(),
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
            window_title: String::new(),
            pending_cmds: vec![],
            pending_open: vec![],
            claude,
            devices: crate::devices::Devices::default(),
            term: Terminal::default(),
            git: GitPanel::default(),
            outline: OutlinePanel::default(),
            forge: ForgeWindow::default(),
            folding: FoldWorker::default(),
            lsp: Lsp::new(cc.egui_ctx.clone()),
            completion: None,
            hover: HoverState::default(),
            connect: None,
            formatting: None,
            rename: None,
            keymap: vec![],
            settings_screen: None,
            vim: Vim::new(),
            vim_view: None,
            vim_actions: vec![],
            live: None,
            debug: Debugger::new(Some(cc.egui_ctx.clone())),
            dbg: DebugUi::default(),
        };
        app.rebuild_keymap();
        app.debug.breakpoints = app.settings.breakpoints.iter().filter(|(p, l)| p.is_file() && !l.is_empty()).cloned().collect();
        // `polyglot ssh://host/path`: connect in the background, the dialog shows progress.
        if let Some(uri) = start.folder.as_ref().filter(|f| remote::is_remote(f)) {
            app.connect = Some(remote_ui::ConnectDialog::connecting(&uri.to_string_lossy(), &cc.egui_ctx));
            app.refresh_git();
            return app;
        }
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
        let is_remote = remote::is_remote(&dir);
        let dir = if is_remote { dir } else { dir.canonicalize().unwrap_or(dir) };
        if self.live.as_ref().map(|l| l.root() != dir).unwrap_or(false) {
            self.live = None;
        }
        let mut ws = Workspace::open(dir.clone());
        ws.expanded.insert(dir.clone());
        self.ws = Some(ws);
        if is_remote {
            // Remote folders aren't reopened at startup (that would need the network); they're one click away instead.
            let uri = dir.to_string_lossy().into_owned();
            self.settings.recent_remotes.retain(|r| *r != uri);
            self.settings.recent_remotes.insert(0, uri);
            self.settings.recent_remotes.truncate(8);
        } else {
            self.settings.last_folder = Some(dir.clone());
        }
        self.search.results.clear();
        self.git.checked_for = None;
        self.git.rx = None;
        self.refresh_git();
        // Open the README like most editors do on a fresh folder.
        if self.docs.is_empty() && !is_remote {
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
        // One spelling per file, so breakpoints and debugger stops find their tab.
        let canonical = path.canonicalize().ok();
        let path = canonical.as_deref().unwrap_or(path);
        if let Some(i) = self.docs.iter().position(|d| d.path.as_deref() == Some(path)) {
            self.set_active(Some(i));
            self.selected = Some(path.to_path_buf());
            return Some(i);
        }
        let bytes = match rfs::read(path) {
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
            saved: Saved::of(&text),
            text,
            syntax,
            hl: DocHighlight::default(),
            jump: Some((0, 0)),
            line_ending_crlf: crlf,
            last_edit: 0.0,
            head: None,
            marks: (0, vec![]),
            minimap: Default::default(),
            folds: Folds::default(),
            sel_stack: vec![],
            sel_last: None,
            outline: DocOutline::default(),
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
            saved: Saved::of(""),
            syntax: "Plain Text".into(),
            hl: DocHighlight::default(),
            jump: Some((0, 0)),
            line_ending_crlf: false,
            last_edit: 0.0,
            head: None,
            marks: (0, vec![]),
            minimap: Default::default(),
            folds: Folds::default(),
            sel_stack: vec![],
            sel_last: None,
            outline: DocOutline::default(),
        });
        self.next_id += 1;
        self.set_active(Some(self.docs.len() - 1));
    }

    fn device_actions(&mut self, actions: Vec<crate::devices::Action>) {
        for a in actions {
            match a {
                crate::devices::Action::Hide => self.settings.show_devices = false,
                crate::devices::Action::Toast(t) => self.notify(t),
            }
        }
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
        match rfs::write(&path, out) {
            Ok(()) => {
                d.saved = Saved::of(&d.text);
                self.git.last = 0.0;
                self.lsp.saved(&path);
                self.debug.sync_file(&path);
                self.devices.saved(&path);
                if let Some(live) = &self.live {
                    live.saved(&path);
                }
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
        let d = self.docs.remove(i);
        self.layout.doc_removed(i);
        if let Some(p) = &d.path {
            if !self.docs.iter().any(|o| o.path.as_ref() == Some(p)) {
                self.lsp.close(p);
            }
        }
        // Suggestions may belong to any pane's view of this file.
        self.completion = None;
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
            if let Some(n) = ctx.data(|m| m.get_temp::<usize>(a.with("undo-limit"))) {
                ctx.data_mut(|m| m.insert_temp(b.with("undo-limit"), n));
            }
            let cursor = self.layout.group(from).filter(|g| g.active == Some(d)).map(|g| g.cursor);
            if let (Some(c), Some(g)) = (cursor, self.layout.group_mut(to)) {
                g.cursor = c;
            }
        }
        ctx.memory_mut(|m| m.request_focus(b));
    }

    /// Start the Live Server for the open folder if needed, then open `file` (when it's a page
    /// inside the folder) or the folder's index in the browser.
    fn go_live(&mut self, file: Option<PathBuf>) {
        let Some(root) = self.ws.as_ref().map(|w| w.root.clone()).or_else(|| file.as_ref().and_then(|f| f.parent().map(Path::to_path_buf))) else {
            self.notify("Open a folder first to use Live Server");
            return;
        };
        if remote::is_remote(&root) {
            self.notify("Live Server works on local folders only, not over SSH");
            return;
        }
        if self.live.as_ref().map(|l| l.root() != root.canonicalize().unwrap_or(root.clone())).unwrap_or(false) {
            self.live = None;
        }
        if self.live.is_none() {
            match LiveServer::start(&root) {
                Ok(l) => self.live = Some(l),
                Err(e) => {
                    self.notify(format!("Live Server couldn't start: {e}"));
                    return;
                }
            }
        }
        let live = self.live.as_ref().unwrap();
        let page = file.filter(|f| {
            let ext = f.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
            matches!(ext.as_str(), "html" | "htm" | "xhtml" | "php" | "svg")
        });
        let is_php = page.as_ref().map(|p| p.extension().map(|e| e.eq_ignore_ascii_case("php")).unwrap_or(false)).unwrap_or(false);
        let url = live.url_for(page.as_deref());
        let msg = if is_php && live.php_path().is_none() {
            "PHP isn't installed, so .php pages can't run. Install it (brew install php) and try again.".to_string()
        } else {
            format!("Live Server on {}", live.url_for(None))
        };
        if let Err(e) = live_server::open_in_browser(&url) {
            self.notify(format!("{e}. Open {url} yourself."));
        } else {
            self.notify(msg);
        }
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
            // Line commands act on the primary cursor; the others would point at stale text.
            clear_cursors(ctx, view);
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
            Cmd::ConnectSsh => {
                let host = self.ws.as_ref().and_then(|w| remote::host_of(&w.root)).unwrap_or_default();
                self.connect = Some(remote_ui::ConnectDialog::new(&host, ""));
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
                    // Format first when the file's language server can; the save follows its answer.
                    let fmt = self.settings.lsp && self.settings.format_on_save && self.start_format(i, true, ctx);
                    if !fmt && self.save(i, false) {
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
                    let on_disk = d.path.as_ref().and_then(|p| rfs::read(p).ok()).map(|b| {
                        let raw = String::from_utf8_lossy(&b).into_owned();
                        if raw.contains("\r\n") { raw.replace("\r\n", "\n") } else { raw }
                    });
                    match on_disk {
                        Some(t) => {
                            d.saved = Saved::of(&t);
                            d.text = t;
                        }
                        // Not on disk yet (or untitled): revert to empty.
                        None => d.text.clear(),
                    }
                }
            }
            Cmd::QuickOpen => self.open_palette(PalMode::Files, ""),
            Cmd::Palette => self.open_palette(PalMode::Commands, ""),
            Cmd::GotoLine => self.open_palette(PalMode::GotoLine, ""),
            Cmd::PickTheme => self.open_palette(PalMode::Themes { original: self.settings.theme.clone() }, ""),
            Cmd::PickLanguage => self.open_palette(PalMode::Languages, ""),
            Cmd::TabSize => self.open_palette(PalMode::TabSize, ""),
            Cmd::LspServers => self.open_palette(PalMode::Servers, ""),
            Cmd::DebugStart => self.debug_start(ctx),
            Cmd::DebugStop => self.debug.stop(),
            Cmd::DebugRestart => {
                if self.debug.last.is_some() { self.debug.restart() } else { self.debug_start(ctx) }
            }
            Cmd::DebugPause => self.debug.pause(),
            Cmd::DebugStepOver => self.debug.step_over(),
            Cmd::DebugStepInto => self.debug.step_in(),
            Cmd::DebugStepOut => self.debug.step_out(),
            Cmd::ToggleBreakpoint => self.toggle_breakpoint_here(),
            Cmd::RemoveAllBreakpoints => {
                self.debug.remove_all_breakpoints();
                self.store_breakpoints();
            }
            Cmd::ShowDebug => {
                self.side = SideView::Debug;
                self.settings.show_sidebar = true;
            }
            Cmd::ToggleDebugConsole => self.dbg.console_open = !self.dbg.console_open,
            Cmd::DebugSelect => self.open_palette(PalMode::DebugConfigs, ""),
            Cmd::DebugAdapters => self.open_palette(PalMode::Debuggers, ""),
            Cmd::DebugOpenLaunch => self.open_launch_json(ctx),
            Cmd::LspRestart => {
                self.lsp.restart();
                self.completion = None;
                self.notify("Language servers restarted");
            }
            Cmd::ToggleLsp => {
                self.settings.lsp = !self.settings.lsp;
                if !self.settings.lsp {
                    self.lsp.stop_all();
                    self.completion = None;
                }
                self.notify(if self.settings.lsp { "Language servers on" } else { "Language servers off" });
            }
            Cmd::TriggerSuggest => {
                if let Some(i) = self.active() {
                    let at = TextEditStateExt::selection(ctx, self.view_id(self.layout.focused, i)).1;
                    if !self.request_completion(i, at, None) {
                        self.notify("No language server or snippets for this file");
                    }
                }
            }
            Cmd::GotoDefinition => {
                if let Some(i) = self.active() {
                    let d = &self.docs[i];
                    let at = TextEditStateExt::selection(ctx, self.view_id(self.layout.focused, i)).1;
                    let ok = d.path.as_ref().map(|p| self.lsp.definition(p, &d.text, at)).unwrap_or(false);
                    if !ok {
                        self.notify("No language server for this file");
                    }
                }
            }
            Cmd::NextProblem => self.next_problem(ctx),
            Cmd::FormatDocument => {
                if let Some(i) = self.active() {
                    if !self.settings.lsp || !self.start_format(i, false, ctx) {
                        let starting = self.docs[i].path.as_ref().map(|p| self.lsp.attached(p) && !self.lsp.can_format(p)).unwrap_or(false);
                        self.notify(match self.docs[i].path.as_ref().and_then(|p| self.lsp.status(p)) {
                            Some((name, state)) if starting && state.starts_with("starting") => format!("{name} is still starting"),
                            Some((name, _)) => format!("{name} can't format this file"),
                            None => "No language server for this file can format it".to_string(),
                        });
                    }
                }
            }
            Cmd::ToggleFormatOnSave => {
                self.settings.format_on_save = !self.settings.format_on_save;
                self.notify(if self.settings.format_on_save { "Format on Save on" } else { "Format on Save off" });
            }
            Cmd::RenameSymbol => self.start_rename(ctx),
            Cmd::ShowExtensions => {
                self.settings.show_sidebar = true;
                self.side = SideView::Extensions;
            }
            Cmd::ReloadExtensions => {
                self.reload_extensions();
                let n = self.ext.list.iter().filter(|e| e.enabled).count();
                let problems = self.ext.problem_count() + self.hl.problems.len();
                self.notify(if problems > 0 { format!("{n} extension(s) loaded, {problems} problem(s): see Extensions") } else { format!("{n} extension(s) loaded") });
            }
            Cmd::InstallExtensionFolder => {
                if let Some(dir) = rfd::FileDialog::new().set_title("Choose an extension folder").pick_folder() {
                    match ext::install_from_folder(&dir) {
                        Ok(name) => {
                            self.reload_extensions();
                            self.notify(format!("Installed {name}"));
                        }
                        Err(e) => self.modal = Some(Modal::Message(e)),
                    }
                }
            }
            Cmd::InstallExtensionGit => {
                self.modal = Some(Modal::Input { title: "Git URL of the extension".into(), value: String::new(), kind: InputKind::ExtensionGit, focus: true });
            }
            Cmd::NewExtension => {
                self.modal = Some(Modal::Input { title: "Name of the new extension".into(), value: String::new(), kind: InputKind::NewExtension, focus: true });
            }
            Cmd::OpenExtensionsFolder => {
                if let Some(dir) = ext::extensions_dir() {
                    let _ = std::fs::create_dir_all(&dir);
                    self.open_folder(dir);
                }
            }
            Cmd::ShowLanguages => self.open_palette(PalMode::Info { shortcuts: false }, ""),
            Cmd::OpenSettings => self.open_settings(false),
            Cmd::OpenKeybindings | Cmd::Shortcuts => self.open_settings(true),
            Cmd::ToggleVim => {
                self.settings.vim_mode = !self.settings.vim_mode;
                self.vim = Vim::new();
                self.notify(if self.settings.vim_mode { "Vim mode on" } else { "Vim mode off" });
            }
            Cmd::ToggleRelativeNumbers => self.settings.relative_line_numbers = !self.settings.relative_line_numbers,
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
            Cmd::ToggleMinimap => self.settings.minimap = !self.settings.minimap,
            Cmd::ToggleBreadcrumbs => self.settings.breadcrumbs = !self.settings.breadcrumbs,
            Cmd::GotoSymbol => self.open_palette(PalMode::Symbols, ""),
            Cmd::ShowOutline => {
                self.settings.show_sidebar = true;
                self.side = SideView::Outline;
            }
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
                let (line, block) = ext::comments_for(&syntax).unwrap_or_else(|| edit_ops::comment_tokens(&syntax));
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
            Cmd::ToggleDevices => {
                self.settings.show_devices = !self.settings.show_devices;
            }
            Cmd::DevicesStop => self.devices.stop_run(),
            Cmd::ToggleClaude => {
                self.settings.show_claude = !self.settings.show_claude;
                self.claude.focus_input = self.settings.show_claude;
            }
            Cmd::ClaudeNewChat => {
                self.settings.show_claude = true;
                self.claude.new_chat();
            }
            Cmd::ClaudeAddSelection => {
                self.settings.show_claude = true;
                if let (Some(i), Some(sel)) = (self.active(), self.selected_text(ctx)) {
                    let lang = self.docs[i].syntax.to_lowercase();
                    let lang = lang.split_whitespace().next().unwrap_or("").to_string();
                    self.claude.add_to_prompt(&format!("```{lang}\n{}\n```\n", sel.trim_end_matches('\n')));
                } else {
                    self.claude.focus_input = true;
                }
            }
            Cmd::ClaudeSetPath => {
                if let Some(f) = rfd::FileDialog::new().set_title("Choose the claude program").pick_file() {
                    let p = f.display().to_string();
                    self.settings.claude_path = Some(p.clone());
                    self.claude.claude_path = Some(p);
                    self.notify("Claude Code path saved");
                }
            }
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
            Cmd::GoLive => {
                let file = self.active().and_then(|i| self.docs[i].path.clone());
                self.go_live(file);
            }
            Cmd::OpenLiveRoot => self.go_live(None),
            Cmd::StopLive => {
                if self.live.take().is_some() {
                    self.notify("Live Server stopped");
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
            Cmd::BuildFeature => self.forge.show(&self.settings),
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
                    if let Some(n) = ctx.data(|m| m.get_temp::<usize>(a.with("undo-limit"))) {
                        ctx.data_mut(|m| m.insert_temp(b.with("undo-limit"), n));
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
            Cmd::Fold | Cmd::Unfold | Cmd::ToggleFold | Cmd::FoldAll | Cmd::UnfoldAll => self.fold_cmd(cmd, ctx),
            Cmd::ExpandSelection | Cmd::ShrinkSelection => self.select_cmd(cmd == Cmd::ExpandSelection, ctx),
            Cmd::AddNextOccurrence | Cmd::SelectAllOccurrences | Cmd::AddCursorAbove | Cmd::AddCursorBelow | Cmd::CursorsAtLineEnds | Cmd::UndoCursor => {
                self.cursor_cmd(cmd, ctx)
            }
        }
    }

    // -------------------------------------------------------------- folding & selection

    /// Multi-cursor commands: Cmd+D, select all occurrences, cursors above/below, …
    fn cursor_cmd(&mut self, cmd: Cmd, ctx: &egui::Context) {
        let Some(i) = self.active() else { return };
        let view = self.view_id(self.layout.focused, i);
        let d = &mut self.docs[i];
        let cur = load_cursors(ctx, view, &d.text);
        let next = match cmd {
            Cmd::AddNextOccurrence => multi_cursor::select_next(&d.text, &cur),
            Cmd::SelectAllOccurrences => multi_cursor::select_all(&d.text, &cur),
            Cmd::AddCursorAbove | Cmd::AddCursorBelow => Some(multi_cursor::add_vertical(&d.text, &cur, cmd == Cmd::AddCursorAbove)),
            Cmd::CursorsAtLineEnds => Some(multi_cursor::line_ends(&d.text, &cur)),
            Cmd::UndoCursor if cur.len() > 1 => {
                let mut c = cur.clone();
                c.sels.pop();
                Some(c)
            }
            _ => None,
        };
        let Some(next) = next else { return };
        let p = next.primary();
        // The jump moves the primary cursor, scrolls to it and opens folds around it.
        d.jump = Some((p.anchor, p.head));
        store_cursors(ctx, view, &d.text, next, false);
    }

    fn fold_cmd(&mut self, cmd: Cmd, ctx: &egui::Context) {
        let Some(i) = self.active() else { return };
        let line = self.layout.focused().cursor.0.saturating_sub(1);
        let d = &mut self.docs[i];
        let f = &mut d.folds;
        // The innermost region holding the cursor line, header included.
        let innermost = |f: &Folds, want_folded: Option<bool>| {
            f.ranges
                .iter()
                .filter(|r| r.start <= line && line <= r.end)
                .filter(|r| want_folded.map(|w| f.folded.contains(&r.start) == w).unwrap_or(true))
                .max_by_key(|r| r.start)
                .copied()
        };
        match cmd {
            Cmd::Fold => {
                if let Some(r) = innermost(f, Some(false)) {
                    f.folded.insert(r.start);
                    // Keep the cursor on a visible line.
                    if line != r.start {
                        let at = edit_ops::line_start_char(&d.text, r.start + 1);
                        d.jump = Some((at, at));
                    }
                }
            }
            Cmd::Unfold => {
                if let Some(r) = f.range_at(line).filter(|r| f.folded.contains(&r.start)).or_else(|| innermost(f, Some(true))) {
                    f.folded.remove(&r.start);
                }
            }
            Cmd::ToggleFold => {
                if let Some(r) = f.range_at(line).or_else(|| innermost(f, None)) {
                    if !f.folded.remove(&r.start) {
                        f.folded.insert(r.start);
                    }
                }
            }
            Cmd::FoldAll => {
                f.folded = f.ranges.iter().map(|r| r.start).collect();
                if let Some(r) = f.ranges.iter().filter(|r| r.start < line && line <= r.end).min_by_key(|r| r.start) {
                    let at = edit_ops::line_start_char(&d.text, r.start + 1);
                    d.jump = Some((at, at));
                }
            }
            Cmd::UnfoldAll => f.folded.clear(),
            _ => {}
        }
        if f.ranges.is_empty() && matches!(cmd, Cmd::Fold | Cmd::ToggleFold | Cmd::FoldAll) {
            self.notify("Nothing to fold here yet");
        }
        ctx.request_repaint();
    }

    fn select_cmd(&mut self, expand: bool, ctx: &egui::Context) {
        let Some(i) = self.active() else { return };
        let unit = self.settings.tab_size;
        let sel = TextEditStateExt::selection(ctx, self.view_id(self.layout.focused, i));
        let d = &mut self.docs[i];
        if d.sel_last != Some(sel) {
            d.sel_stack.clear();
        }
        if expand {
            let lang = Lang::detect(d.path.as_deref(), &d.syntax);
            let tree = lang.and_then(|l| syntax_tree::parse(l, &d.text));
            if let Some(next) = syntax_tree::expand_selection(tree.as_ref(), &d.text, sel, unit) {
                d.sel_stack.push(sel);
                d.sel_last = Some(next);
                d.jump = Some(next);
            }
        } else if let Some(prev) = d.sel_stack.pop() {
            d.sel_last = Some(prev);
            d.jump = Some(prev);
        } else if sel.0 != sel.1 {
            // Nothing to go back to: collapse to the cursor.
            d.sel_last = None;
            d.jump = Some((sel.1, sel.1));
        }
    }

    /// Keep fold ranges current: pick up results and start a job when the text changed.
    fn update_folds(&mut self, ctx: &egui::Context) {
        let results = self.folding.poll();
        for r in results {
            if let Some(d) = self.docs.iter_mut().find(|d| d.id.value() == r.doc) {
                if d.folds.pending == r.key {
                    d.folds.pending = 0;
                }
                if hash_text(&d.text) == r.key {
                    // Files without a grammar keep what the language server sent.
                    if !r.symbols.is_empty() || outline::has_local_symbols(Lang::detect(d.path.as_deref(), &d.syntax), d.path.as_deref(), &d.syntax) {
                        d.outline.symbols = r.symbols;
                        d.outline.lines = d.text.split('\n').count();
                    }
                    let f = &mut d.folds;
                    f.ranges = r.ranges;
                    f.key = r.key;
                    f.lines = d.text.split('\n').count();
                    let starts: std::collections::HashSet<usize> = f.ranges.iter().map(|r| r.start).collect();
                    f.folded.retain(|s| starts.contains(s));
                }
            }
        }
        // Every pane's visible file keeps its fold ranges current.
        let mut shown: Vec<usize> = self.layout.groups.iter().filter_map(|g| g.active).collect();
        shown.sort_unstable();
        shown.dedup();
        let now = ctx.input(|i| i.time);
        let tab = self.settings.tab_size;
        for i in shown {
        let Some(d) = self.docs.get_mut(i) else { continue };
        let key = hash_text(&d.text);
        // No grammar for this file: ask the language server for the outline instead.
        if self.settings.lsp && d.outline.lsp_key != key && now - d.last_edit > 0.4 {
            if let Some(p) = d.path.as_deref() {
                if !outline::has_local_symbols(Lang::detect(Some(p), &d.syntax), Some(p), &d.syntax) && self.lsp.attached(p) && self.lsp.document_symbols(p, key) {
                    d.outline.lsp_key = key;
                }
            }
        }
        if key != d.folds.key && d.folds.pending != key {
            if now - d.last_edit < 0.15 && d.folds.key != 0 {
                ctx.request_repaint_after(std::time::Duration::from_millis(160));
                continue;
            }
            d.folds.pending = key;
            let lang = Lang::detect(d.path.as_deref(), &d.syntax);
            self.folding.submit(syntax_tree::FoldJob { doc: d.id.value(), key, lang, text: d.text.clone(), tab_size: tab, path: d.path.clone(), syntax: d.syntax.clone() }, ctx);
        }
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
                                if let Some(t) = d.path.as_ref().and_then(|p| rfs::read_to_string(p).ok()) {
                                    let t = t.replace("\r\n", "\n");
                                    if t != d.text { d.saved = Saved::of(&t); d.text = t; }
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
        if let Some(p) = open.filter(|p| rfs::is_file(p)) {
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
    // -------------------------------------------------------------- extensions

    /// Grammar name and LSP language id of the active file.
    fn active_language(&self) -> (String, Option<&'static str>) {
        let Some(i) = self.active() else { return (String::new(), None) };
        let d = &self.docs[i];
        let lang = d.path.as_deref().and_then(|p| lsp::language_id(p, &d.syntax));
        (d.syntax.clone(), lang)
    }

    /// Extension snippets for a document, as completion items.
    fn snippet_items(&self, i: usize) -> Vec<lsp::CompletionItem> {
        let d = &self.docs[i];
        let lang = d.path.as_deref().and_then(|p| lsp::language_id(p, &d.syntax));
        self.ext
            .snippets_for(&d.syntax, lang)
            .into_iter()
            .map(|s| lsp::CompletionItem {
                label: s.prefix.clone(),
                detail: if s.description.is_empty() { s.name.clone() } else { s.description.clone() },
                kind: 15,
                filter: s.prefix.clone(),
                sort: format!("~{}", s.prefix),
                insert: s.body.clone(),
                snippet: true,
                edit: None,
                additional: vec![],
                preselect: false,
            })
            .collect()
    }

    /// Read the extensions folder again and rebuild everything that depends on it.
    fn reload_extensions(&mut self) {
        self.ext = Registry::load(&self.settings.disabled_extensions);
        self.hl = Highlighting::with_extensions(&self.ext.grammar_files, &self.ext.theme_files);
        for d in &mut self.docs {
            if d.path.is_some() {
                d.syntax = self.hl.detect(d.path.as_deref(), &d.text);
            } else if self.hl.syntaxes.find_syntax_by_name(&d.syntax).is_none() {
                d.syntax = "Plain Text".into();
            }
            d.hl = DocHighlight::default();
            d.minimap.clear();
        }
        self.theme_applied.clear();
        self.completion = None;
        if self.settings.lsp {
            self.lsp.restart();
        }
    }

    /// Run an extension's command, by index into `Registry::commands`.
    fn run_ext(&mut self, k: usize, ctx: &egui::Context) {
        let Some(c) = self.ext.commands.get(k).cloned() else { return };
        let active = self.active();
        if c.cmd.save {
            if let Some(i) = active.filter(|i| self.docs[*i].path.is_some() && self.docs[*i].dirty()) {
                self.save(i, false);
            }
        }
        let mut vars = ext::Vars { workspace: self.ws.as_ref().map(|w| w.root.clone()), ..Default::default() };
        let mut sel = (0, 0);
        if let Some(i) = active {
            let d = &self.docs[i];
            let s = TextEditStateExt::selection(ctx, self.view_id(self.layout.focused, i));
            sel = (s.0.min(s.1), s.0.max(s.1));
            vars.file = d.path.clone();
            vars.line = edit_ops::line_col(&d.text, s.1).0;
            vars.selected = d.text.chars().skip(sel.0).take(sel.1 - sel.0).collect();
        }
        let line = ext::expand(&c.cmd.run, &vars, &c.ext_dir);
        let cwd = ext::cwd_for(&c.cmd, &vars).or_else(|| self.terminal_cwd());
        use ext::Output;
        if c.cmd.output == Output::Terminal {
            self.term.run_command(&line, cwd.as_deref(), ctx);
            return;
        }
        let needs_doc = matches!(c.cmd.output, Output::ReplaceSelection | Output::ReplaceDocument | Output::Insert);
        let Some(i) = active.or(if needs_doc { None } else { Some(usize::MAX) }) else {
            self.notify("Open a file first");
            return;
        };
        let (input, hash, path) = match self.docs.get(i) {
            Some(d) => {
                // Stdin gets the selection, or the whole file when nothing is selected.
                let input = if c.cmd.output == Output::ReplaceDocument || sel.0 == sel.1 { d.text.clone() } else { vars.selected.clone() };
                (input, text_hash(&d.text), d.path.clone())
            }
            None => (String::new(), 0, None),
        };
        let rx = ext::run_captured(c.cmd.title.clone(), line, cwd, input, c.cmd.output, ctx.clone());
        self.ext_jobs.push(ExtJob { rx, doc: i, path, hash, sel });
    }

    /// Apply what finished extension commands and installs sent back.
    fn poll_extensions(&mut self, _ctx: &egui::Context) {
        use ext::Output;
        let mut done = vec![];
        self.ext_jobs.retain(|j| match j.rx.try_recv() {
            Ok(r) => {
                done.push((r, j.doc, j.path.clone(), j.hash, j.sel));
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(_) => false,
        });
        for (r, i, path, hash, sel) in done {
            let out = match r.result {
                Ok(o) => o,
                Err(e) => {
                    self.modal = Some(Modal::Message(format!("{}\n\n{e}", r.title)));
                    continue;
                }
            };
            match r.output {
                Output::Message => {
                    let t = out.trim();
                    if t.is_empty() {
                        self.notify(format!("{}: done", r.title));
                    } else if !t.contains('\n') && t.chars().count() <= 100 {
                        self.notify(t.to_string());
                    } else {
                        self.modal = Some(Modal::Message(t.to_string()));
                    }
                }
                Output::NewFile => {
                    self.new_untitled();
                    if let Some(j) = self.active() {
                        self.docs[j].text = out;
                        self.docs[j].jump = Some((0, 0));
                    }
                }
                Output::ReplaceSelection | Output::ReplaceDocument | Output::Insert => {
                    let ok = self.docs.get(i).map(|d| d.path == path && text_hash(&d.text) == hash).unwrap_or(false);
                    if !ok {
                        self.notify(format!("{}: the file changed while it ran, so its output wasn't applied", r.title));
                        continue;
                    }
                    let d = &mut self.docs[i];
                    let (a, b) = match r.output {
                        Output::Insert => (sel.1, sel.1),
                        Output::ReplaceSelection if sel.0 != sel.1 => sel,
                        _ => (0, d.text.chars().count()),
                    };
                    let replaced: String = d.text.chars().skip(a).take(b - a).collect();
                    let mut new = out;
                    // `sort`, `jq` & co. end with a newline: keep the line structure the selection had.
                    if !replaced.ends_with('\n') && new.ends_with('\n') && (b - a < d.text.chars().count() || r.output == Output::Insert) {
                        new.pop();
                        if new.ends_with('\r') {
                            new.pop();
                        }
                    }
                    if new == replaced {
                        self.notify(format!("{}: no changes", r.title));
                        continue;
                    }
                    let (ba, bb) = (edit_ops::char_to_byte(&d.text, a), edit_ops::char_to_byte(&d.text, b));
                    let n = new.chars().count();
                    d.text.replace_range(ba..bb, &new);
                    d.last_edit = 0.0;
                    d.jump = Some(if r.output == Output::Insert { (a + n, a + n) } else if b - a < d.text.chars().count() && sel.0 != sel.1 { (a, a + n) } else { (sel.1.min(d.text.chars().count()), sel.1.min(d.text.chars().count())) });
                }
                Output::Terminal => {}
            }
        }
        if let Some(rx) = &self.ext_install {
            match rx.try_recv() {
                Ok(Ok(name)) => {
                    self.ext_install = None;
                    self.reload_extensions();
                    self.notify(format!("Installed {name}"));
                }
                Ok(Err(e)) => {
                    self.ext_install = None;
                    self.modal = Some(Modal::Message(e));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(_) => self.ext_install = None,
            }
        }
    }

    fn extensions_ui(&mut self, ui: &mut Ui, accent: Color32) {
        ui.horizontal(|ui| {
            let n = self.ext.list.len();
            ui.label(RichText::new(if n == 1 { "1 installed".to_string() } else { format!("{n} installed") }).size(12.0).weak());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::small(ui, Icon::Refresh, "Reload extensions").clicked() {
                    self.pending_cmds.push(Cmd::ReloadExtensions);
                }
                if icons::small(ui, Icon::Folder, "Open the extensions folder").clicked() {
                    self.pending_cmds.push(Cmd::OpenExtensionsFolder);
                }
                if icons::small(ui, Icon::Plus, "Create a new extension").clicked() {
                    self.pending_cmds.push(Cmd::NewExtension);
                }
            });
        });
        ui.horizontal(|ui| {
            if ui.small_button("Install from folder…").clicked() {
                self.pending_cmds.push(Cmd::InstallExtensionFolder);
            }
            if ui.small_button("From Git URL…").clicked() {
                self.pending_cmds.push(Cmd::InstallExtensionGit);
            }
        });
        if self.ext_install.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Installing…").small());
            });
        }
        ui.add_space(4.0);
        if self.ext.list.len() > 4 {
            ui.add(TextEdit::singleline(&mut self.ext_filter).hint_text("Filter installed extensions").desired_width(f32::INFINITY));
            ui.add_space(4.0);
        }
        let warn = severity_color(2);
        for p in &self.hl.problems {
            ui.colored_label(warn, RichText::new(p).small());
        }
        if self.ext.list.is_empty() {
            ui.add_space(10.0);
            ui.label("No extensions yet.");
            ui.add_space(4.0);
            ui.label(RichText::new("Extensions add languages, grammars, color themes, snippets, language servers and commands without changing Polyglot. Create one to see how they work, or install one from a folder or a Git repository.").small().weak());
            if let Some(dir) = ext::extensions_dir() {
                ui.add_space(6.0);
                ui.label(RichText::new(dir.display().to_string()).small().monospace().weak());
            }
            return;
        }
        let filter = self.ext_filter.trim().to_lowercase();
        let mut toggle: Option<(String, bool)> = None;
        let mut open_card: Option<Option<String>> = None;
        let mut uninstall: Option<(PathBuf, String)> = None;
        let mut open_file: Option<PathBuf> = None;
        let mut run: Option<usize> = None;
        let mut themes = false;
        let card_bg = ui.visuals().faint_bg_color;
        ScrollArea::vertical().auto_shrink(false).id_salt("extensions").show(ui, |ui| {
            for e in &self.ext.list {
                let m = &e.manifest;
                if !filter.is_empty() && !format!("{} {} {}", m.name, m.id, m.description).to_lowercase().contains(&filter) {
                    continue;
                }
                let is_open = self.ext_open.as_deref() == Some(e.id());
                let broken = !e.enabled && !self.settings.disabled_extensions.iter().any(|d| d == e.id());
                let resp = egui::Frame::new().fill(card_bg).corner_radius(10.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let name_color = if e.enabled { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.55) };
                        ui.label(RichText::new(&m.name).strong().color(name_color));
                        if !m.version.is_empty() {
                            ui.label(RichText::new(format!("v{}", m.version)).small().weak());
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mut on = e.enabled;
                            let r = ui.add_enabled(!broken, egui::Checkbox::without_text(&mut on));
                            let r = r.on_hover_text(if broken { "Fix the problems below, then reload" } else if e.enabled { "Turn off" } else { "Turn on" });
                            if r.changed() {
                                toggle = Some((e.id().to_string(), on));
                            }
                        });
                    });
                    if !m.description.is_empty() {
                        ui.label(RichText::new(&m.description).small());
                    }
                    ui.label(RichText::new(e.summary()).small().color(if e.enabled { accent } else { ui.visuals().weak_text_color() }));
                    for p in &e.problems {
                        ui.colored_label(warn, RichText::new(p).small());
                    }
                    if is_open {
                        ui.add_space(4.0);
                        let c = &m.contributes;
                        if !m.author.is_empty() {
                            ui.label(RichText::new(format!("by {}", m.author)).small().weak());
                        }
                        for l in &c.languages {
                            let exts: Vec<String> = l.extensions.iter().map(|x| format!(".{}", x.trim_start_matches('.'))).chain(l.filenames.iter().cloned()).collect();
                            let name = if l.name.is_empty() { &l.id } else { &l.name };
                            ui.label(RichText::new(format!("Language  {name}  {}", exts.join(" "))).small());
                        }
                        for s in &c.language_servers {
                            let found = ext::server_for(s.languages.first().map(String::as_str).unwrap_or("")).is_some();
                            ui.label(RichText::new(format!("Server  {} {}  for {}", s.command, s.args.join(" "), s.languages.join(", "))).small()).on_hover_text(if found { "Starts when you open a matching file" } else { "" });
                        }
                        for (k, cmd) in self.ext.commands.iter().enumerate().filter(|(_, x)| x.ext_dir == e.dir) {
                            let key = cmd.shortcut.map(|s| ui.ctx().format_shortcut(&s)).unwrap_or_default();
                            if ui.link(RichText::new(format!("▶ {}  {key}", cmd.cmd.title)).small()).on_hover_text(&cmd.cmd.run).clicked() {
                                run = Some(k);
                            }
                        }
                        if !c.themes.is_empty() && ui.link(RichText::new("Pick a color theme…").small()).clicked() {
                            themes = true;
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.small_button("Edit manifest").clicked() {
                                open_file = Some(e.dir.join(ext::MANIFEST));
                            }
                            if ui.small_button("Uninstall").clicked() {
                                uninstall = Some((e.dir.clone(), m.name.clone()));
                            }
                        });
                    }
                });
                let click = ui.interact(resp.response.rect, Id::new(("ext-card", e.id())), Sense::click());
                if click.clicked() {
                    open_card = Some(if is_open { None } else { Some(e.id().to_string()) });
                }
                ui.add_space(6.0);
            }
        });
        if let Some(o) = open_card {
            self.ext_open = o;
        }
        if let Some((id, on)) = toggle {
            self.settings.disabled_extensions.retain(|d| *d != id);
            if !on {
                self.settings.disabled_extensions.push(id);
            }
            self.reload_extensions();
        }
        if let Some((dir, name)) = uninstall {
            self.modal = Some(Modal::ConfirmUninstall(dir, name));
        }
        if let Some(p) = open_file {
            self.open_file(&p);
        }
        if let Some(k) = run {
            self.run_ext(k, ui.ctx());
        }
        if themes {
            self.pending_cmds.push(Cmd::PickTheme);
        }
    }

    fn terminal_cwd(&self) -> Option<PathBuf> {
        self.ws.as_ref().map(|w| w.root.clone())
            .or_else(|| self.active().and_then(|i| self.docs[i].path.as_ref()?.parent().map(Path::to_path_buf)))
            .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from))
    }

    fn target_dir(&self) -> Option<PathBuf> {
        let ws = self.ws.as_ref()?;
        Some(match &self.selected {
            Some(p) if rfs::is_dir(p) => p.clone(),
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

    /// The active file and selection (1-based line numbers), for the Claude Code panel.
    fn editor_context(&self, ctx: &egui::Context) -> claude::EditorContext {
        let root = self.ws.as_ref().map(|w| w.root.clone());
        let Some(i) = self.active() else { return claude::EditorContext { root, file: None, selection: None } };
        let d = &self.docs[i];
        let (a, b) = TextEditStateExt::selection(ctx, self.view_id(self.layout.focused, i));
        let selection = (a != b).then(|| {
            let (a, b) = (a.min(b), a.max(b));
            let line_of = |c: usize| d.text.chars().take(c).filter(|ch| *ch == '\n').count() + 1;
            let text: String = d.text.chars().skip(a).take(b - a).collect();
            (line_of(a), line_of(b.saturating_sub(1).max(a)), text)
        });
        claude::EditorContext { root, file: d.path.clone(), selection }
    }

    fn claude_actions(&mut self, actions: Vec<claude::Action>) {
        for a in actions {
            match a {
                claude::Action::OpenFile(p) => {
                    self.open_file(&p);
                }
                claude::Action::FilesChanged => self.reload_changed_files(),
            }
        }
    }

    /// Pick up edits made outside the editor (by Claude Code): reload open files that have no
    /// unsaved changes, warn about ones that do, and refresh the file tree.
    fn reload_changed_files(&mut self) {
        let mut conflicts = vec![];
        for d in &mut self.docs {
            let Some(p) = &d.path else { continue };
            let Ok(raw) = rfs::read_to_string(p) else { continue };
            let text = if raw.contains("\r\n") { raw.replace("\r\n", "\n") } else { raw };
            if text == d.text {
                continue;
            }
            let on_disk = Saved::of(&text);
            if !d.dirty() {
                d.saved = on_disk;
                d.text = text;
            } else if on_disk != d.saved {
                conflicts.push(d.title.clone());
            }
        }
        if !conflicts.is_empty() {
            self.notify(format!("Changed on disk but you have unsaved edits: {}", conflicts.join(", ")));
        }
        if let Some(ws) = &mut self.ws {
            ws.refresh();
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.modal.is_some() {
            return;
        }
        let palette_open = self.palette.is_some();
        // While the terminal has the keyboard, keys belong to the shell: only the palette, the
        // terminal's own shortcuts and (on macOS) Cmd shortcuts still reach the editor.
        let in_term = self.term.open && self.term.focused;
        // The settings screen takes keys while it's open (and all of them while recording a shortcut).
        if let Some(sc) = &self.settings_screen {
            if sc.recording.is_some() {
                return;
            }
        }
        let settings_open = self.settings_screen.is_some();
        let fold_rebound = ["Fold", "Unfold"].iter().any(|k| self.settings.keybindings.contains_key(*k));
        let mut fired = None;
        let mut fired_ext = None;
        let (grammar, lang) = self.active_language();
        ctx.input_mut(|i| {
            for (cmd, shortcut) in &self.keymap {
                {
                    let s = shortcut;
                    if settings_open && !matches!(cmd, Cmd::OpenSettings | Cmd::OpenKeybindings | Cmd::Quit) {
                        continue;
                    }
                    if palette_open && !matches!(cmd, Cmd::Palette | Cmd::QuickOpen) {
                        continue;
                    }
                    let term_cmd = matches!(cmd, Cmd::Palette | Cmd::QuickOpen | Cmd::ToggleTerminal | Cmd::NewTerminal);
                    if in_term && !term_cmd && !(cfg!(target_os = "macos") && s.modifiers.mac_cmd) {
                        continue;
                    }
                    if i.consume_shortcut(s) {
                        fired = Some(*cmd);
                        // On macOS, Option+letter also types a character (Option+Shift+F is "Ï").
                        if s.modifiers.alt {
                            i.events.retain(|e| !matches!(e, egui::Event::Text(_)));
                        }
                        break;
                    }
                }
            }
            // Extension shortcuts come after the built-in ones, so they can't take over a built-in key.
            if fired.is_none() && fired_ext.is_none() && !palette_open && !in_term {
                let (grammar, lang) = (grammar.as_str(), lang);
                for (k, c) in self.ext.commands.iter().enumerate() {
                    if let Some(s) = &c.shortcut {
                        if Registry::applies(&c.cmd, grammar, lang) && i.consume_shortcut(s) {
                            fired_ext = Some(k);
                            break;
                        }
                    }
                }
            }
            // Tab / Shift+Tab with a multi-line selection indent the block (handled before the TextEdit sees it).
            // With Shift held, [ and ] arrive as { and } on most layouts.
            if fired.is_none() && FOLD_MODS.shift && !palette_open && !settings_open && !fold_rebound {
                if i.consume_key(FOLD_MODS, Key::OpenCurlyBracket) {
                    fired = Some(Cmd::Fold);
                } else if i.consume_key(FOLD_MODS, Key::CloseCurlyBracket) {
                    fired = Some(Cmd::Unfold);
                }
            }
        });
        if let Some(c) = fired {
            self.run(c, ctx);
        }
        if let Some(k) = fired_ext {
            self.run_ext(k, ctx);
        }
        // Chord-free extras: Ctrl+K Ctrl+T style chords are replaced by palette entries.
    }

    // -------------------------------------------------------------- palette

    fn open_palette(&mut self, mode: PalMode, query: &str) {
        self.palette = Some(Palette { mode, query: query.into(), sel: 0, items: vec![], last_query: None, focus: true });
    }

    fn palette_items(&mut self, ctx: &egui::Context) {
        let (grammar, lang) = self.active_language();
        let Some(p) = &mut self.palette else { return };
        // Typing ">" in quick open switches to commands, like VS Code; ":" goes to a line.
        if p.mode == PalMode::Files && p.query.starts_with('>') {
            p.mode = PalMode::Commands;
            p.query = p.query[1..].to_string();
            p.last_query = None;
        }
        if p.mode == PalMode::Files && p.query.starts_with('@') {
            p.mode = PalMode::Symbols;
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
                    let recent: Vec<&PathBuf> = self.settings.recent.iter().filter(|r| r.starts_with(&ws.root) && rfs::is_file(r)).collect();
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
                for (cmd, label, _) in COMMANDS {
                    if let Some((score, m)) = fuzzy(&q, label) {
                        let hint = self.keymap.iter().find(|k| k.0 == *cmd).map(|k| ctx.format_shortcut(&k.1)).unwrap_or_default();
                        items.push((score, item(label.to_string(), String::new(), hint, m, PalAction::Run(*cmd))));
                    }
                }
                for (k, c) in self.ext.commands.iter().enumerate() {
                    if !Registry::applies(&c.cmd, &grammar, lang) {
                        continue;
                    }
                    if let Some((score, m)) = fuzzy(&q, &c.cmd.title) {
                        let hint = c.shortcut.map(|s| ctx.format_shortcut(&s)).unwrap_or_default();
                        items.push((score, item(c.cmd.title.clone(), c.ext_name.clone(), hint, m, PalAction::RunExt(k))));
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
            PalMode::Symbols => {
                if let Some(i) = self.layout.focused().active {
                    let syms = &self.docs[i].outline.symbols;
                    let cur = outline::chain_at(syms, self.layout.focused().cursor.0.saturating_sub(1)).last().copied();
                    for (k, s) in syms.iter().enumerate() {
                        if let Some((score, m)) = fuzzy(&q, &s.name) {
                            let indent = if q.is_empty() { "  ".repeat(s.depth as usize) } else { String::new() };
                            let shift = indent.chars().count();
                            let detail = if q.is_empty() { String::new() } else { outline::container_path(syms, k) };
                            let hint = if Some(k) == cur && q.is_empty() { "current".to_string() } else { format!("{}  {}", s.kind.badge(), s.kind.label()) };
                            items.push((score, item(format!("{indent}{}", s.name), detail, hint, m.into_iter().map(|x| x + shift).collect(), PalAction::Symbol(s.line, s.col))));
                        }
                    }
                    if items.is_empty() && q.is_empty() {
                        items.push((0, item("No symbols found in this file".into(), String::new(), String::new(), vec![], PalAction::None)));
                    }
                }
            }
            PalMode::TabSize => {
                for n in [2, 3, 4, 6, 8] {
                    let hint = if n == self.settings.tab_size { "current".into() } else { String::new() };
                    items.push((0, item(format!("{n}"), "spaces per indent".into(), hint, vec![], PalAction::TabSize(n))));
                }
            }
            PalMode::Servers => {
                let running = self.lsp.running();
                for (lang, spec, known) in self.lsp.report() {
                    let (detail, hint) = match &spec {
                        Some(s) => {
                            let on = running.iter().any(|r| r.0 == s.name);
                            (s.cmd.display().to_string(), if on { "running".to_string() } else { "installed".to_string() })
                        }
                        None if known.is_empty() => continue,
                        None => (format!("not installed · install {}", known.join(" or ")), String::new()),
                    };
                    let label = match &spec { Some(s) => format!("{lang}  ·  {}", s.name), None => lang.to_string() };
                    if let Some((score, m)) = fuzzy(&q, &label) {
                        items.push((score + if spec.is_some() { 1000 } else { 0 }, item(label, detail, hint, m, PalAction::None)));
                    }
                }
                if q.is_empty() {
                    items.sort_by(|a, b| b.0.cmp(&a.0));
                }
            }
            PalMode::DebugConfigs => {
                let mut names = vec![debug_ui::CURRENT_FILE.to_string()];
                if let Some(root) = self.ws.as_ref().map(|w| w.root.clone()) {
                    names.extend(debugger::load_configs(&root).0.iter().filter_map(|c| c.get("name").and_then(|n| n.as_str()).map(str::to_string)));
                }
                for n in names {
                    if let Some((score, m)) = fuzzy(&q, &n) {
                        let detail = if n == debug_ui::CURRENT_FILE { "the open file".to_string() } else { "launch.json".into() };
                        items.push((score, item(n.clone(), detail, String::new(), m, PalAction::Debug(n))));
                    }
                }
            }
            PalMode::Debuggers => {
                for (lang, res) in debugger::report() {
                    let (detail, hint) = match res { Ok(a) => (a, "installed".to_string()), Err(e) => (e, String::new()) };
                    if let Some((score, m)) = fuzzy(&q, lang) {
                        items.push((score, item(lang.to_string(), detail, hint, m, PalAction::None)));
                    }
                }
            }
            PalMode::Info { shortcuts } => {
                if *shortcuts {
                    for (cmd, label, _) in COMMANDS {
                        let shortcut = self.keymap.iter().find(|k| k.0 == *cmd).map(|k| k.1);
                        if let (Some(s), Some((score, m))) = (&shortcut, fuzzy(&q, label)) {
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
            PalMode::Files => "Search files by name (type > for commands, @ for symbols, : for a line)",
            PalMode::Commands => "Type the name of a command to run",
            PalMode::Themes { .. } => "Select Color Theme (Up/Down to preview)",
            PalMode::Languages => "Select Language Mode",
            PalMode::GotoLine => "Type a line number, optionally :column",
            PalMode::TabSize => "Select Tab Size",
            PalMode::Info { shortcuts: true } => "Keyboard shortcuts (type to filter)",
            PalMode::Info { shortcuts: false } => "Languages with syntax highlighting (type to filter)",
            PalMode::Servers => "Language servers found on this computer (type to filter)",
            PalMode::DebugConfigs => "Pick a debug configuration to start",
            PalMode::Debuggers => "Debug adapters found on this computer",
            PalMode::Symbols => "Go to a symbol in this file",
        };
        let mut clicked_outside = false;
        let resp = egui::Area::new(Id::new("palette"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(screen.center().x - width / 2.0, screen.top() + 44.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).inner_margin(6.0).show(ui, |ui| {
                    ui.set_width(width);
                    let prefix = match p.mode { PalMode::Commands => ">", PalMode::GotoLine => ":", PalMode::Symbols => "@", _ => "" };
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
                        if p.query.is_empty() && matches!(p.mode, PalMode::Commands | PalMode::Symbols) && ui.input(|i| i.key_pressed(Key::Backspace)) {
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
                Some(PalAction::RunExt(k)) => self.run_ext(k, ctx),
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
                Some(PalAction::Debug(name)) => {
                    self.settings.debug_config = Some(name);
                    if self.debug.active() {
                        self.debug.stop();
                    }
                    self.debug_start(ctx);
                }
                Some(PalAction::Symbol(l, c)) => {
                    if let Some(i) = self.active() {
                        self.goto_line_col(i, l, c);
                    }
                }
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
                if ui.button("Connect to SSH Host…").clicked() {
                    self.pending_cmds.push(Cmd::ConnectSsh);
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
                    let dir = match &self.selected { Some(p) if rfs::is_dir(p) => p.clone(), Some(p) => p.parent().unwrap_or(&root).to_path_buf(), None => root.clone() };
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
        let mut live_open: Option<PathBuf> = None;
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
            if let Some(e) = &ws.error {
                ui.label(RichText::new(e).color(Color32::from_rgb(235, 110, 100)).size(12.0));
            }
            if rows.is_empty() {
                ui.weak(if ws.indexing() && ws.is_remote() { "Loading…" } else { "This folder is empty." });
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
                    let page = !is_dir && path.extension().and_then(|e| e.to_str()).map(|e| matches!(e.to_ascii_lowercase().as_str(), "html" | "htm" | "php")).unwrap_or(false);
                    if page && ui.button("Open with Live Server").clicked() {
                        live_open = Some(path.clone());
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
        if let Some(p) = live_open {
            self.go_live(Some(p));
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
            } else if let Ok(t) = rfs::read_to_string(&p) {
                n += re.find_iter(&t).count();
                let _ = rfs::write(&p, re.replace_all(&t, rep.as_str()).as_ref());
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
                        let kb = self.shortcut_text(ui.ctx(), Cmd::SplitRight);
                        if icons::small(ui, Icon::SplitRight, &format!("Split Right ({kb})")).clicked() {
                            actions.push(GroupAction::Split(gid, Edge::Right));
                        }
                    });
                });
                tab_bar = Some(r.response.rect);
                ui.add_space(4.0);
            }
            if self.settings.breadcrumbs && self.layout.group(gid).and_then(|g| g.active).is_some() {
                self.breadcrumbs_ui(ui, gid, accent, actions);
                ui.add_space(2.0);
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
        let hit_color = if ui.visuals().dark_mode { Color32::from_rgb(246, 190, 72) } else { Color32::from_rgb(214, 128, 0) };
        // Search hits for the minimap: the find bar's query, else Find in Files results for this file
        let find_q = self.find.as_ref().filter(|f| !f.query.is_empty()).map(|f| (f.query.clone(), f.case));
        let panel_hits: Option<Vec<(usize, usize, usize)>> = match (&find_q, &self.docs[i].path) {
            (None, Some(path)) if self.side == SideView::Search && settings.show_sidebar => self.search.results.iter().find(|r| &r.path == path).map(|r| {
                r.hits.iter().map(|h| (h.line.saturating_sub(1), h.col_char, h.text.get(h.match_start..h.match_end).map(|m| m.chars().count()).unwrap_or(1))).collect()
            }),
            _ => None,
        };
        let ws_root = self.ws.as_ref().map(|w| w.root.clone());
        // Breakpoints (line, enabled, verified, has condition/log) and where the debugger is paused.
        let doc_path = self.docs[i].path.clone();
        let bps: HashMap<usize, (bool, Option<bool>, bool)> = doc_path.as_ref().and_then(|p| self.debug.breakpoints.get(p)).map(|l| {
            l.iter().map(|b| (b.line, (b.enabled, b.verified, !b.condition.is_empty() || !b.log.is_empty()))).collect()
        }).unwrap_or_default();
        let stop_at = doc_path.as_ref().and_then(|p| self.debug.stop_line(p));
        let mut bp_click: Option<usize> = None;
        let mut bp_menu: Option<(usize, u8)> = None;
        let hl = &self.hl;
        let d = &mut self.docs[i];
        let path = d.path.clone();
        let font = FontId::monospace(settings.font_size);
        // Rows in the text are snapped to whole pixels, so the gutter must be too or line numbers drift.
        let ppp = ui.ctx().pixels_per_point();
        let row_h = (ui.fonts_mut(|f| f.row_height(&font)) * ppp).round() / ppp;
        let line_count = d.text.split('\n').count();

        // ---- Vim: keys go to the Vim engine before the text widget sees them.
        let mut vim_moved = false;
        // Several cursors (Cmd+D, Alt+click) are handled by the multi-cursor keys until Esc removes them.
        let vim_on = settings.vim_mode && !has_extra_cursors(ui.ctx(), view, &d.text) && is_focused && self.palette.is_none() && self.modal.is_none() && self.settings_screen.is_none() && ui.memory(|m| m.has_focus(view));
        if vim_on {
            if self.vim_view != Some(view) {
                self.vim.reset();
                self.vim_view = Some(view);
            }
            let completing = self.completion.as_ref().is_some_and(|c| c.doc == view && !c.shown.is_empty());
            let raw_sel = egui::text_edit::TextEditState::load(ui.ctx(), view)
                .and_then(|s| s.cursor.char_range())
                .map(|r| (r.secondary.index.0, r.primary.index.0))
                .unwrap_or((0, 0));
            let page = ((ui.available_height() / row_h) as usize).max(4);
            let env = vim::Env { indent: &unit, page };
            let mut buf: Option<vim::Buf> = None;
            let mut undo = 0i32;
            let vim_state = &mut self.vim;
            let vim_out = &mut self.vim_actions;
            let text = &d.text;
            ui.input_mut(|inp| {
                inp.events.retain(|ev| {
                    let insert = vim_state.mode == vim::Mode::Insert && vim_state.cmdline.is_none();
                    let keys: Vec<vim::VKey> = match ev {
                        egui::Event::Text(t) if !insert => t.chars().map(vim::VKey::Char).collect(),
                        egui::Event::Key { key, pressed: true, modifiers, .. } => match vim_key(*key, *modifiers, insert, completing) {
                            Some(k) => vec![k],
                            None => return true,
                        },
                        _ => return true,
                    };
                    let b = buf.get_or_insert_with(|| vim::Buf::new(text.clone(), raw_sel));
                    for k in keys {
                        for a in vim_state.key(k, b, &env) {
                            match a {
                                vim::Action::Undo => undo -= 1,
                                vim::Action::Redo => undo += 1,
                                a => vim_out.push(a),
                            }
                        }
                    }
                    false
                });
            });
            if let Some(b) = buf {
                let mut st = egui::text_edit::TextEditState::load(ui.ctx(), view).unwrap_or_default();
                let new_range = CCursorRange::two(CCursor::new(b.sel.0), CCursor::new(b.sel.1));
                if b.changed && b.text != d.text {
                    // Separate undo steps for each Vim change, so `u` undoes one `dd` at a time.
                    let old_range = st.cursor.char_range().unwrap_or_default();
                    let mut u = st.undoer();
                    u.add_undo(&(old_range, d.text.clone()));
                    u.add_undo(&(new_range, b.text.clone()));
                    st.set_undoer(u);
                    let old_lines = line_count;
                    d.text = b.text;
                    d.last_edit = ui.input(|i| i.time);
                    let new_lines = d.text.split('\n').count();
                    if new_lines != old_lines {
                        d.folds.shift(cursor_line.saturating_sub(1), new_lines);
                    }
                }
                st.cursor.set_char_range(Some(new_range));
                st.store(ui.ctx(), view);
                vim_moved = true;
            }
            // u / Ctrl+R go through the text widget's own undo history.
            for _ in 0..undo.unsigned_abs() {
                let modifiers = if undo < 0 { Modifiers::COMMAND } else { Modifiers::COMMAND | Modifiers::SHIFT };
                ui.input_mut(|i| i.events.push(egui::Event::Key { key: Key::Z, physical_key: None, pressed: true, repeat: false, modifiers }));
                vim_moved = true;
            }
            if !self.vim_actions.is_empty() || vim_moved {
                ui.ctx().request_repaint();
            }
        }
        let vim_block = settings.vim_mode && self.vim.mode != vim::Mode::Insert;
        let line_count = d.text.split('\n').count();

        // Apply a pending selection (go to line, search result, edit command)
        let mut scroll_to = None;
        // Only the focused pane follows jumps; other views of the same file keep their place.
        if let Some((a, b)) = if is_focused { d.jump.take() } else { None } {
            let mut st = egui::text_edit::TextEditState::load(ui.ctx(), view).unwrap_or_default();
            st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
            st.store(ui.ctx(), view);
            ui.memory_mut(|m| m.request_focus(view));
            let line = edit_ops::line_col(&d.text, b.max(a)).0;
            d.folds.reveal(line - 1);
            scroll_to = Some(line);
        }
        // Folded regions: hidden line spans and the mapping between lines and visual rows.
        let hidden = d.folds.hidden();
        let hidden_total: usize = hidden.iter().map(|(a, b)| b + 1 - a).sum();
        let visual_rows = line_count.saturating_sub(hidden_total).max(1);
        // 0-based line -> 0-based visual row (a hidden line maps to its header's row).
        let row_of = |line: usize| -> usize {
            let mut row = line;
            for &(a, b) in &hidden {
                if a > line { break; }
                row = row.saturating_sub(b.min(line) + 1 - a);
            }
            row
        };
        // 0-based visual row -> 0-based line.
        let line_of_row = |row: usize| -> usize {
            let mut line = row;
            for &(a, b) in &hidden {
                if a > line { break; }
                line += b + 1 - a;
            }
            line
        };

        // Several cursors: keys go to every cursor (before the suggestion list, Tab handling and the TextEdit).
        let focused = ui.memory(|m| m.has_focus(view));
        let multi = has_extra_cursors(ui.ctx(), view, &d.text);
        if multi && focused && is_focused && self.palette.is_none() {
            let first_line = load_cursors(ui.ctx(), view, &d.text).sels.iter().map(|s| s.start()).min().map(|c| edit_ops::line_col(&d.text, c).0).unwrap_or(1);
            if multi_cursor_keys(ui.ctx(), view, &mut d.text, &unit) {
                d.last_edit = ui.input(|i| i.time);
                d.folds.shift(first_line.saturating_sub(1), d.text.split('\n').count());
                self.completion = None;
            }
        }
        let multi = has_extra_cursors(ui.ctx(), view, &d.text);

        // Alt+click adds a cursor, Shift+Alt+drag selects a column (box) of text.
        let pre_primary = primary_sel(ui.ctx(), view);
        let col_id = view.with("column-drag");
        let (press, alt, shift, down, pointer) =
            ui.input(|i| (i.pointer.primary_pressed(), i.modifiers.alt, i.modifiers.shift, i.pointer.primary_down(), i.pointer.interact_pos()));
        let last_geom = ui.ctx().data(|m| m.get_temp::<(egui::Rect, egui::Pos2)>(view.with("text-geom")));
        if press && alt && shift {
            if let (Some(pt), Some((rect, gpos))) = (pointer, last_geom) {
                if rect.contains(pt) {
                    ui.ctx().data_mut(|m| m.insert_temp(col_id, pt - gpos));
                }
            }
        }
        let col_anchor = ui.ctx().data(|m| m.get_temp::<Vec2>(col_id)).filter(|_| down);
        if col_anchor.is_none() {
            ui.ctx().data_mut(|m| m.remove_temp::<Vec2>(col_id));
        }
        let mut col_focus = false;

        // Keys for the suggestion list come before the editor and the Tab handling below.
        let mut take_focus = false;
        let mut accept = None;
        if focused && self.palette.is_none() {
            let mut close = false;
            if let Some(cp) = self.completion.as_mut().filter(|c| c.doc == view && !c.shown.is_empty()) {
                let (down, up, enter, esc) = ui.input_mut(|inp| {
                    (
                        inp.consume_key(Modifiers::NONE, Key::ArrowDown),
                        inp.consume_key(Modifiers::NONE, Key::ArrowUp),
                        inp.consume_key(Modifiers::NONE, Key::Enter) || inp.consume_key(Modifiers::NONE, Key::Tab),
                        inp.consume_key(Modifiers::NONE, Key::Escape),
                    )
                });
                let n = cp.shown.len();
                if down {
                    cp.sel = (cp.sel + 1) % n;
                    cp.scroll = true;
                }
                if up {
                    cp.sel = (cp.sel + n - 1) % n;
                    cp.scroll = true;
                }
                if enter {
                    accept = Some(cp.shown[cp.sel]);
                }
                close = esc;
            }
            if close {
                self.completion = None;
            }
        }
        if let Some(k) = accept {
            if let Some(cp) = self.completion.take() {
                accept_completion(ui.ctx(), d, &cp, k);
            }
        }

        // Tab / Shift+Tab: indent with spaces, block indent for multi-line selections.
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
        let diag_lines: HashMap<u32, u8> = {
            let mut m = HashMap::new();
            if let Some(list) = path.as_ref().and_then(|p| self.lsp.diags.get(p)) {
                for dg in list.iter().filter(|dg| dg.severity <= 2) {
                    let e = m.entry(dg.range.0.line).or_insert(9);
                    *e = (*e).min(dg.severity);
                }
            }
            m
        };
        let prev_len = d.text.len();
        // Files with breakpoints keep the text from before this frame's edit, to move them with it.
        let before_edit = if bps.is_empty() || ui.input(|i| i.events.is_empty()) { None } else { Some(d.text.clone()) };
        let mut scroll = ScrollArea::both().id_salt(view.with("scroll")).auto_shrink(false);
        if let Some(line) = scroll_to {
            let visible = ui.available_height();
            let cur = ui.ctx().data(|m| m.get_temp::<f32>(view.with("offset"))).unwrap_or(0.0);
            let y = row_of(line - 1) as f32 * row_h;
            if y < cur || y > cur + visible - row_h * 3.0 {
                scroll = scroll.vertical_scroll_offset((y - visible / 3.0).max(0.0));
            }
        }
        // A new split starts scrolled where the pane it came from was.
        if let Some(y) = ui.ctx().data_mut(|m| m.remove_temp::<f32>(view.with("init-offset"))) {
            scroll = scroll.vertical_scroll_offset(y);
        }

        // Minimap strip on the right. It reacts to input before the editor is shown,
        // using last frame's scroll geometry, so a drag moves the view in the same frame.
        let full = ui.available_rect_before_wrap();
        let show_minimap = settings.minimap && full.width() > 480.0;
        let mm_rect = egui::Rect::from_min_max(egui::pos2(full.right() - crate::minimap::WIDTH, full.top()), full.right_bottom() - Vec2::new(8.0, 0.0));
        let editor_rect = if show_minimap { full.with_max_x(mm_rect.left()) } else { full };
        let geom_id = view.with("mm_geom");
        let mm = d.minimap.entry(gid).or_default();
        if show_minimap {
            let (view_h, max_offset) = ui.ctx().data(|m| m.get_temp::<(f32, f32)>(geom_id)).unwrap_or((full.height(), 0.0));
            let offset = ui.ctx().data(|m| m.get_temp::<f32>(view.with("offset"))).unwrap_or(0.0);
            if let Some(y) = crate::minimap::interact(ui, mm_rect, view.with("minimap"), mm, offset, view_h, max_offset) {
                scroll = scroll.vertical_scroll_offset(y);
            }
        }
        let out = ui.scope_builder(egui::UiBuilder::new().max_rect(editor_rect), |ui| scroll.show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                // Gutter with line numbers
                let digits = line_count.to_string().len().max(3);
                let char_w = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
                // 18 px on the left for breakpoints.
                let gutter_w = digits as f32 * char_w + 60.0;
                let (gutter_rect, gutter_resp) = ui.allocate_exact_size(Vec2::new(gutter_w, visual_rows as f32 * row_h + 4.0), Sense::click());
                let clip = ui.clip_rect();
                let first = (((clip.top() - gutter_rect.top()) / row_h).floor().max(0.0)) as usize;
                let last = (((clip.bottom() - gutter_rect.top()) / row_h).ceil() as usize + 1).min(visual_rows);
                // The breakpoint column: left of the line numbers.
                let bp_x = gutter_rect.left() + 18.0;
                let in_bp_col = |x: f32| x < gutter_rect.left() + 28.0;
                let hover_bp_row = gutter_resp.hover_pos().filter(|p| in_bp_col(p.x)).map(|p| ((p.y - gutter_rect.top() - 2.0) / row_h).floor().max(0.0) as usize);
                if gutter_resp.secondary_clicked() {
                    if let Some(pos) = gutter_resp.interact_pointer_pos() {
                        let row = ((pos.y - gutter_rect.top() - 2.0) / row_h).floor().max(0.0) as usize;
                        ui.ctx().data_mut(|m| m.insert_temp(view.with("bp-menu-line"), line_of_row(row)));
                    }
                }
                let menu_line = ui.ctx().data(|m| m.get_temp::<usize>(view.with("bp-menu-line")));
                if d.path.is_some() {
                    gutter_resp.context_menu(|ui| {
                        let Some(line) = menu_line else { return };
                        let has = bps.get(&line);
                        ui.label(RichText::new(format!("Line {}", line + 1)).weak());
                        if ui.button(if has.is_some() { "Remove Breakpoint" } else { "Add Breakpoint" }).clicked() {
                            bp_menu = Some((line, 0));
                            ui.close();
                        }
                        if ui.button(if has.map(|b| b.2).unwrap_or(false) { "Edit Condition…" } else { "Add Conditional Breakpoint…" }).clicked() {
                            bp_menu = Some((line, 1));
                            ui.close();
                        }
                        if ui.button("Add Logpoint…").clicked() {
                            bp_menu = Some((line, 2));
                            ui.close();
                        }
                        if let Some(b) = has {
                            if ui.button(if b.0 { "Disable Breakpoint" } else { "Enable Breakpoint" }).clicked() {
                                bp_menu = Some((line, 3));
                                ui.close();
                            }
                        }
                    });
                }
                // Click a fold chevron to fold or unfold that region.
                if gutter_resp.clicked() {
                    if let Some(pos) = gutter_resp.interact_pointer_pos() {
                        let row = ((pos.y - gutter_rect.top() - 2.0) / row_h).floor().max(0.0) as usize;
                        let line = line_of_row(row);
                        if in_bp_col(pos.x) {
                            if line < line_count {
                                bp_click = Some(line);
                            }
                        } else if let Some(r) = d.folds.range_at(line) {
                            if !d.folds.folded.remove(&r.start) {
                                d.folds.folded.insert(r.start);
                                // Move a cursor that would end up hidden onto the header.
                                if cursor_line > r.start + 1 && cursor_line <= r.end + 1 {
                                    let at = edit_ops::line_start_char(&d.text, r.start + 1);
                                    d.jump = Some((at, at));
                                }
                            }
                        }
                    }
                }
                let show_chevrons = gutter_resp.hovered();
                let text_left = gutter_rect.right();
                // Current line highlight across the editor width
                if !settings.word_wrap {
                    let y = gutter_rect.top() + 2.0 + row_of(cursor_line.saturating_sub(1)) as f32 * row_h;
                    let r = egui::Rect::from_min_size(egui::pos2(clip.left(), y), Vec2::new(clip.width() + 10_000.0, row_h));
                    ui.painter().rect_filled(r, 0.0, line_hl);
                    ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(gutter_rect.left() + 6.0, y + 3.0), Vec2::new(3.0, row_h - 6.0)), 1.5, accent);
                }
                // The line the debugger is paused on: a yellow band (green for a caller's frame).
                if let Some((line, top)) = stop_at {
                    let y = gutter_rect.top() + 2.0 + row_of(line) as f32 * row_h;
                    let c = if top { Color32::from_rgb(246, 190, 72) } else { Color32::from_rgb(90, 190, 120) };
                    let r = egui::Rect::from_min_size(egui::pos2(clip.left(), y), Vec2::new(clip.width() + 10_000.0, row_h));
                    ui.painter().rect_filled(r, 0.0, c.gamma_multiply(0.16));
                }
                if !settings.word_wrap {
                    let mut ln = line_of_row(first);
                    let mut spans = hidden.iter().peekable();
                    for row in first..last {
                        // Skip over hidden lines.
                        while let Some(&&(a, b)) = spans.peek() {
                            if b < ln { spans.next(); } else if a <= ln { ln = b + 1; spans.next(); } else { break; }
                        }
                        if ln >= line_count { break; }
                        let y = gutter_rect.top() + 2.0 + row as f32 * row_h;
                        let color = match diag_lines.get(&(ln as u32)) {
                            Some(sev) => severity_color(*sev),
                            None if ln + 1 == cursor_line => accent,
                            None => gutter_fg.gamma_multiply(0.8),
                        };
                        let number = if settings.relative_line_numbers && ln + 1 != cursor_line { (ln + 1).abs_diff(cursor_line) } else { ln + 1 };
                        ui.painter().text(egui::pos2(gutter_rect.right() - 30.0, y), egui::Align2::RIGHT_TOP, number.to_string(), font.clone(), color);
                        // Breakpoint dot: red, hollow when disabled, gray when the debugger couldn't bind it;
                        // a faint dot under the pointer offers one.
                        let c = egui::pos2(bp_x, y + row_h / 2.0);
                        let rad = (row_h * 0.26).clamp(3.5, 6.0);
                        let red = Color32::from_rgb(229, 72, 77);
                        match bps.get(&ln) {
                            Some(&(enabled, verified, special)) => {
                                let col = if verified == Some(false) { gutter_fg } else { red };
                                if enabled {
                                    ui.painter().circle_filled(c, rad, col);
                                    if special {
                                        // Conditional or logpoint: a small mark inside.
                                        ui.painter().rect_filled(egui::Rect::from_center_size(c, Vec2::new(rad, 1.6)), 0.5, Color32::WHITE);
                                    }
                                } else {
                                    ui.painter().circle_stroke(c, rad - 0.5, egui::Stroke::new(1.5, col));
                                }
                            }
                            None if hover_bp_row == Some(row) => {
                                ui.painter().circle_filled(c, rad, red.gamma_multiply(0.4));
                            }
                            None => {}
                        }
                        if stop_at.map(|s| s.0) == Some(ln) {
                            // Execution arrow over the breakpoint column.
                            let k = rad * 1.1;
                            let col = if stop_at.map(|s| s.1).unwrap_or(true) { Color32::from_rgb(246, 190, 72) } else { Color32::from_rgb(90, 190, 120) };
                            ui.painter().add(egui::Shape::convex_polygon(
                                vec![egui::pos2(c.x - k * 1.2, c.y - k * 0.55), egui::pos2(c.x + k * 0.1, c.y - k * 0.55), egui::pos2(c.x + k * 0.1, c.y - k), egui::pos2(c.x + k * 1.2, c.y), egui::pos2(c.x + k * 0.1, c.y + k), egui::pos2(c.x + k * 0.1, c.y + k * 0.55), egui::pos2(c.x - k * 1.2, c.y + k * 0.55)],
                                col,
                                egui::Stroke::new(1.0, Color32::from_black_alpha(90)),
                            ));
                        }
                        if let Some(r) = d.folds.range_at(ln) {
                            let folded = d.folds.folded.contains(&r.start);
                            if folded || show_chevrons {
                                let c = egui::pos2(gutter_rect.right() - 19.0, y + row_h / 2.0);
                                let k = (row_h * 0.16).max(2.5);
                                let (col, pts) = if folded {
                                    (accent, vec![egui::pos2(c.x - k * 0.5, c.y - k), egui::pos2(c.x + k * 0.6, c.y), egui::pos2(c.x - k * 0.5, c.y + k)])
                                } else {
                                    (gutter_fg.gamma_multiply(0.9), vec![egui::pos2(c.x - k, c.y - k * 0.5), egui::pos2(c.x, c.y + k * 0.6), egui::pos2(c.x + k, c.y - k * 0.5)])
                                };
                                ui.painter().add(egui::Shape::line(pts, egui::Stroke::new(1.6, col)));
                            }
                        }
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
                        ln += 1;
                    }
                }
                let _ = text_left;
                let syntax = d.syntax.clone();
                let theme_name = settings.theme.clone();
                let wrap = settings.word_wrap;
                // Each pane's view keeps its own undo history, so the limit is tracked per view.
                let view_limit = ui.ctx().data(|m| m.get_temp::<usize>(view.with("undo-limit"))).unwrap_or(0);
                if view_limit == 0 || undo_limit_for(d.text.len()) * 2 < view_limit {
                    // Set (or shrink, if the file grew a lot) the undo depth before egui records history.
                    let limit = undo_limit_for(d.text.len());
                    let mut st = egui::text_edit::TextEditState::load(ui.ctx(), view).unwrap_or_default();
                    let mut undo_settings = egui::util::undoer::Settings::default();
                    undo_settings.max_undos = limit;
                    st.set_undoer(egui::util::undoer::Undoer::with_settings(undo_settings));
                    st.store(ui.ctx(), view);
                    ui.ctx().data_mut(|m| m.insert_temp(view.with("undo-limit"), limit));
                }
                let cache = &mut d.hl;
                let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
                    let mut job = hl.layout(cache, &syntax, &theme_name, buf.as_str(), font.clone(), if wrap { wrap_width } else { f32::INFINITY });
                    hide_folded_lines(&mut job, &hidden);
                    ui.fonts_mut(|f| f.layout_job(job))
                };
                if vim_block {
                    // Vim's normal and visual modes draw a block cursor instead.
                    ui.visuals_mut().text_cursor.stroke.color = Color32::TRANSPARENT;
                }
                // Extra selections are painted behind the text, in this slot.
                let sel_slot = ui.painter().add(egui::Shape::Noop);
                let output = TextEdit::multiline(&mut d.text)
                    .id(view)
                    .code_editor()
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::symmetric(0, 2))
                    .desired_width(if wrap { ui.available_width() } else { f32::INFINITY })
                    .desired_rows(1)
                    // While a column is dragged out the TextEdit must not drag-select on its own.
                    .interactive(col_anchor.is_none())
                    // Escape belongs to the editor while there are extra cursors (it removes them), and to Vim.
                    .event_filter(egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: multi || settings.vim_mode })
                    .layouter(&mut layouter)
                    .show(ui);
                let ctx = ui.ctx().clone();
                ctx.data_mut(|m| m.insert_temp(view.with("text-geom"), (output.response.rect, output.galley_pos)));
                let over_text = pointer.is_some_and(|pt| output.response.rect.contains(pt) && ui.clip_rect().contains(pt));
                if let (Some(anchor), Some(pt)) = (col_anchor, pointer) {
                    let cur = column_cursors(&output.galley, &d.text, anchor, pt - output.galley_pos);
                    store_cursors(&ctx, view, &d.text, cur, true);
                    ctx.memory_mut(|m| m.request_focus(view));
                    col_focus = true;
                } else if press && over_text && alt && !shift {
                    // The TextEdit already put its caret at the click; keep the old one as an extra cursor.
                    let clicked = primary_sel(&ctx, view);
                    let mut cur = load_cursors(&ctx, view, &d.text);
                    *cur.sels.last_mut().unwrap() = pre_primary;
                    if let Some(k) = cur.sels.iter().position(|s| s.is_empty() && s.head == clicked.head).filter(|_| cur.len() > 1) {
                        // Alt+click on an existing cursor removes it.
                        cur.sels.remove(k);
                        store_cursors(&ctx, view, &d.text, cur, true);
                    } else {
                        cur.sels.push(clicked);
                        cur.normalize();
                        store_cursors(&ctx, view, &d.text, cur, true);
                    }
                } else if press && over_text && !alt {
                    clear_cursors(&ctx, view);
                }
                if has_extra_cursors(&ctx, view, &d.text) || col_anchor.is_some() {
                    let cur = load_cursors(&ctx, view, &d.text);
                    paint_cursors(ui, sel_slot, &output.galley, output.galley_pos, &d.text, &cur, col_anchor.is_some());
                }
                if vim_moved {
                    if let Some(r) = output.cursor_range {
                        let at = output.galley.pos_from_cursor(r.primary).translate(output.galley_pos.to_vec2());
                        ui.scroll_to_rect(at.expand2(Vec2::new(char_w * 4.0, row_h * 2.0)), None);
                    }
                }
                output
            })
            .inner
        })).inner;
        ui.ctx().data_mut(|m| m.insert_temp(view.with("offset"), out.state.clamped_offset().y));
        if show_minimap {
            let offset = out.state.clamped_offset().y;
            let view_h = out.inner_rect.height();
            let max_offset = (out.content_size.y - view_h).max(0.0);
            ui.ctx().data_mut(|m| m.insert_temp(geom_id, (view_h, max_offset)));
            let mm = d.minimap.entry(gid).or_default();
            mm.set_galley(&out.inner.galley, out.inner.galley_pos.y - out.inner_rect.top() + offset);
            match (&find_q, panel_hits) {
                (Some((q, case)), _) => mm.update_hits(&d.text, d.hl.version(), q, *case),
                (None, Some(h)) => mm.set_hits(h.into_iter()),
                (None, None) => mm.set_hits(std::iter::empty()),
            }
            let overlay = crate::minimap::Overlay { marks: &marks, cursor_line, accent, fg, hit: hit_color, tab_size: settings.tab_size };
            crate::minimap::paint(ui, mm_rect, view.with("minimap"), mm, &d.text, &d.hl, offset, view_h, max_offset, &overlay);
        }
        let viewport = out.inner_rect;
        let te = out.inner;
        if te.response.changed() {
            d.last_edit = ui.input(|i| i.time);
            // Keep folds on their lines when lines come and go.
            let new_line = te.cursor_range.map(|r| edit_ops::line_col(&d.text, r.primary.index.0).0).unwrap_or(cursor_line);
            let lines_now = d.text.split('\n').count();
            d.folds.shift(cursor_line.min(new_line).saturating_sub(1), lines_now);
            if d.outline.lines != 0 && d.outline.lines != lines_now {
                outline::shift(&mut d.outline.symbols, cursor_line.min(new_line).saturating_sub(1), lines_now as isize - d.outline.lines as isize);
            }
            d.outline.lines = lines_now;
            if let (Some(p), Some(old)) = (&doc_path, &before_edit) {
                self.debug.shift_for_edit(p, old, &d.text);
            }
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
        let mut cursor = te.cursor_range.map(|r| edit_ops::line_col(&d.text, r.primary.index.0));
        if let (Some(r), Some(c)) = (te.cursor_range, cursor) {
            // The cursor stepped into a folded region (arrow keys): hop over it.
            let line = c.0 - 1;
            if let Some(&(a, b)) = hidden.iter().find(|(a, b)| *a <= line && line <= *b) {
                let target_line = if cursor_line.saturating_sub(1) < a && b + 1 < line_count { b + 1 } else { a - 1 };
                let ls = edit_ops::line_start_char(&d.text, target_line + 1);
                let len = d.text.split('\n').nth(target_line).map(|l| l.chars().count()).unwrap_or(0);
                let at = ls + (c.1 - 1).min(len);
                let mut st = te.state.clone();
                st.cursor.set_char_range(Some(CCursorRange::two(r.secondary, CCursor::new(at))));
                st.store(ui.ctx(), view);
                cursor = Some(edit_ops::line_col(&d.text, at));
                ui.ctx().request_repaint();
            }
        }
        // A "⋯" pill after each visible folded header; clicking it unfolds.
        if !hidden.is_empty() {
            let clip = out.inner_rect;
            let painter = ui.painter().with_clip_rect(clip);
            let folded: Vec<FoldRange> = d.folds.ranges.iter().filter(|r| d.folds.folded.contains(&r.start)).copied().collect();
            for r in folded {
                // Nested folds inside a hidden region have no pill.
                if hidden.iter().any(|&(a, b)| a <= r.start && r.start <= b) {
                    continue;
                }
                let end_char = edit_ops::line_start_char(&d.text, r.start + 1) + d.text.split('\n').nth(r.start).map(|l| l.chars().count()).unwrap_or(0);
                let pos = te.galley.pos_from_cursor(CCursor::new(end_char));
                let at = te.galley_pos + pos.min.to_vec2();
                if at.y + row_h > clip.bottom() || at.y < clip.top() {
                    continue;
                }
                let rect = egui::Rect::from_min_size(egui::pos2(at.x + 6.0, at.y + row_h * 0.18), Vec2::new(row_h * 1.5, row_h * 0.64));
                let resp = ui.interact(rect, view.with(("fold-pill", r.start)), Sense::click()).on_hover_text(format!("{} folded lines, click to unfold", r.end - r.start));
                let fill = if resp.hovered() { accent.gamma_multiply(0.35) } else { accent.gamma_multiply(0.18) };
                painter.rect_filled(rect, rect.height() / 2.0, fill);
                for k in -1..=1 {
                    painter.circle_filled(rect.center() + Vec2::new(k as f32 * row_h * 0.3, 0.0), (row_h * 0.06).max(1.2), fg);
                }
                if resp.clicked() {
                    d.folds.folded.remove(&r.start);
                }
            }
        }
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
        if take_focus || col_focus {
            self.layout.focused = gid;
        }

        // ---- Language server: sync, suggestions, squiggles, hover
        let cursor_now = te.cursor_range.map(|r| r.primary.index.0);
        let mut want_completion: Option<(usize, Option<char>)> = None;
        if settings.lsp {
            if let Some(p) = &path {
                self.lsp.sync(p, &d.syntax, &d.text, text_hash(&d.text), ws_root.as_deref());
            }
        }
        let attached = path.as_ref().map(|p| self.lsp.attached(p)).unwrap_or(false);
        let has_snippets = !attached && {
            let lang = path.as_deref().and_then(|p| lsp::language_id(p, &d.syntax));
            !self.ext.snippets_for(&d.syntax, lang).is_empty()
        };
        if let Some(c) = cursor_now {
            if te.response.changed() && (attached || has_snippets) {
                let typed = if d.text.len() > prev_len && c > 0 { d.text.chars().nth(c - 1) } else { None };
                let open = self.completion.as_ref().filter(|cp| cp.doc == view);
                let triggers: &[char] = match &path { Some(p) if attached => self.lsp.trigger_chars(p), _ => &[] };
                match typed {
                    Some(ch) if !is_ident(ch) && triggers.contains(&ch) => want_completion = Some((c, Some(ch))),
                    Some(ch) if is_ident(ch) => match open {
                        None if word_start(&d.text, c) == c - 1 => want_completion = Some((c, None)),
                        Some(cp) if cp.incomplete && !cp.waiting => want_completion = Some((c, None)),
                        _ => {}
                    },
                    Some(_) => self.completion = None,
                    None => {}
                }
            }
        }
        // Keep the list filtered to the word being typed; close it when the cursor leaves the word.
        let mut close = false;
        if let Some(cp) = self.completion.as_mut().filter(|cp| cp.doc == view) {
            match cursor_now {
                Some(c) if c >= cp.anchor => {
                    let prefix: String = d.text.chars().skip(cp.anchor).take(c - cp.anchor).collect();
                    if !prefix.chars().all(is_ident) {
                        close = true;
                    } else if cp.prefix.as_deref() != Some(prefix.as_str()) && !cp.waiting {
                        refilter(cp, &prefix);
                        cp.prefix = Some(prefix);
                        close = cp.shown.is_empty() && !cp.incomplete;
                    }
                }
                _ => close = true,
            }
        }
        if close {
            self.completion = None;
        }

        let galley = te.galley.clone();
        let gpos = te.galley_pos;
        let char_w = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
        let painter = ui.painter_at(viewport);
        // Vim's block cursor
        if vim_block && is_focused && te.response.has_focus() {
            if let Some(c) = te.cursor_range.and_then(|r| self.vim.block_cursor(r.primary.index.0)) {
                let at = galley.pos_from_cursor(CCursor::new(c)).translate(gpos.to_vec2());
                let w = d.text.chars().nth(c).filter(|ch| *ch != '\n').map(|ch| ui.fonts_mut(|f| f.glyph_width(&font, ch))).unwrap_or(char_w).max(char_w * 0.6);
                let r = egui::Rect::from_min_size(at.min, Vec2::new(w, at.height().max(row_h * 0.9)));
                painter.rect_filled(r, 1.5, accent.gamma_multiply(0.55));
            }
        }
        // Squiggles under problems (hints stay quiet, they show on hover)
        let diags: Vec<lsp::Diag> = path.as_ref().and_then(|p| self.lsp.diags.get(p)).cloned().unwrap_or_default();
        let enc = path.as_ref().map(|p| self.lsp.encoding(p)).unwrap_or(lsp::Enc::Utf16);
        let li = if diags.is_empty() { None } else { Some(lsp::LineIndex::new(&d.text)) };
        let total_chars = if diags.is_empty() { 0 } else { d.text.chars().count() };
        let diag_span = |dg: &lsp::Diag| -> (usize, usize) {
            let li = li.as_ref().unwrap();
            let s = li.to_char(&d.text, dg.range.0, enc);
            let e = li.to_char(&d.text, dg.range.1, enc).min(li.line_end(s, total_chars)).max(s);
            (s, e)
        };
        let mut order: Vec<&lsp::Diag> = diags.iter().filter(|dg| dg.severity <= 3).collect();
        order.sort_by_key(|dg| std::cmp::Reverse(dg.severity));
        for dg in order {
            let (s, e) = diag_span(dg);
            let a = galley.pos_from_cursor(CCursor::new(s)).translate(gpos.to_vec2());
            // Folded lines have no height: no squiggle for them.
            if a.bottom() < viewport.top() || a.top() > viewport.bottom() || a.height() < 1.0 {
                continue;
            }
            let mut x1 = a.left() + char_w;
            if e > s {
                let b = galley.pos_from_cursor(CCursor::new(e)).translate(gpos.to_vec2());
                if (b.top() - a.top()).abs() < 1.0 {
                    x1 = b.left().max(x1);
                }
            }
            squiggle(&painter, a.left(), x1, a.bottom() - 1.0, severity_color(dg.severity));
        }

        // Hover: ask the server after the pointer rests on a word for a moment.
        let now = ui.input(|inp| inp.time);
        let pointer = ui.input(|inp| inp.pointer.hover_pos());
        let typing = ui.input(|inp| inp.events.iter().any(|e| matches!(e, egui::Event::Key { .. } | egui::Event::Text(_))));
        let hovered_char = pointer.filter(|pt| viewport.contains(*pt) && te.response.hovered() && !typing).and_then(|pt| {
            let rel = pt - gpos;
            let cc = galley.cursor_from_pos(rel);
            let r = galley.pos_from_cursor(cc);
            if rel.y < r.top() - 1.0 || rel.y > r.bottom() + 1.0 {
                return None;
            }
            let idx = if rel.x < r.left() { cc.index.0.saturating_sub(1) } else { cc.index.0 };
            let ch = d.text.chars().nth(idx)?;
            (!ch.is_whitespace()).then_some(idx)
        });
        match hovered_char {
            Some(h) => {
                let start = if d.text.chars().nth(h).map(is_ident).unwrap_or(false) { word_start(&d.text, h + 1) } else { h };
                if self.hover.doc != Some(view) || self.hover.at != start {
                    self.hover = HoverState { doc: Some(view), at: start, req: h, since: now, requested: false, text: None };
                }
                let wait = 0.45 - (now - self.hover.since);
                if wait > 0.0 {
                    ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait));
                } else if !self.hover.requested {
                    self.hover.requested = true;
                    self.hover.req = h;
                    if let Some(p) = &path {
                        self.lsp.hover(p, &d.text, h);
                    }
                }
            }
            None => self.hover.doc = None,
        }
        if self.hover.doc == Some(view) && now - self.hover.since >= 0.45 && self.completion.is_none() {
            let h = self.hover.req;
            let here: Vec<&lsp::Diag> = diags.iter().filter(|dg| { let (s, e) = diag_span(dg); s <= h && h < e.max(s + 1) }).collect();
            let text = self.hover.text.clone().filter(|t| !t.trim().is_empty());
            if let (Some(pt), true) = (pointer, !here.is_empty() || text.is_some()) {
                let code_font = FontId::monospace((settings.font_size - 1.0).max(10.0));
                egui::Area::new(Id::new("lsp-hover")).order(egui::Order::Tooltip).interactable(false).fixed_pos(pt + Vec2::new(10.0, row_h)).show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).inner_margin(10.0).show(ui, |ui| {
                        ui.set_max_width(560.0);
                        for dg in &here {
                            ui.horizontal_top(|ui| {
                                let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 16.0), Sense::hover());
                                ui.painter().circle_filled(r.center(), 4.0, severity_color(dg.severity));
                                let src = if dg.source.is_empty() { String::new() } else { format!("  {}", dg.source) };
                                ui.label(RichText::new(&dg.message).color(ui.visuals().strong_text_color()));
                                if !src.is_empty() {
                                    ui.label(RichText::new(src).weak().small());
                                }
                            });
                        }
                        if let Some(t) = &text {
                            if !here.is_empty() {
                                ui.separator();
                            }
                            render_markdown(ui, t, &code_font, fg);
                        }
                    });
                });
            }
        }

        // The suggestion list, under the start of the word
        let mut clicked = None;
        if let Some(cp) = self.completion.as_mut().filter(|cp| cp.doc == view && !cp.shown.is_empty()) {
            let a = galley.pos_from_cursor(CCursor::new(cp.anchor)).translate(gpos.to_vec2());
            let item_font = FontId::monospace((settings.font_size - 1.0).max(10.0));
            egui::Area::new(view.with("completion")).order(egui::Order::Foreground).fixed_pos(egui::pos2(a.left() - 30.0, a.bottom() + 3.0)).show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).inner_margin(4.0).corner_radius(10.0).show(ui, |ui| {
                    ui.set_width(460.0);
                    ScrollArea::vertical().max_height(24.0 * 10.0).min_scrolled_height(24.0 * cp.shown.len().min(10) as f32).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (n, &k) in cp.shown.iter().enumerate() {
                            let it = &cp.items[k];
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), Sense::click());
                            if !ui.is_rect_visible(rect) {
                                if n == cp.sel && cp.scroll {
                                    ui.scroll_to_rect(rect, None);
                                }
                                continue;
                            }
                            if n == cp.sel {
                                ui.painter().rect_filled(rect, 6.0, accent.gamma_multiply(0.22));
                                if cp.scroll {
                                    ui.scroll_to_rect(rect, None);
                                }
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, 6.0, ui.visuals().widgets.hovered.weak_bg_fill);
                            }
                            let (badge, color) = completion_badge(it.kind);
                            let b = egui::Rect::from_center_size(rect.left_center() + Vec2::new(14.0, 0.0), Vec2::splat(17.0));
                            ui.painter().rect_filled(b, 4.0, color.gamma_multiply(0.18));
                            ui.painter().text(b.center(), egui::Align2::CENTER_CENTER, badge, FontId::proportional(11.0), color);
                            let label_galley = ui.painter().layout_no_wrap(it.label.clone(), item_font.clone(), ui.visuals().strong_text_color());
                            let label_w = label_galley.size().x;
                            ui.painter().galley(egui::pos2(rect.left() + 28.0, rect.center().y - label_galley.size().y / 2.0), label_galley, Color32::WHITE);
                            if !it.detail.is_empty() {
                                let room = rect.width() - 28.0 - label_w - 24.0;
                                let max_chars = (room / 6.5).max(0.0) as usize;
                                if max_chars > 4 {
                                    let mut det: String = it.detail.chars().take(max_chars).collect();
                                    if det.chars().count() < it.detail.chars().count() {
                                        det.pop();
                                        det.push('…');
                                    }
                                    ui.painter().text(rect.right_center() - Vec2::new(8.0, 0.0), egui::Align2::RIGHT_CENTER, det, FontId::proportional(11.5), ui.visuals().text_color().gamma_multiply(0.55));
                                }
                            }
                            if resp.clicked() {
                                clicked = Some(k);
                            }
                        }
                    });
                });
            });
            cp.scroll = false;
        }
        if let Some(k) = clicked {
            if let Some(cp) = self.completion.take() {
                accept_completion(ui.ctx(), d, &cp, k);
            }
        }
        // The rename box (F2), under the symbol
        let mut rename_done: Option<Option<String>> = None;
        if let Some(rb) = self.rename.as_mut().filter(|r| r.view == view && !r.waiting) {
            let a = galley.pos_from_cursor(CCursor::new(rb.start)).translate(gpos.to_vec2());
            let fid = view.with("rename-input");
            egui::Area::new(view.with("rename")).order(egui::Order::Foreground).fixed_pos(egui::pos2(a.left() - 8.0, a.bottom() + 3.0)).show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).inner_margin(8.0).corner_radius(10.0).show(ui, |ui| {
                    ui.set_width(320.0);
                    ui.label(RichText::new("Rename symbol").small().weak());
                    let te = ui.add(TextEdit::singleline(&mut rb.name).font(font.clone()).desired_width(f32::INFINITY).id(fid));
                    ui.label(RichText::new("Enter to rename, Esc to cancel").small().weak());
                    if rb.focus {
                        rb.focus = false;
                        te.request_focus();
                        let mut st = egui::text_edit::TextEditState::load(ui.ctx(), fid).unwrap_or_default();
                        st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(rb.name.chars().count()))));
                        st.store(ui.ctx(), fid);
                    } else if te.lost_focus() {
                        let enter = ui.input(|inp| inp.key_pressed(Key::Enter));
                        rename_done = Some(enter.then(|| rb.name.trim().to_string()));
                    } else if !te.has_focus() {
                        rename_done = Some(None);
                    }
                });
            });
        }
        if let Some(done) = rename_done {
            let rb = self.rename.take().unwrap();
            if let (Some(name), Some(p)) = (done, &path) {
                if !name.is_empty() && name != rb.original && !self.lsp.rename(p, &d.text, text_hash(&d.text), rb.at, &name) {
                    self.toast = Some(("The language server stopped; rename didn't run".into(), 0.0));
                }
            }
            ui.memory_mut(|m| m.request_focus(view));
        }

        // Cmd/Ctrl+click: go to definition
        if te.response.clicked() && ui.input(|inp| inp.modifiers.command) && self.lsp.attached(path.as_deref().unwrap_or(Path::new(""))) {
            self.pending_cmds.push(Cmd::GotoDefinition);
        }

        if !ui.memory(|m| m.focused().is_some()) && self.palette.is_none() && self.modal.is_none() && self.find.is_none() {
            ui.memory_mut(|m| m.request_focus(view));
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
        if let Some((at, trigger)) = want_completion {
            self.request_completion(i, at, trigger);
        }
        if let Some(p) = &doc_path {
            if let Some(line) = bp_click {
                self.debug.toggle_breakpoint(p, line);
                self.store_breakpoints();
            }
            match bp_menu {
                Some((line, 0)) => {
                    self.debug.toggle_breakpoint(p, line);
                    self.store_breakpoints();
                }
                Some((line, 1)) => {
                    let value = self.debug.breakpoint(p, line).map(|b| b.condition.clone()).unwrap_or_default();
                    self.modal = Some(Modal::Input { title: format!("Break on line {} when this expression is true (empty: always)", line + 1), value, kind: InputKind::BreakpointCondition(p.clone(), line), focus: true });
                }
                Some((line, 2)) => {
                    let value = self.debug.breakpoint(p, line).map(|b| b.log.clone()).unwrap_or_default();
                    self.modal = Some(Modal::Input { title: format!("Log this message at line {} instead of pausing. Put expressions in {{braces}}.", line + 1), value, kind: InputKind::Logpoint(p.clone(), line), focus: true });
                }
                Some((line, _)) => {
                    self.debug.edit_breakpoint(p, line, |b| b.enabled = !b.enabled);
                    self.store_breakpoints();
                }
                None => {}
            }
        }
    }

    fn request_completion(&mut self, i: usize, at: usize, trigger: Option<char>) -> bool {
        // Suggestions belong to the focused pane's view of the file.
        let view = self.view_id(self.layout.focused, i);
        let d = &self.docs[i];
        let snippets = self.snippet_items(i);
        let path = d.path.clone();
        let asked = match &path {
            Some(p) => self.settings.lsp && self.lsp.completion(p, &d.text, at, trigger),
            None => false,
        };
        // Without a language server, extension snippets still show (but not after `.` and friends).
        if !asked && (snippets.is_empty() || trigger.is_some()) {
            return false;
        }
        let anchor = word_start(&d.text, at);
        let prev = self.completion.take().filter(|c| c.doc == view && c.anchor == anchor);
        let (items, shown) = if asked { prev.map(|c| (c.items, c.shown)).unwrap_or_default() } else { (snippets.clone(), vec![]) };
        let p = path.unwrap_or_default();
        self.completion = Some(Completion {
            doc: view,
            enc: self.lsp.encoding(&p),
            path: p,
            anchor,
            req_at: at,
            waiting: asked,
            incomplete: false,
            items,
            shown,
            sel: 0,
            prefix: None,
            scroll: true,
            snippets,
        });
        true
    }

    fn on_lsp(&mut self, ev: lsp::Event, ctx: &egui::Context) {
        match ev {
            lsp::Event::Completion { path, at, items, incomplete, enc } => {
                if let Some(cp) = self.completion.as_mut().filter(|c| c.path == path && c.req_at == at) {
                    cp.items = items;
                    cp.items.extend(cp.snippets.iter().cloned());
                    cp.incomplete = incomplete;
                    cp.enc = enc;
                    cp.waiting = false;
                    cp.prefix = None;
                    cp.sel = 0;
                    if cp.items.is_empty() {
                        self.completion = None;
                    }
                }
            }
            lsp::Event::Definition { locations, enc } => match locations.first() {
                None => self.notify("No definition found"),
                Some((p, pos)) => {
                    if let Some(idx) = self.open_file(p) {
                        let t = &self.docs[idx].text;
                        let c = lsp::LineIndex::new(t).to_char(t, *pos, enc);
                        self.docs[idx].jump = Some((c, c));
                    }
                }
            },
            lsp::Event::Hover { path, at, text } => {
                let active_path = self.active().and_then(|i| self.docs[i].path.clone());
                if self.hover.req == at && active_path.as_deref() == Some(path.as_path()) {
                    self.hover.text = Some(text);
                }
            }
            lsp::Event::Format { path, hash, edits, enc, error } => {
                let Some(pf) = self.formatting.take_if(|f| f.path == path && f.hash == hash) else { return };
                let Some(i) = self.docs.iter().position(|d| d.path.as_ref() == Some(&path)) else { return };
                // Edits only fit the text they were computed for.
                let current = text_hash(&self.docs[i].text) == hash;
                let changed = if current && error.is_none() { self.apply_lsp_edits(i, &edits, enc, ctx) } else { false };
                if pf.then_save {
                    if self.save(i, false) {
                        self.notify(match &error {
                            Some(e) => format!("Saved without formatting: {e}"),
                            None => "Saved".to_string(),
                        });
                    }
                } else {
                    self.notify(match (&error, changed) {
                        (Some(e), _) => format!("Format failed: {e}"),
                        (None, true) => "Formatted".to_string(),
                        (None, false) => "Already formatted".to_string(),
                    });
                }
            }
            lsp::Event::PrepareRename { path, at, range, placeholder, enc, error } => {
                let Some(rb) = self.rename.as_mut().filter(|r| r.path == path && r.at == at && r.waiting) else { return };
                if let Some(e) = error {
                    self.rename = None;
                    self.notify(e);
                    return;
                }
                if let (Some(r), Some(d)) = (range, self.docs.iter().find(|d| d.path.as_ref() == Some(&path))) {
                    let li = lsp::LineIndex::new(&d.text);
                    let (s, e) = (li.to_char(&d.text, r.0, enc), li.to_char(&d.text, r.1, enc));
                    rb.start = s;
                    rb.original = d.text.chars().skip(s).take(e.saturating_sub(s)).collect();
                }
                if let Some(p) = placeholder {
                    rb.original = p;
                }
                if rb.original.is_empty() {
                    self.rename = None;
                    self.notify("Put the cursor on a symbol to rename it");
                    return;
                }
                rb.name = rb.original.clone();
                rb.waiting = false;
                rb.focus = true;
            }
            lsp::Event::Rename { name, changes, enc } => self.apply_rename(&name, changes, enc, ctx),
            lsp::Event::Symbols { path, key, mut symbols, enc } => {
                let Some(d) = self.docs.iter_mut().find(|d| d.path.as_deref() == Some(path.as_path())) else { return };
                // Files with a grammar use Tree-sitter's symbols (fresher, no server round trip).
                if outline::has_local_symbols(Lang::detect(d.path.as_deref(), &d.syntax), d.path.as_deref(), &d.syntax) || hash_text(&d.text) != key {
                    return;
                }
                let idx = lsp::LineIndex::new(&d.text);
                for s in &mut symbols {
                    let start = idx.to_char(&d.text, lsp::Pos { line: s.line as u32, character: 0 }, enc);
                    let at = idx.to_char(&d.text, lsp::Pos { line: s.line as u32, character: s.col as u32 }, enc);
                    s.col = at.saturating_sub(start);
                }
                d.outline.symbols = symbols;
                d.outline.lines = d.text.split('\n').count();
            }
            lsp::Event::Message(m) => self.notify(m),
        }
    }

    /// Ask the file's language server to format document `i`. With `then_save` the file is
    /// saved when the edits arrive (or after [`FORMAT_TIMEOUT`]). False if no server can.
    fn start_format(&mut self, i: usize, then_save: bool, ctx: &egui::Context) -> bool {
        let d = &self.docs[i];
        let Some(path) = d.path.clone() else { return false };
        let hash = text_hash(&d.text);
        if !self.lsp.format(&path, &d.text, hash, self.settings.tab_size, self.settings.insert_spaces) {
            return false;
        }
        self.formatting = Some(PendingFormat { path, hash, since: ctx.input(|inp| inp.time), then_save });
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(FORMAT_TIMEOUT));
        true
    }

    /// Save the file anyway when the formatter doesn't answer in time.
    fn check_format_timeout(&mut self, ctx: &egui::Context) {
        let Some(pf) = &self.formatting else { return };
        let now = ctx.input(|inp| inp.time);
        if now - pf.since < FORMAT_TIMEOUT {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(FORMAT_TIMEOUT - (now - pf.since) + 0.05));
            return;
        }
        let pf = self.formatting.take().unwrap();
        if !pf.then_save {
            self.notify("The formatter took too long");
            return;
        }
        if let Some(i) = self.docs.iter().position(|d| d.path.as_ref() == Some(&pf.path)) {
            if self.save(i, false) {
                self.notify("Saved (the formatter took too long)");
            }
        }
    }

    /// Apply a language server's edits to document `i`, keeping the cursor of the focused
    /// pane where it was. Returns whether the text changed.
    fn apply_lsp_edits(&mut self, i: usize, edits: &[lsp::TextEdit], enc: lsp::Enc, ctx: &egui::Context) -> bool {
        let focused_here = self.active() == Some(i);
        let view = self.view_id(self.layout.focused, i);
        let d = &mut self.docs[i];
        let (new, spans) = lsp::apply_text_edits(&d.text, edits, enc);
        if new == d.text {
            return false;
        }
        if focused_here {
            let (a, b) = TextEditStateExt::selection(ctx, view);
            let (old_li, new_li) = (lsp::LineIndex::new(&d.text), lsp::LineIndex::new(&new));
            // A cursor inside a rewritten span keeps its line and column.
            let map = |ci: usize| {
                lsp::map_through(&spans, ci).unwrap_or_else(|| new_li.to_char(&new, old_li.to_pos(&d.text, ci, lsp::Enc::Utf32), lsp::Enc::Utf32))
            };
            let (a, b) = (map(a), map(b));
            d.jump = Some((a, b));
        }
        d.text = new;
        d.last_edit = ctx.input(|inp| inp.time);
        self.completion = None;
        true
    }

    /// F2: open the rename box for the symbol under the cursor.
    fn start_rename(&mut self, ctx: &egui::Context) {
        let Some(i) = self.active() else { return };
        let view = self.view_id(self.layout.focused, i);
        let d = &self.docs[i];
        let Some(path) = d.path.clone() else { return };
        if !self.settings.lsp || !self.lsp.can_rename(&path) {
            self.notify(match self.lsp.status(&path) {
                Some((name, state)) if state.starts_with("starting") => format!("{name} is still starting"),
                Some((name, _)) => format!("{name} can't rename symbols"),
                None => "No language server for this file can rename symbols".to_string(),
            });
            return;
        }
        let at = TextEditStateExt::selection(ctx, view).1;
        // The word around the cursor, until the server says otherwise.
        let chars: Vec<char> = d.text.chars().collect();
        let start = word_start(&d.text, at.min(chars.len()));
        let end = (at..chars.len()).find(|&k| !is_ident(chars[k])).unwrap_or(chars.len());
        let word: String = chars[start..end.max(start)].iter().collect();
        let hash = text_hash(&d.text);
        let waiting = self.lsp.prepare_rename(&path, &d.text, hash, at);
        if !waiting && word.is_empty() {
            self.notify("Put the cursor on a symbol to rename it");
            return;
        }
        self.completion = None;
        self.rename = Some(RenameBox { view, path, at, start, original: word.clone(), name: word, waiting, focus: !waiting });
    }

    /// Apply a rename's edits. Files that aren't open are opened (unsaved, like VS Code),
    /// so the change can be reviewed and undone before saving.
    fn apply_rename(&mut self, name: &str, changes: Vec<(PathBuf, Vec<lsp::TextEdit>)>, enc: lsp::Enc, ctx: &egui::Context) {
        if changes.is_empty() {
            self.notify("Nothing to rename");
            return;
        }
        let focused = self.layout.focused;
        let active = self.active();
        let selected = self.selected.clone();
        let mut files = 0;
        let mut edits = 0;
        for (path, list) in changes {
            let i = match self.docs.iter().position(|d| d.path.as_ref() == Some(&path)) {
                Some(i) => i,
                None => match self.open_file(&path) {
                    Some(i) => i,
                    None => continue,
                },
            };
            // Opening a file shows it; go back to the file the rename started in.
            self.layout.focused = focused;
            self.set_active(active);
            self.selected = selected.clone();
            if self.apply_lsp_edits(i, &list, enc, ctx) {
                files += 1;
                edits += list.len();
            }
        }
        let others = self.docs.iter().enumerate().filter(|(k, d)| Some(*k) != active && d.dirty()).count();
        self.notify(if files <= 1 {
            format!("Renamed to {name} ({edits} {})", if edits == 1 { "place" } else { "places" })
        } else if others > 0 {
            format!("Renamed to {name} in {files} files. The other files aren't saved yet")
        } else {
            format!("Renamed to {name} in {files} files")
        });
    }

    fn next_problem(&mut self, ctx: &egui::Context) {
        let Some(i) = self.active() else { return };
        let view = self.view_id(self.layout.focused, i);
        let d = &self.docs[i];
        let Some(list) = d.path.as_ref().and_then(|p| self.lsp.diags.get(p)) else {
            self.notify("No problems in this file");
            return;
        };
        let enc = self.lsp.encoding(d.path.as_ref().unwrap());
        let li = lsp::LineIndex::new(&d.text);
        let mut v: Vec<(usize, &lsp::Diag)> = list.iter().filter(|dg| dg.severity <= 3).map(|dg| (li.to_char(&d.text, dg.range.0, enc), dg)).collect();
        v.sort_by_key(|x| (x.0, x.1.severity));
        let cur = TextEditStateExt::selection(ctx, view).1;
        let Some((at, dg)) = v.iter().find(|x| x.0 > cur).or(v.first()).map(|(a, dg)| (*a, (*dg).clone())) else {
            self.notify("No problems in this file");
            return;
        };
        self.docs[i].jump = Some((at, at));
        self.notify(dg.message.lines().next().unwrap_or("").to_string());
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
                ("Connect to SSH host", Cmd::ConnectSsh),
                ("New scratch file", Cmd::NewFile),
                ("Change the colors", Cmd::PickTheme),
            ];
            for (label, cmd) in rows {
                let s = self.shortcut_text(ui.ctx(), cmd);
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
        let vim_line = if self.settings.vim_mode && is_focused { self.vim.cmdline.clone() } else { None };
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if let Some((prompt, text)) = &vim_line {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("{prompt}{text}▏")).monospace().size(12.5).color(accent));
            } else if let (Some(i), Some(ws)) = (active, &self.ws) {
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
                if self.settings.vim_mode && active.is_some() {
                    let (mode, pending) = if is_focused { (self.vim.mode, self.vim.pending()) } else { (vim::Mode::Normal, String::new()) };
                    let text = if pending.is_empty() { mode.label().to_string() } else { format!("{}  {pending}", mode.label()) };
                    let color = match mode {
                        vim::Mode::Normal => accent,
                        vim::Mode::Insert => Color32::from_rgb(120, 200, 130),
                        _ => Color32::from_rgb(230, 160, 80),
                    };
                    if chip(ui, text, Some(color), "Vim mode (click for settings)") {
                        self.pending_cmds.push(Cmd::OpenSettings);
                    }
                }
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
                    let n = load_cursors(ui.ctx(), self.view_id(gid, i), &self.docs[i].text).len();
                    let pos = if n > 1 { format!("{}:{}  ·  {n} cursors", cur.0, cur.1) } else { format!("{}:{}", cur.0, cur.1) };
                    if chip(ui, pos, None, "Go to line (Esc leaves only the main cursor)") {
                        self.layout.focused = gid;
                        self.pending_cmds.push(Cmd::GotoLine);
                    }
                    if let Some(p) = self.docs[i].path.clone() {
                        if let Some((name, state)) = self.lsp.status(&p) {
                            let list = self.lsp.diags.get(&p);
                            let count = |sev: u8| list.map(|l| l.iter().filter(|d| d.severity == sev).count()).unwrap_or(0);
                            let (e, w) = (count(1), count(2));
                            let plural = |n: usize, s: &str| format!("{n} {s}{}", if n == 1 { "" } else { "s" });
                            let (text, color) = match (e, w) {
                                (0, 0) => ("No problems".to_string(), Color32::from_rgb(120, 200, 130)),
                                (0, w) => (plural(w, "warning"), severity_color(2)),
                                (e, 0) => (plural(e, "error"), severity_color(1)),
                                (e, w) => (format!("{} · {}", plural(e, "error"), plural(w, "warning")), severity_color(1)),
                            };
                            if chip(ui, text, Some(color), "Problems in this file (F8 jumps to the next one)") {
                                self.pending_cmds.push(Cmd::NextProblem);
                            }
                            let busy = state != "ready";
                            let mut label = if busy { format!("{name} · {state}") } else { name };
                            if label.chars().count() > 48 {
                                label = label.chars().take(47).collect::<String>() + "…";
                            }
                            if chip(ui, label, Some(if busy { accent.gamma_multiply(0.6) } else { Color32::from_rgb(120, 200, 130) }), "Language server (click to see installed servers)") {
                                self.pending_cmds.push(Cmd::LspServers);
                            }
                        }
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
                    ui.label(format!("Delete \"{}\"{}? This cannot be undone.", p.file_name().unwrap_or_default().to_string_lossy(), if rfs::is_dir(p) { " and everything in it" } else { "" }));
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
                Modal::ConfirmUninstall(_, name) => {
                    ui.label(format!("Uninstall {name}? Its folder will be deleted."));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Uninstall").clicked() { done = Some(true) }
                        if ui.button("Cancel").clicked() { done = Some(false) }
                    });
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
            Modal::Input { value, kind: InputKind::BreakpointCondition(p, line), .. } => {
                self.debug.edit_breakpoint(&p, line, |b| b.condition = value.trim().to_string());
                self.store_breakpoints();
            }
            Modal::Input { value, kind: InputKind::Logpoint(p, line), .. } => {
                self.debug.edit_breakpoint(&p, line, |b| b.log = value.trim().to_string());
                self.store_breakpoints();
            }
            Modal::Input { value, kind, .. } => {
                let value = value.trim().to_string();
                if value.is_empty() {
                    return;
                }
                match &kind {
                    InputKind::ExtensionGit => {
                        self.ext_install = Some(ext::install_from_git(value, ctx.clone()));
                        self.settings.show_sidebar = true;
                        self.side = SideView::Extensions;
                        self.notify("Installing extension…");
                        return;
                    }
                    InputKind::NewExtension => {
                        match ext::scaffold(&value) {
                            Ok(manifest) => {
                                self.reload_extensions();
                                self.open_file(&manifest);
                                self.notify("Extension created. Edit it, then run Extensions: Reload");
                            }
                            Err(e) => self.modal = Some(Modal::Message(e)),
                        }
                        return;
                    }
                    _ => {}
                }
                let res = match &kind {
                    InputKind::ExtensionGit | InputKind::NewExtension => return,
                    InputKind::NewFile(dir) => {
                        let p = dir.join(&value);
                        if rfs::exists(&p) { Err(std::io::Error::other("A file with that name already exists")) } else {
                            p.parent().map(rfs::create_dir_all).transpose().and_then(|_| rfs::write(&p, "")).map(|_| Some(p))
                        }
                    }
                    InputKind::NewFolder(dir) => rfs::create_dir_all(&dir.join(&value)).map(|_| None),
                    InputKind::BreakpointCondition(..) | InputKind::Logpoint(..) => Ok(None),
                    InputKind::Rename(p) => {
                        let to = p.with_file_name(&value);
                        if rfs::exists(&to) { Err(std::io::Error::other("That name is already taken")) } else {
                            rfs::rename(p, &to).map(|_| {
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
                let r = if rfs::is_dir(&p) { rfs::remove_dir_all(&p) } else { rfs::remove_file(&p) };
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
                    let r = if untracked { rfs::remove_file(&p).map(|_| String::new()).map_err(|e| e.to_string()) } else { git::git(&root, &["checkout", "--", &rel]) };
                    match r {
                        Ok(_) => {
                            // Reload the open buffer from disk
                            if let Some(i) = self.docs.iter().position(|d| d.path.as_ref() == Some(&p)) {
                                if untracked {
                                    self.close_doc(i, true);
                                } else if let Ok(t) = rfs::read_to_string(&p) {
                                    self.docs[i].saved = Saved::of(&t);
                                    self.docs[i].text = t;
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
            Modal::ConfirmUninstall(dir, name) => match ext::uninstall(&dir) {
                Ok(()) => {
                    self.reload_extensions();
                    self.notify(format!("Uninstalled {name}"));
                }
                Err(e) => self.modal = Some(Modal::Message(format!("Couldn't uninstall: {e}"))),
            },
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

pub(crate) fn kind_color(k: Kind) -> Color32 {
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

fn hash_text(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish().max(1)
}

/// Make the hidden lines of folded regions take no space: zero line height and
/// transparent text, so the TextEdit keeps the whole buffer but shows only the rest.
fn hide_folded_lines(job: &mut egui::text::LayoutJob, hidden: &[(usize, usize)]) {
    if hidden.is_empty() {
        return;
    }
    let text = &job.text;
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    // Byte ranges, from the start of the first hidden line through the newline ending the last.
    let spans: Vec<(usize, usize)> = hidden
        .iter()
        .filter(|(a, _)| *a < starts.len())
        .map(|&(a, b)| (starts[a], starts.get(b + 1).copied().unwrap_or(text.len())))
        .filter(|(a, b)| a < b)
        .collect();
    if spans.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(job.sections.len() + spans.len() * 2);
    for sec in std::mem::take(&mut job.sections) {
        let (mut a, b) = (sec.byte_range.start.0, sec.byte_range.end.0);
        let first = spans.partition_point(|s| s.1 <= a);
        for &(ha, hb) in &spans[first..] {
            if ha >= b {
                break;
            }
            if a < ha {
                let mut s = sec.clone();
                s.byte_range = egui::text::ByteIndex(a)..egui::text::ByteIndex(ha);
                out.push(s);
                a = ha;
            }
            let end = hb.min(b);
            if a < end {
                let mut s = sec.clone();
                s.byte_range = egui::text::ByteIndex(a)..egui::text::ByteIndex(end);
                s.leading_space = 0.0;
                s.format.line_height = Some(0.0);
                s.format.color = Color32::TRANSPARENT;
                s.format.background = Color32::TRANSPARENT;
                s.format.underline = egui::Stroke::NONE;
                s.format.strikethrough = egui::Stroke::NONE;
                out.push(s);
                a = end;
            }
        }
        if a < b {
            let mut s = sec;
            s.byte_range = egui::text::ByteIndex(a)..egui::text::ByteIndex(b);
            out.push(s);
        }
    }
    job.sections = out;
}

/// The Vim key for a key press, or None to leave it to the text widget (and the app's shortcuts).
/// Insert mode only takes Esc; printable keys arrive as text events.
fn vim_key(key: Key, m: Modifiers, insert: bool, completing: bool) -> Option<vim::VKey> {
    use vim::VKey;
    if m.mac_cmd || (m.command && cfg!(target_os = "macos")) {
        return None;
    }
    if m.ctrl {
        return match key {
            Key::OpenBracket => Some(VKey::Esc),
            Key::R | Key::D | Key::U | Key::F | Key::B | Key::A | Key::X if !insert => Some(VKey::Ctrl(key.name().chars().next()?.to_ascii_lowercase())),
            _ => None,
        };
    }
    if insert {
        return (key == Key::Escape && !m.alt && !completing).then_some(VKey::Esc);
    }
    if m.alt || (m.shift && !matches!(key, Key::Enter | Key::Escape)) {
        return None;
    }
    Some(match key {
        Key::Escape => VKey::Esc,
        Key::Enter => VKey::Enter,
        Key::Backspace => VKey::Backspace,
        Key::Delete => VKey::Delete,
        Key::Tab => VKey::Tab,
        Key::ArrowLeft => VKey::Left,
        Key::ArrowRight => VKey::Right,
        Key::ArrowUp => VKey::Up,
        Key::ArrowDown => VKey::Down,
        Key::Home => VKey::Home,
        Key::End => VKey::End,
        Key::PageUp => VKey::PageUp,
        Key::PageDown => VKey::PageDown,
        _ => return None,
    })
}

fn is_dark(t: &syntect::highlighting::Theme) -> bool {
    t.settings.background.map(|c| (0.299 * c.r as f32 + 0.587 * c.g as f32 + 0.114 * c.b as f32) < 128.0).unwrap_or(true)
}

/// Extra cursors of one editor view, kept in egui memory next to its TextEdit state.
/// `text_len` guards against edits made elsewhere (another pane, undo, a command):
/// when the text changed under them, the extra cursors are dropped.
#[derive(Clone, Default)]
struct MultiState {
    cursors: Cursors,
    text_len: usize,
}

fn multi_id(view: Id) -> Id {
    view.with("multi-cursor")
}

/// The primary selection of a TextEdit as (anchor, head).
fn primary_sel(ctx: &egui::Context, view: Id) -> Sel {
    egui::text_edit::TextEditState::load(ctx, view)
        .and_then(|s| s.cursor.char_range())
        .map(|r| Sel::new(r.secondary.index.0, r.primary.index.0))
        .unwrap_or_default()
}

/// Whether a view has more than one cursor right now.
fn has_extra_cursors(ctx: &egui::Context, view: Id, text: &str) -> bool {
    ctx.data(|m| m.get_temp::<MultiState>(multi_id(view))).is_some_and(|ms| ms.text_len == text.len() && ms.cursors.len() > 1)
}

/// All cursors of a view: the stored extra ones plus the TextEdit's own (primary) cursor.
fn load_cursors(ctx: &egui::Context, view: Id, text: &str) -> Cursors {
    let primary = primary_sel(ctx, view);
    match ctx.data(|m| m.get_temp::<MultiState>(multi_id(view))) {
        Some(ms) if ms.text_len == text.len() && ms.cursors.len() > 1 => {
            let mut c = ms.cursors;
            *c.sels.last_mut().unwrap() = primary;
            c.clamp(text.chars().count());
            c
        }
        _ => Cursors::one(primary),
    }
}

/// Remember a view's cursors; with `set_primary` also move the TextEdit's own cursor.
fn store_cursors(ctx: &egui::Context, view: Id, text: &str, cursors: Cursors, set_primary: bool) {
    if set_primary {
        let p = cursors.primary();
        let mut st = egui::text_edit::TextEditState::load(ctx, view).unwrap_or_default();
        st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(p.anchor), CCursor::new(p.head))));
        st.store(ctx, view);
    }
    if cursors.len() > 1 {
        ctx.data_mut(|m| m.insert_temp(multi_id(view), MultiState { cursors, text_len: text.len() }));
    } else {
        clear_cursors(ctx, view);
    }
}

fn clear_cursors(ctx: &egui::Context, view: Id) {
    ctx.data_mut(|m| m.remove_temp::<MultiState>(multi_id(view)));
}

/// Keyboard input for a view with several cursors. Typing, deleting, caret movement and
/// the clipboard are taken out of egui's queue (so the TextEdit never sees them) and
/// applied at every cursor. Returns true when the text changed.
fn multi_cursor_keys(ctx: &egui::Context, view: Id, text: &mut String, unit: &str) -> bool {
    use egui::Event;
    use multi_cursor::{Motion, Reach};
    let mac = cfg!(target_os = "macos");
    let mut cur = load_cursors(ctx, view, text);
    if cur.len() < 2 {
        return false;
    }
    let events = ctx.input_mut(|i| {
        let mut taken = Vec::new();
        i.events.retain(|e| {
            let take = match e {
                Event::Text(_) | Event::Paste(_) | Event::Copy | Event::Cut => true,
                Event::Key { key, pressed: true, modifiers, .. } => match key {
                    Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End => true,
                    Key::Backspace | Key::Delete | Key::Enter | Key::Tab | Key::Escape => !modifiers.ctrl || !mac,
                    _ => false,
                },
                _ => false,
            };
            if take {
                taken.push(e.clone());
            }
            !take
        });
        taken
    });
    let mut changed = false;
    for e in events {
        let edit: Option<(String, Cursors)> = match e {
            Event::Text(t) if t != "
" && t != "
" => Some(multi_cursor::insert(text, &cur, &t)),
            Event::Paste(t) => Some(multi_cursor::paste(text, &cur, &t)),
            Event::Copy => {
                ctx.copy_text(multi_cursor::copy(text, &cur));
                None
            }
            Event::Cut => {
                let (t, c, clip) = multi_cursor::cut(text, &cur);
                ctx.copy_text(clip);
                Some((t, c))
            }
            Event::Key { key, modifiers: m, .. } => {
                // Word steps use Alt on macOS and Ctrl elsewhere; Cmd on macOS goes to line/document edges.
                let word = if mac { m.alt } else { m.ctrl };
                let edge = mac && m.mac_cmd;
                match key {
                    Key::Escape => {
                        // Back to the primary cursor alone.
                        cur = Cursors::one(cur.primary());
                        ctx.memory_mut(|mem| mem.request_focus(view));
                        None
                    }
                    Key::Enter => Some(multi_cursor::newline(text, &cur, unit)),
                    Key::Tab if m.shift => Some(multi_cursor::outdent(text, &cur, unit)),
                    Key::Tab => Some(multi_cursor::indent(text, &cur, unit)),
                    Key::Backspace | Key::Delete => {
                        let reach = if edge { Reach::Line } else if word { Reach::Word } else { Reach::Char };
                        Some(multi_cursor::delete(text, &cur, key == Key::Delete, reach))
                    }
                    _ => {
                        let motion = match key {
                            Key::ArrowLeft if edge => Motion::Home,
                            Key::ArrowRight if edge => Motion::End,
                            Key::ArrowUp if edge => Motion::DocStart,
                            Key::ArrowDown if edge => Motion::DocEnd,
                            Key::ArrowLeft if word => Motion::WordLeft,
                            Key::ArrowRight if word => Motion::WordRight,
                            Key::ArrowLeft => Motion::Left,
                            Key::ArrowRight => Motion::Right,
                            Key::ArrowUp => Motion::Up,
                            Key::ArrowDown => Motion::Down,
                            Key::Home if m.command => Motion::DocStart,
                            Key::End if m.command => Motion::DocEnd,
                            Key::Home => Motion::Home,
                            _ => Motion::End,
                        };
                        cur = multi_cursor::move_all(text, &cur, motion, m.shift);
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some((t, c)) = edit {
            if t != *text {
                *text = t;
                changed = true;
            }
            cur = c;
        }
    }
    store_cursors(ctx, view, text, cur, true);
    changed
}

/// Shift+Alt+drag: one selection per line between `a` and `b` (galley coordinates), spanning
/// the same horizontal stretch on every line. Lines too short to reach it are skipped.
fn column_cursors(galley: &egui::Galley, text: &str, a: Vec2, b: Vec2) -> Cursors {
    let chars: Vec<char> = text.chars().collect();
    let lines = multi_cursor::Lines::new(&chars);
    let la = lines.line_of(galley.cursor_from_pos(a).index.0.min(chars.len()));
    let lb = lines.line_of(galley.cursor_from_pos(b).index.0.min(chars.len()));
    let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
    // The line under the pointer comes last, so it is the primary cursor.
    let order: Vec<usize> = if la <= lb { (la..=lb).collect() } else { (lb..=la).rev().collect() };
    let mut sels = Vec::new();
    for l in order {
        let (ls, le) = (lines.start(l), lines.end(l));
        let r = galley.pos_from_cursor(CCursor::new(ls));
        if r.height() < 1.0 {
            continue; // folded away
        }
        let end_x = galley.pos_from_cursor(CCursor::new(le)).left();
        if x1 - x0 > 1.0 && end_x < x0 - 1.0 {
            continue;
        }
        let y = r.center().y;
        let pick = |x: f32| galley.cursor_from_pos(Vec2::new(x, y)).index.0.clamp(ls, le);
        sels.push(Sel::new(pick(a.x), pick(b.x)));
    }
    if sels.is_empty() {
        return Cursors::one(Sel::caret(galley.cursor_from_pos(b).index.0.min(chars.len())));
    }
    Cursors::new(sels)
}

/// Draw the cursors egui's TextEdit doesn't know about: selections go into `slot` (behind
/// the text), carets on top. The primary cursor is drawn by the TextEdit itself, unless
/// `with_primary` (the TextEdit is not interactive during a column drag).
fn paint_cursors(ui: &Ui, slot: egui::layers::ShapeIdx, galley: &egui::Galley, gpos: egui::Pos2, text: &str, cur: &Cursors, with_primary: bool) {
    let clip = ui.clip_rect();
    let fill = ui.visuals().selection.bg_fill;
    let stroke = ui.visuals().text_cursor.stroke;
    let n = cur.len();
    let mut shapes = Vec::new();
    let mut lines = None;
    let pos = |c: usize| galley.pos_from_cursor(CCursor::new(c)).translate(gpos.to_vec2());
    let visible = |r: egui::Rect| r.height() >= 1.0 && r.bottom() >= clip.top() && r.top() <= clip.bottom();
    for (k, s) in cur.sels.iter().enumerate() {
        if k + 1 == n && !with_primary {
            continue;
        }
        let (a, b) = (pos(s.start()), pos(s.end()));
        if b.bottom() < clip.top() || a.top() > clip.bottom() {
            continue;
        }
        if !s.is_empty() {
            let lines = lines.get_or_insert_with(|| {
                let chars: Vec<char> = text.chars().collect();
                multi_cursor::Lines::new(&chars)
            });
            let (l0, l1) = (lines.line_of(s.start()), lines.line_of(s.end()));
            for l in l0..=l1 {
                let (x, y) = (pos(s.start().max(lines.start(l))), pos(s.end().min(lines.end(l))));
                if !visible(x) {
                    continue;
                }
                // A selected line break shows as a little extra width.
                let tail = if l < l1 { x.height() * 0.3 } else { 0.0 };
                if (x.top() - y.top()).abs() < 1.0 {
                    shapes.push(egui::Shape::rect_filled(egui::Rect::from_min_max(x.min, egui::pos2(y.left() + tail, x.bottom())), 0.0, fill));
                } else {
                    // A wrapped line: first and last row of it.
                    shapes.push(egui::Shape::rect_filled(egui::Rect::from_min_max(x.min, egui::pos2(gpos.x + galley.rect.right(), x.bottom())), 0.0, fill));
                    shapes.push(egui::Shape::rect_filled(egui::Rect::from_min_max(egui::pos2(gpos.x, y.top()), egui::pos2(y.left() + tail, y.bottom())), 0.0, fill));
                }
            }
        }
        let h = pos(s.head);
        if visible(h) {
            ui.painter().line_segment([egui::pos2(h.left(), h.top()), egui::pos2(h.left(), h.bottom())], stroke);
        }
    }
    ui.painter().set(slot, egui::Shape::Vec(shapes));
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
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // egui sizes its font atlas to the GPU's max texture side (16384 on Macs), so the
        // atlas can grow to hundreds of MB in RAM and VRAM. 2048 wide is plenty for text:
        // when it fills up egui simply clears it and re-rasterizes the glyphs in use.
        raw_input.max_texture_side = Some(raw_input.max_texture_side.map_or(2048, |m| m.min(2048)));
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_theme(&ctx);
        self.update_folds(&ctx);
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
        self.poll_extensions(&ctx);
        for ev in self.lsp.poll() {
            self.on_lsp(ev, &ctx);
        }
        for ev in self.debug.poll() {
            self.on_debug(ev, &ctx);
        }
        self.check_format_timeout(&ctx);

        // Claude Code: follow the open folder, apply what the background process reported.
        // (Claude Code runs locally, so it can't work in a remote folder.)
        self.claude.set_folder(self.ws.as_ref().filter(|w| !w.is_remote()).map(|w| w.root.clone()));
        let claude_actions = self.claude.poll();
        self.claude_actions(claude_actions);
        self.devices.open = self.settings.show_devices;
        // Simulators build and run locally, so a remote folder doesn't count as a project here.
        let root = self.ws.as_ref().filter(|w| !w.is_remote()).map(|w| w.root.clone());
        let dev_actions = self.devices.poll(&ctx, root.as_deref());
        self.device_actions(dev_actions);

        let title = match self.active() {
            Some(i) => format!("{}{} — {} — Polyglot", if self.docs[i].dirty() { "● " } else { "" }, self.docs[i].title, self.ws.as_ref().map(|w| w.name()).unwrap_or_default()),
            None => "Polyglot".into(),
        };
        if title != self.window_title {
            self.window_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }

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
                    if let Some(host) = remote::host_of(&ws.root) {
                        let r = ui.add(egui::Label::new(RichText::new(format!("ssh: {host}")).size(12.0).color(accent)).sense(Sense::click()))
                            .on_hover_text("Remote folder over SSH (click to connect somewhere else)");
                        if r.clicked() {
                            self.pending_cmds.push(Cmd::ConnectSsh);
                        }
                        ui.label(RichText::new("/").weak());
                    }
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
                if let Some(live) = &self.live {
                    let text = format!("Live · {}", live.port());
                    let font = FontId::proportional(12.0);
                    let tw = ui.painter().layout_no_wrap(text.clone(), font.clone(), Color32::WHITE).size().x;
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(tw + 34.0, 24.0), Sense::click());
                    ui.painter().rect_filled(rect, 12.0, if resp.hovered() { card.lerp_to_gamma(accent, 0.15) } else { card });
                    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.left_center() + Vec2::new(14.0, 0.0), Vec2::splat(14.0)), Icon::Broadcast, Color32::from_rgb(120, 200, 130));
                    ui.painter().text(rect.left_center() + Vec2::new(25.0, 0.0), egui::Align2::LEFT_CENTER, text, font, ui.visuals().text_color());
                    let n = live.clients();
                    let php = match live.php_path() { Some(p) => format!("PHP: {}", p.display()), None => "PHP: not installed".into() };
                    let tip = format!("{}\nServing {}\n{php}\n{n} browser tab{} live\nClick to open · right-click for more", live.url_for(None), live.root().display(), if n == 1 { "" } else { "s" });
                    let resp = resp.on_hover_text(tip);
                    if resp.clicked() {
                        self.pending_cmds.push(Cmd::OpenLiveRoot);
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Open in Browser").clicked() {
                            self.pending_cmds.push(Cmd::OpenLiveRoot);
                        }
                        if ui.button("Open Current File").clicked() {
                            self.pending_cmds.push(Cmd::GoLive);
                        }
                        if ui.button("Copy Address").clicked() {
                            ui.ctx().copy_text(live.url_for(None));
                        }
                        ui.separator();
                        if ui.button("Stop Live Server").clicked() {
                            self.pending_cmds.push(Cmd::StopLive);
                        }
                    });
                }
                // Search pill, centered in the window
                let full = ui.max_rect();
                let pill_w = (full.width() * 0.42).clamp(220.0, 520.0);
                let pill = egui::Rect::from_center_size(egui::pos2(full.center().x, full.center().y), Vec2::new(pill_w, 30.0));
                let debugging = self.debug.active();
                if debugging {
                    self.debug_pill(ui, full, accent, card);
                }
                let resp = ui.interact(if debugging { egui::Rect::NOTHING } else { pill }, Id::new("search-pill"), Sense::click());
                if !debugging {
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
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let r = icons::button(ui, Icon::Menu, 30.0, false, "Menu");
                    let keymap = self.keymap.clone();
                    egui::Popup::menu(&r).show(|ui| {
                        ui.set_min_width(230.0);
                        let mut item = |ui: &mut Ui, label: &str, cmd: Cmd| {
                            let s = keymap.iter().find(|c| c.0 == cmd).map(|c| ui.ctx().format_shortcut(&c.1)).unwrap_or_default();
                            if ui.add(egui::Button::new(label).shortcut_text(s).frame(false)).clicked() {
                                self.pending_cmds.push(cmd);
                                ui.close();
                            }
                        };
                        item(ui, "New File", Cmd::NewFile);
                        item(ui, "Open File…", Cmd::OpenFile);
                        item(ui, "Open Folder…", Cmd::OpenFolder);
                        item(ui, "Connect to SSH Host…", Cmd::ConnectSsh);
                        item(ui, "Save", Cmd::Save);
                        item(ui, "Save As…", Cmd::SaveAs);
                        item(ui, "Save All", Cmd::SaveAll);
                        ui.separator();
                        item(ui, "Find", Cmd::Find);
                        item(ui, "Go to Line…", Cmd::GotoLine);
                        item(ui, "Go to Symbol…", Cmd::GotoSymbol);
                        item(ui, "Toggle Comment", Cmd::ToggleComment);
                        ui.separator();
                        item(ui, "Terminal", Cmd::ToggleTerminal);
                        item(ui, "New Terminal", Cmd::NewTerminal);
                        item(ui, "Start Debugging", Cmd::DebugStart);
                        item(ui, "Toggle Breakpoint", Cmd::ToggleBreakpoint);
                        item(ui, "Debug Console", Cmd::ToggleDebugConsole);
                        item(ui, "Simulators", Cmd::ToggleDevices);
                        item(ui, "Git: Commit", Cmd::GitCommit);
                        item(ui, "Git: Pull", Cmd::GitPull);
                        item(ui, "Git: Push", Cmd::GitPush);
                        ui.separator();
                        item(ui, "Language Mode…", Cmd::PickLanguage);
                        item(ui, "Word Wrap", Cmd::ToggleWrap);
                        item(ui, "Minimap", Cmd::ToggleMinimap);
                        item(ui, "Breadcrumbs", Cmd::ToggleBreadcrumbs);
                        item(ui, "Outline", Cmd::ShowOutline);
                        item(ui, "Auto Save", Cmd::ToggleAutoSave);
                        item(ui, "Zoom In", Cmd::ZoomIn);
                        item(ui, "Zoom Out", Cmd::ZoomOut);
                        ui.separator();
                        item(ui, "Open with Live Server", Cmd::GoLive);
                        item(ui, "Build a Feature…", Cmd::BuildFeature);
                        item(ui, "All Commands…", Cmd::Palette);
                        item(ui, "Settings", Cmd::OpenSettings);
                        item(ui, "Keyboard Shortcuts", Cmd::OpenKeybindings);
                        item(ui, "Supported Languages", Cmd::ShowLanguages);
                        ui.separator();
                        item(ui, "Quit", Cmd::Quit);
                    });
                    let kb = self.shortcut_text(ui.ctx(), Cmd::OpenSettings);
                    if icons::button(ui, Icon::Gear, 30.0, self.settings_screen.is_some(), &format!("Settings ({kb})")).clicked() {
                        self.pending_cmds.push(Cmd::OpenSettings);
                    }
                    let live_on = self.live.is_some();
                    let tip = if live_on { "Stop Live Server" } else { "Go Live: open this folder in the browser, reloading on save (runs PHP too)" };
                    if icons::button(ui, Icon::Broadcast, 30.0, live_on, tip).clicked() {
                        self.pending_cmds.push(if live_on { Cmd::StopLive } else { Cmd::GoLive });
                    }
                    let busy = self.forge.busy();
                    if icons::button(ui, Icon::Sparkle, 30.0, self.forge.open || busy, if busy { "Building a feature…" } else { "Build a feature" }).clicked() {
                        self.pending_cmds.push(Cmd::BuildFeature);
                    }
                    let kb = ui.ctx().format_shortcut(&KeyboardShortcut::new(CMD_SHIFT, Key::D));
                    let r = icons::button(ui, Icon::Phone, 30.0, self.settings.show_devices, &format!("iOS / Android simulators ({kb})"));
                    if self.devices.busy() && !self.settings.show_devices {
                        ui.painter().circle_filled(r.rect.right_top() + Vec2::new(-7.0, 7.0), 3.5, accent);
                    }
                    if r.clicked() {
                        self.pending_cmds.push(Cmd::ToggleDevices);
                    }
                    let r = icons::button(ui, Icon::Claude, 30.0, self.settings.show_claude, "Claude Code");
                    if self.claude.busy() && !self.settings.show_claude {
                        ui.painter().circle_filled(r.rect.right_top() + Vec2::new(-7.0, 7.0), 3.5, claude::CLAUDE_COLOR);
                    }
                    if r.clicked() {
                        self.pending_cmds.push(Cmd::ToggleClaude);
                    }
                    let kb = ui.ctx().format_shortcut(&KeyboardShortcut::new(CTRL, Key::Backtick));
                    if icons::button(ui, Icon::Terminal, 30.0, self.term.open, &format!("Terminal ({kb})")).clicked() {
                        if self.term.open { self.term.open = false } else { self.pending_cmds.push(Cmd::ToggleTerminal) }
                    }
                    if icons::button(ui, Icon::Palette, 30.0, false, "Color theme").clicked() {
                        self.pending_cmds.push(Cmd::PickTheme);
                    }
                    let on = self.settings.show_sidebar && self.side == SideView::Debug;
                    let r = icons::button(ui, Icon::Bug, 30.0, on, "Run and Debug");
                    if self.debug.active() && !on {
                        ui.painter().circle_filled(r.rect.right_top() + Vec2::new(-7.0, 7.0), 3.5, Color32::from_rgb(246, 190, 72));
                    }
                    if r.clicked() {
                        if on { self.settings.show_sidebar = false } else { self.pending_cmds.push(Cmd::ShowDebug) }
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
                            // Four labelled segments and square ones for Debug and Extensions.
                            let ext_w = 28.0;
                            let w = ((ui.available_width() - 20.0 - 2.0 * ext_w) / 4.0).floor();
                            let n = self.git.status.as_ref().map(|s| s.changes.len()).unwrap_or(0);
                            let git_label = if n > 0 { format!("Git · {n}") } else { "Git".to_string() };
                            for (label, view) in [("Files".to_string(), SideView::Explorer), ("Search".to_string(), SideView::Search), (git_label, SideView::Git), ("Outline".to_string(), SideView::Outline), (String::new(), SideView::Debug), (String::new(), SideView::Extensions)] {
                                let is_ext = view == SideView::Extensions;
                                let is_debug = view == SideView::Debug;
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(if is_ext || is_debug { ext_w } else { w }, 26.0), Sense::click());
                                let resp = if is_ext { resp.on_hover_text("Extensions") } else if is_debug { resp.on_hover_text("Run and Debug") } else { resp };
                                let on = self.side == view;
                                if on {
                                    ui.painter().rect_filled(rect, 8.0, accent.gamma_multiply(0.18));
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(rect, 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
                                }
                                let fg = if on { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.6) };
                                if is_debug {
                                    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.center(), Vec2::splat(15.0)), Icon::Bug, fg);
                                    if self.debug.active() {
                                        ui.painter().circle_filled(rect.right_top() + Vec2::new(-6.0, 6.0), 3.0, Color32::from_rgb(246, 190, 72));
                                    }
                                } else if is_ext {
                                    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.center(), Vec2::splat(15.0)), Icon::Blocks, fg);
                                    if self.ext.problem_count() + self.hl.problems.len() > 0 {
                                        ui.painter().circle_filled(rect.right_top() + Vec2::new(-6.0, 6.0), 3.0, severity_color(2));
                                    }
                                } else {
                                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, FontId::proportional(12.5), fg);
                                }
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
                            SideView::Debug => self.debug_side_ui(ui, accent),
                            SideView::Extensions => self.extensions_ui(ui, accent),
                            SideView::Outline => self.outline_ui(ui, accent),
                        }
                    });
                });
        }

        // ---- Claude Code: a floating card on the right
        if self.settings.show_claude {
            let editor = self.editor_context(&ctx);
            let mut actions = vec![];
            egui::Panel::right("claude").default_size(400.0).size_range(300.0..=800.0).resizable(true).show_separator_line(false)
                .frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 4, right: 10, top: 4, bottom: 10 }))
                .show(ui, |ui| {
                    egui::Frame::new().fill(card).corner_radius(14.0).inner_margin(egui::Margin { left: 12, right: 12, top: 10, bottom: 10 }).show(ui, |ui| {
                        ui.set_min_height(ui.available_height());
                        ui.set_max_width(ui.available_width());
                        actions = self.claude.ui(ui, accent, &editor);
                    });
                });
            self.claude_actions(actions);
        }
        // ---- Debug console: a floating card under the editor
        if self.dbg.console_open {
            let max_h = (ctx.content_rect().height() * 0.6).max(140.0);
            egui::Panel::bottom("debug-console").default_size(200.0).size_range(100.0..=max_h).resizable(true).show_separator_line(false)
                .frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 6, right: 10, top: 2, bottom: if self.term.open { 2 } else { 10 } }))
                .show(ui, |ui| {
                    egui::Frame::new().fill(editor_bg).corner_radius(14.0).inner_margin(egui::Margin { left: 10, right: 8, top: 6, bottom: 6 }).show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        self.debug_console_ui(ui, accent);
                    });
                });
        }
        // ---- iOS / Android simulators: a floating card on the right
        if self.settings.show_devices {
            let mut actions = vec![];
            egui::Panel::right("devices").default_size(380.0).size_range(300.0..=900.0).resizable(true).show_separator_line(false)
                .frame(egui::Frame::new().fill(desk).inner_margin(egui::Margin { left: 4, right: 10, top: 4, bottom: 10 }))
                .show(ui, |ui| {
                    egui::Frame::new().fill(card).corner_radius(14.0).inner_margin(egui::Margin { left: 12, right: 12, top: 10, bottom: 10 }).show(ui, |ui| {
                        ui.set_min_height(ui.available_height());
                        ui.set_max_width(ui.available_width());
                        actions = self.devices.ui(ui, accent);
                    });
                });
            self.device_actions(actions);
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

        let editor_bottom = if self.term.open || self.dbg.console_open { 4 } else { 10 };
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

        self.run_vim_actions(&ctx);
        if self.palette.is_some() {
            self.palette_ui(&ctx);
        }
        self.settings_screen_ui(&ctx, accent);
        self.forge_ui(&ctx, accent);
        self.modal_ui(&ctx);
        if let Some(dlg) = &mut self.connect {
            match dlg.ui(&ctx, accent, &self.settings.recent_remotes) {
                remote_ui::Outcome::Open => {}
                remote_ui::Outcome::Closed => self.connect = None,
                remote_ui::Outcome::Connected(root) => {
                    self.connect = None;
                    self.open_folder(root);
                }
            }
        }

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
                    // An anchored area starts out narrow: give longer messages room before wrapping.
                    let w = ui.painter().layout_no_wrap(msg.clone(), egui::TextStyle::Body.resolve(ui.style()), Color32::WHITE).size().x;
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width(w.min(460.0));
                        ui.label(msg)
                    });
                });
                let _ = screen;
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }

        for c in std::mem::take(&mut self.pending_cmds) {
            self.run(c, &ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Stops PHP's server too, so it doesn't outlive the editor.
        self.live = None;
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let mut s = self.settings.clone();
        s.claude_mode = self.claude.mode;
        if let Some(Palette { mode: PalMode::Themes { original }, .. }) = &self.palette {
            s.theme = original.clone(); // don't persist a theme that is only being previewed
        }
        s.breakpoints = self.debug.breakpoints.iter().map(|(p, l)| (p.clone(), l.clone())).collect();
        eframe::set_value(storage, eframe::APP_KEY, &s);
    }
}

// ------------------------------------------------------------------ language server helpers

fn refilter(cp: &mut Completion, prefix: &str) {
    let first = prefix.chars().next().map(|c| c.to_lowercase().to_string());
    let mut v: Vec<(i32, usize)> = cp
        .items
        .iter()
        .enumerate()
        .filter_map(|(i, it)| {
            if prefix.is_empty() {
                return Some((0, i));
            }
            if let Some(f) = &first {
                if !it.filter.to_lowercase().contains(f.as_str()) {
                    return None;
                }
            }
            fuzzy(prefix, &it.filter).map(|(score, _)| (score, i))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| cp.items[a.1].sort.cmp(&cp.items[b.1].sort)));
    cp.shown = v.into_iter().take(300).map(|x| x.1).collect();
    cp.sel = cp.shown.iter().position(|&k| cp.items[k].preselect).unwrap_or(0);
    cp.scroll = true;
}

fn accept_completion(ctx: &egui::Context, d: &mut Doc, cp: &Completion, k: usize) {
    // `cp.doc` is the editor view (pane) the suggestions were opened in.
    let cursor = TextEditStateExt::selection(ctx, cp.doc).1;
    let (text, sel) = lsp::apply_completion(&d.text, &cp.items[k], cursor, cp.anchor, cp.enc);
    d.text = text;
    let mut st = egui::text_edit::TextEditState::load(ctx, cp.doc).unwrap_or_default();
    st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(sel.0), CCursor::new(sel.1))));
    st.store(ctx, cp.doc);
    d.jump = Some(sel);
}

fn squiggle(p: &egui::Painter, x0: f32, x1: f32, y: f32, color: Color32) {
    let mut pts = vec![];
    let mut x = x0;
    let mut up = true;
    while x <= x1 + 0.1 {
        pts.push(egui::pos2(x, if up { y - 1.5 } else { y + 0.5 }));
        x += 2.0;
        up = !up;
    }
    if pts.len() >= 2 {
        p.add(egui::Shape::line(pts, egui::Stroke::new(1.0, color)));
    }
}

/// A small Markdown subset for hover text: code fences in the code font, rules, and
/// plain paragraphs with the emphasis markers removed.
fn render_markdown(ui: &mut Ui, md: &str, code_font: &FontId, code_color: Color32) {
    let mut in_code = false;
    let mut buf = String::new();
    let flush = |ui: &mut Ui, buf: &mut String, code: bool| {
        let t = buf.trim_matches('\n');
        if !t.trim().is_empty() {
            if code {
                ui.label(RichText::new(t).font(code_font.clone()).color(code_color));
            } else {
                let clean = t.replace("**", "").replace("__", "").replace('`', "").replace("\\_", "_").replace("\\*", "*");
                let clean: Vec<&str> = clean.lines().map(|l| l.trim_start_matches('#').trim_start()).collect();
                ui.label(clean.join("\n"));
            }
        }
        buf.clear();
    };
    for (n, line) in md.lines().enumerate() {
        if n > 80 {
            buf.push_str("…");
            break;
        }
        if line.trim_start().starts_with("```") {
            flush(ui, &mut buf, in_code);
            in_code = !in_code;
            continue;
        }
        if !in_code && matches!(line.trim(), "---" | "***" | "___") {
            flush(ui, &mut buf, false);
            ui.separator();
            continue;
        }
        buf.push_str(line);
        buf.push('\n');
    }
    flush(ui, &mut buf, in_code);
}
