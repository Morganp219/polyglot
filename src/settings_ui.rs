//! The settings screen: searchable settings and a keyboard shortcuts editor.
//! (A child module of `app`, so it can reach the app's private state.)

use super::*;
use crate::keymap;

#[derive(Clone, Copy, PartialEq)]
pub enum Tab {
    Settings,
    Keys,
}

pub struct SettingsScreen {
    pub tab: Tab,
    pub query: String,
    /// The command whose shortcut is being recorded.
    pub recording: Option<Cmd>,
    focus: bool,
    /// Section to scroll to (clicked in the side list).
    jump: Option<&'static str>,
}

/// One setting: where it lives, how it's described, and how to edit it.
struct Def {
    section: &'static str,
    title: &'static str,
    desc: &'static str,
    /// Extra words the search should find it by.
    keywords: &'static str,
    kind: Kind,
}

enum Kind {
    Bool(fn(&mut Settings) -> &mut bool),
    Float(fn(&mut Settings) -> &mut f32, f32, f32),
    Int(fn(&mut Settings) -> &mut usize, usize, usize),
    Theme,
    ClaudeMode,
    Path(fn(&mut Settings) -> &mut Option<String>, &'static str),
}

const SECTIONS: &[&str] = &["Editor", "Appearance", "Files", "Vim", "Language Servers", "Claude Code"];

fn defs() -> Vec<Def> {
    vec![
        Def { section: "Editor", title: "Font Size", desc: "Size of the code font, in points. Cmd + and Cmd − change it too.", keywords: "zoom text", kind: Kind::Float(|s| &mut s.font_size, 8.0, 40.0) },
        Def { section: "Editor", title: "Tab Size", desc: "Columns per indentation level.", keywords: "indent width spaces", kind: Kind::Int(|s| &mut s.tab_size, 1, 16) },
        Def { section: "Editor", title: "Insert Spaces", desc: "Indent with spaces instead of tab characters.", keywords: "tabs indentation soft", kind: Kind::Bool(|s| &mut s.insert_spaces) },
        Def { section: "Editor", title: "Word Wrap", desc: "Wrap long lines at the edge of the editor instead of scrolling sideways.", keywords: "wrap lines", kind: Kind::Bool(|s| &mut s.word_wrap) },
        Def { section: "Editor", title: "Minimap", desc: "Show a zoomed-out view of the file beside the editor.", keywords: "overview scrollbar", kind: Kind::Bool(|s| &mut s.minimap) },
        Def { section: "Editor", title: "Relative Line Numbers", desc: "Number lines by their distance from the cursor line, so counts like 5j are easy to read off.", keywords: "gutter rnu relativenumber", kind: Kind::Bool(|s| &mut s.relative_line_numbers) },
        Def { section: "Appearance", title: "Color Theme", desc: "Colors for the editor and the whole window.", keywords: "dark light colors", kind: Kind::Theme },
        Def { section: "Editor", title: "Breadcrumbs", desc: "Show the file > class > function path above the editor.", keywords: "outline path symbols", kind: Kind::Bool(|s| &mut s.breadcrumbs) },
        Def { section: "Appearance", title: "Show Side Bar", desc: "Show the Files / Search / Git card on the left.", keywords: "explorer sidebar panel", kind: Kind::Bool(|s| &mut s.show_sidebar) },
        Def { section: "Files", title: "Auto Save", desc: "Save files shortly after you stop typing.", keywords: "autosave save", kind: Kind::Bool(|s| &mut s.auto_save) },
        Def {
            section: "Vim",
            title: "Vim Mode",
            desc: "Edit with Vim keys: normal, insert and visual modes, operators and motions (d, c, y, w, b, e, f, t, %, …), text objects (iw, i\", i(, ap), counts, registers, . repeat, / search, and : commands like :w, :q, :%s/a/b/g. The mode shows in the status bar.",
            keywords: "vi modal keys normal insert visual",
            kind: Kind::Bool(|s| &mut s.vim_mode),
        },
        Def { section: "Files", title: "Format on Save", desc: "Format the file with its language server when you save it.", keywords: "formatter prettier rustfmt", kind: Kind::Bool(|s| &mut s.format_on_save) },
        Def { section: "Language Servers", title: "Language Servers", desc: "Completions, hover, go to definition and problems from language servers installed on this computer. Overrides go in ~/.config/polyglot/lsp.json.", keywords: "lsp completion intellisense diagnostics", kind: Kind::Bool(|s| &mut s.lsp) },
        Def { section: "Claude Code", title: "Permission Mode", desc: "What Claude Code may do without asking.", keywords: "claude ai agent", kind: Kind::ClaudeMode },
        Def { section: "Claude Code", title: "Path to claude", desc: "Leave empty to find the claude command automatically.", keywords: "claude cli binary", kind: Kind::Path(|s| &mut s.claude_path, "found automatically") },
    ]
}

/// A stable name for a command, used as its key in saved keybindings.
pub fn cmd_id(cmd: Cmd) -> String {
    format!("{cmd:?}")
}

fn default_shortcut(cmd: Cmd) -> Option<KeyboardShortcut> {
    COMMANDS.iter().find(|c| c.0 == cmd).and_then(|c| c.2)
}

fn matches(query: &str, hay: &[&str]) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    q.split_whitespace().all(|w| hay.iter().any(|h| h.to_lowercase().contains(w)))
}

/// An iOS-style switch.
fn switch(ui: &mut Ui, on: &mut bool, accent: Color32) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(36.0, 20.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let off = ui.visuals().widgets.inactive.bg_fill;
    ui.painter().rect_filled(rect, 10.0, off.lerp_to_gamma(accent, t));
    let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), 7.5, Color32::WHITE);
    resp
}

impl App {
    /// Shortcuts in effect: the defaults with the user's overrides applied.
    pub(super) fn rebuild_keymap(&mut self) {
        let mut v = vec![];
        for (cmd, _, def) in COMMANDS {
            let s = match self.settings.keybindings.get(&cmd_id(*cmd)) {
                Some(text) => keymap::parse(text),
                None => *def,
            };
            if let Some(s) = s {
                v.push((*cmd, s));
            }
        }
        // More modifiers first, so Cmd+Shift+S isn't taken by Cmd+S (stable: keeps the table's order otherwise).
        v.sort_by_key(|(_, s)| std::cmp::Reverse(keymap::specificity(s)));
        self.keymap = v;
    }

    pub(super) fn shortcut(&self, cmd: Cmd) -> Option<KeyboardShortcut> {
        self.keymap.iter().find(|k| k.0 == cmd).map(|k| k.1)
    }

    pub(super) fn shortcut_text(&self, ctx: &egui::Context, cmd: Cmd) -> String {
        self.shortcut(cmd).map(|s| ctx.format_shortcut(&s)).unwrap_or_default()
    }

    fn set_binding(&mut self, cmd: Cmd, s: Option<KeyboardShortcut>) {
        let id = cmd_id(cmd);
        let def = default_shortcut(cmd);
        let same_as_default = match (&s, &def) {
            (Some(a), Some(b)) => keymap::same(a, b),
            (None, None) => true,
            _ => false,
        };
        if same_as_default {
            self.settings.keybindings.remove(&id);
        } else {
            self.settings.keybindings.insert(id, s.map(|s| keymap::to_string(&s)).unwrap_or_default());
        }
        self.rebuild_keymap();
    }

    pub(super) fn open_settings(&mut self, keys: bool) {
        let tab = if keys { Tab::Keys } else { Tab::Settings };
        match &mut self.settings_screen {
            Some(s) if s.tab == tab => self.settings_screen = None,
            Some(s) => {
                s.tab = tab;
                s.query.clear();
                s.focus = true;
            }
            None => self.settings_screen = Some(SettingsScreen { tab, query: String::new(), recording: None, focus: true, jump: None }),
        }
        self.palette = None;
    }

    pub(super) fn settings_screen_ui(&mut self, ctx: &egui::Context, accent: Color32) {
        let Some(mut sc) = self.settings_screen.take() else { return };
        let mut close = false;

        // Recording a shortcut: the next key press (with a modifier) becomes the binding.
        if let Some(cmd) = sc.recording {
            let mut got: Option<Option<KeyboardShortcut>> = None;
            ctx.input_mut(|i| {
                for ev in &i.events {
                    if let egui::Event::Key { key, pressed: true, modifiers, .. } = ev {
                        if *key == Key::Escape && !modifiers.any() {
                            got = Some(None);
                            break;
                        }
                        if let Some(s) = keymap::from_press(*key, *modifiers) {
                            got = Some(Some(s));
                            break;
                        }
                    }
                }
                // Nothing else sees keys while recording.
                i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_)));
            });
            match got {
                Some(Some(s)) => {
                    sc.recording = None;
                    let clash: Vec<&str> = self.keymap.iter().filter(|(c, k)| *c != cmd && keymap::same(k, &s)).filter_map(|(c, _)| COMMANDS.iter().find(|x| x.0 == *c).map(|x| x.1)).collect();
                    self.set_binding(cmd, Some(s));
                    if !clash.is_empty() {
                        self.notify(format!("{} is also used by {}", ctx.format_shortcut(&s), clash.join(", ")));
                    }
                }
                Some(None) => sc.recording = None,
                None => {}
            }
        }

        let screen = ctx.content_rect();
        let size = Vec2::new((screen.width() - 60.0).clamp(360.0, 920.0), (screen.height() - 90.0).clamp(300.0, 660.0));
        let card = ctx.global_style().visuals.window_fill;
        let frame = egui::Frame::new().fill(card).corner_radius(16.0).inner_margin(egui::Margin::same(16)).stroke(ctx.global_style().visuals.window_stroke);
        let resp = egui::Modal::new(Id::new("settings-screen")).frame(frame).show(ctx, |ui| {
            ui.set_width(size.x);
            ui.set_height(size.y);
            // Header: title, tab switch, close
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                icons::paint(ui.painter(), r, Icon::Gear, accent);
                ui.label(RichText::new("Settings").size(18.0).family(egui::FontFamily::Name("bold".into())));
                ui.add_space(14.0);
                for (label, tab) in [("General", Tab::Settings), ("Keyboard Shortcuts", Tab::Keys)] {
                    let font = FontId::proportional(13.0);
                    let w = ui.painter().layout_no_wrap(label.into(), font.clone(), Color32::WHITE).size().x + 24.0;
                    let (rect, r) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
                    let on = sc.tab == tab;
                    if on {
                        ui.painter().rect_filled(rect, 14.0, accent.gamma_multiply(0.2));
                    } else if r.hovered() {
                        ui.painter().rect_filled(rect, 14.0, ui.visuals().widgets.hovered.weak_bg_fill);
                    }
                    let fg = if on { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.65) };
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, font, fg);
                    if r.clicked() && !on {
                        sc.tab = tab;
                        sc.query.clear();
                        sc.recording = None;
                        sc.focus = true;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icons::button(ui, Icon::Close, 26.0, false, "Close (Esc)").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(10.0);
            // Search
            let hint = match sc.tab {
                Tab::Settings => "Search settings",
                Tab::Keys => "Search commands or keys",
            };
            let search_rect = ui.allocate_space(Vec2::new(ui.available_width(), 32.0)).1;
            ui.painter().rect_filled(search_rect, 16.0, ui.visuals().extreme_bg_color);
            ui.painter().rect_stroke(search_rect, 16.0, egui::Stroke::new(1.0, accent.gamma_multiply(0.5)), egui::StrokeKind::Inside);
            icons::paint(ui.painter(), egui::Rect::from_center_size(search_rect.left_center() + Vec2::new(18.0, 0.0), Vec2::splat(15.0)), Icon::Search, ui.visuals().text_color().gamma_multiply(0.6));
            let field = search_rect.shrink2(Vec2::new(0.0, 6.0)).with_min_x(search_rect.left() + 34.0).with_max_x(search_rect.right() - 12.0);
            let te = ui.put(field, TextEdit::singleline(&mut sc.query).hint_text(hint).frame(egui::Frame::NONE).id(Id::new("settings-search")));
            if sc.focus {
                te.request_focus();
                sc.focus = false;
            }
            ui.add_space(12.0);
            match sc.tab {
                Tab::Settings => self.settings_tab(ui, &mut sc, accent),
                Tab::Keys => self.keys_tab(ui, &mut sc, accent),
            }
        });
        if resp.should_close() && sc.recording.is_none() && !ctx.input(|i| i.pointer.any_down()) {
            close = true;
        }
        // Keep Claude Code's own copy of its settings in step.
        self.claude.mode = self.settings.claude_mode;
        self.claude.claude_path = self.settings.claude_path.clone().filter(|p| !p.trim().is_empty());
        if !close {
            self.settings_screen = Some(sc);
        }
    }

    fn settings_tab(&mut self, ui: &mut Ui, sc: &mut SettingsScreen, accent: Color32) {
        self.settings.claude_mode = self.claude.mode;
        let defs = defs();
        let shown: Vec<&Def> = defs.iter().filter(|d| matches(&sc.query, &[d.section, d.title, d.desc, d.keywords])).collect();
        let defaults = Settings::default();
        ui.horizontal_top(|ui| {
            // Section list
            ui.vertical(|ui| {
                ui.set_width(170.0);
                for sec in SECTIONS {
                    let n = shown.iter().filter(|d| d.section == *sec).count();
                    let (rect, r) = ui.allocate_exact_size(Vec2::new(170.0, 30.0), Sense::click());
                    if r.hovered() && n > 0 {
                        ui.painter().rect_filled(rect, 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
                    }
                    let fg = if n > 0 { ui.visuals().text_color() } else { ui.visuals().text_color().gamma_multiply(0.35) };
                    ui.painter().text(rect.left_center() + Vec2::new(10.0, 0.0), egui::Align2::LEFT_CENTER, *sec, FontId::proportional(13.0), fg);
                    if !sc.query.trim().is_empty() && n > 0 {
                        ui.painter().text(rect.right_center() - Vec2::new(10.0, 0.0), egui::Align2::RIGHT_CENTER, n.to_string(), FontId::proportional(11.5), accent);
                    }
                    if r.clicked() && n > 0 {
                        sc.jump = Some(sec);
                    }
                }
            });
            ui.add_space(12.0);
            ScrollArea::vertical().id_salt("settings-list").auto_shrink(false).show(ui, |ui| ui.vertical(|ui| {
                ui.set_width(ui.available_width() - 8.0);
                if shown.is_empty() {
                    ui.add_space(30.0);
                    ui.vertical_centered(|ui| ui.label(RichText::new(format!("No settings match \"{}\"", sc.query.trim())).weak()));
                }
                for sec in SECTIONS {
                    let rows: Vec<&&Def> = shown.iter().filter(|d| d.section == *sec).collect();
                    if rows.is_empty() {
                        continue;
                    }
                    let h = ui.label(RichText::new(*sec).size(15.0).family(egui::FontFamily::Name("bold".into())));
                    if sc.jump == Some(sec) {
                        h.scroll_to_me(Some(Align::TOP));
                        sc.jump = None;
                    }
                    ui.add_space(4.0);
                    for d in rows {
                        self.setting_row(ui, d, &defaults, accent);
                    }
                    ui.add_space(14.0);
                }
            }));
        });
    }

    fn setting_row(&mut self, ui: &mut Ui, d: &Def, defaults: &Settings, accent: Color32) {
        let mut def = defaults.clone();
        let modified = match &d.kind {
            Kind::Bool(f) => *f(&mut self.settings) != *f(&mut def),
            Kind::Float(f, ..) => *f(&mut self.settings) != *f(&mut def),
            Kind::Int(f, ..) => *f(&mut self.settings) != *f(&mut def),
            Kind::Theme => self.settings.theme != def.theme,
            Kind::ClaudeMode => self.settings.claude_mode != def.claude_mode,
            Kind::Path(f, _) => f(&mut self.settings).as_deref().unwrap_or("").trim() != f(&mut def).as_deref().unwrap_or(""),
        };
        let frame = egui::Frame::new().inner_margin(egui::Margin { left: 12, right: 10, top: 8, bottom: 9 }).corner_radius(10.0).fill(ui.visuals().faint_bg_color);
        let r = frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                let control_w = 230.0;
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - control_w - 12.0).max(160.0));
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(d.title).strong());
                        if modified {
                            ui.label(RichText::new("Modified").size(11.0).color(accent));
                            if ui.add(egui::Label::new(RichText::new("Reset").size(11.0).underline().weak()).sense(Sense::click())).on_hover_text("Back to the default").clicked() {
                                match &d.kind {
                                    Kind::Bool(f) => *f(&mut self.settings) = *f(&mut def),
                                    Kind::Float(f, ..) => *f(&mut self.settings) = *f(&mut def),
                                    Kind::Int(f, ..) => *f(&mut self.settings) = *f(&mut def),
                                    Kind::Theme => self.settings.theme = def.theme.clone(),
                                    Kind::ClaudeMode => self.settings.claude_mode = def.claude_mode,
                                    Kind::Path(f, _) => *f(&mut self.settings) = None,
                                }
                            }
                        }
                    });
                    ui.add(egui::Label::new(RichText::new(d.desc).size(12.0).weak()).wrap());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| match &d.kind {
                    Kind::Bool(f) => {
                        let v = f(&mut self.settings);
                        let before = *v;
                        switch(ui, v, accent);
                        if d.title == "Vim Mode" && *v != before {
                            self.vim = Vim::new();
                        }
                    }
                    Kind::Float(f, lo, hi) => {
                        ui.add(egui::Slider::new(f(&mut self.settings), *lo..=*hi).step_by(1.0).suffix(" pt"));
                    }
                    Kind::Int(f, lo, hi) => {
                        ui.add(egui::Slider::new(f(&mut self.settings), *lo..=*hi));
                    }
                    Kind::Theme => {
                        let names = self.hl.theme_names.clone();
                        egui::ComboBox::from_id_salt("settings-theme").width(control_w).selected_text(self.settings.theme.clone()).show_ui(ui, |ui| {
                            for n in names {
                                let on = self.settings.theme == n;
                                if ui.selectable_label(on, &n).clicked() {
                                    self.settings.theme = n;
                                }
                            }
                        });
                    }
                    Kind::ClaudeMode => {
                        let modes = [claude::Mode::Ask, claude::Mode::AcceptEdits, claude::Mode::Plan];
                        let label = |m: claude::Mode| match m {
                            claude::Mode::Ask => "Ask before edits",
                            claude::Mode::AcceptEdits => "Edit automatically",
                            claude::Mode::Plan => "Plan only",
                        };
                        egui::ComboBox::from_id_salt("settings-claude-mode").width(control_w).selected_text(label(self.settings.claude_mode)).show_ui(ui, |ui| {
                            for m in modes {
                                ui.selectable_value(&mut self.settings.claude_mode, m, label(m));
                            }
                        });
                    }
                    Kind::Path(f, hint) => {
                        let v = f(&mut self.settings);
                        let mut text = v.clone().unwrap_or_default();
                        if ui.add(TextEdit::singleline(&mut text).hint_text(*hint).desired_width(control_w)).changed() {
                            *v = if text.trim().is_empty() { None } else { Some(text) };
                        }
                    }
                });
            });
        });
        if modified {
            let rect = r.response.rect;
            ui.painter().rect_filled(egui::Rect::from_min_size(rect.left_top() + Vec2::new(0.0, 8.0), Vec2::new(3.0, rect.height() - 16.0)), 1.5, accent);
        }
        ui.add_space(6.0);
    }

    fn keys_tab(&mut self, ui: &mut Ui, sc: &mut SettingsScreen, accent: Color32) {
        let ctx = ui.ctx().clone();
        let n_custom = self.settings.keybindings.len();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Click a shortcut to change it, then press the new keys. Esc cancels.").size(12.0).weak());
            if n_custom > 0 {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button(format!("Reset all ({n_custom})")).clicked() {
                        self.settings.keybindings.clear();
                        self.rebuild_keymap();
                    }
                });
            }
        });
        if self.settings.vim_mode {
            ui.label(RichText::new("Vim mode is on: in normal mode the editor takes plain keys, but every shortcut here still works.").size(12.0).color(accent));
        }
        ui.add_space(6.0);
        // Count how often each key is used, to flag clashes.
        let mut used: HashMap<String, usize> = HashMap::new();
        for (_, s) in &self.keymap {
            *used.entry(keymap::to_string(s)).or_default() += 1;
        }
        let mut actions: Vec<(Cmd, Option<Option<KeyboardShortcut>>)> = vec![]; // (cmd, Some(new) | None = record)
        let mut rows: Vec<(Cmd, &str)> = COMMANDS.iter().map(|c| (c.0, c.1)).collect();
        rows.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        ScrollArea::vertical().id_salt("keys-list").auto_shrink(false).show(ui, |ui| {
            ui.set_width(ui.available_width() - 8.0);
            let mut any = false;
            for (cmd, label) in rows {
                let s = self.shortcut(cmd);
                let shown_key = s.map(|s| ctx.format_shortcut(&s)).unwrap_or_default();
                let portable = s.map(|s| keymap::to_string(&s)).unwrap_or_default();
                if !matches(&sc.query, &[label, &shown_key, &portable, &cmd_id(cmd)]) {
                    continue;
                }
                any = true;
                let custom = self.settings.keybindings.contains_key(&cmd_id(cmd));
                let clash = s.map(|s| used.get(&keymap::to_string(&s)).copied().unwrap_or(0) > 1).unwrap_or(false);
                let recording = sc.recording == Some(cmd);
                let (rect, row) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::click());
                if recording {
                    ui.painter().rect_filled(rect, 8.0, accent.gamma_multiply(0.16));
                } else if row.hovered() {
                    ui.painter().rect_filled(rect, 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
                }
                ui.painter().text(rect.left_center() + Vec2::new(10.0, 0.0), egui::Align2::LEFT_CENTER, label, FontId::proportional(13.0), ui.visuals().text_color());
                // Key chip
                let key_x = rect.left() + (rect.width() * 0.55).max(260.0);
                let chip_text = if recording { "Press keys…".to_string() } else if shown_key.is_empty() { "—".to_string() } else { shown_key.clone() };
                let font = FontId::monospace(12.0);
                let tw = ui.painter().layout_no_wrap(chip_text.clone(), font.clone(), Color32::WHITE).size().x;
                let chip = egui::Rect::from_min_size(egui::pos2(key_x, rect.center().y - 11.0), Vec2::new(tw + 18.0, 22.0));
                let chip_resp = ui.interact(chip, Id::new(("key-chip", cmd_id(cmd))), Sense::click()).on_hover_text("Click to change");
                let chip_bg = if recording { accent.gamma_multiply(0.35) } else if chip_resp.hovered() { accent.gamma_multiply(0.22) } else { ui.visuals().extreme_bg_color };
                ui.painter().rect_filled(chip, 6.0, chip_bg);
                let chip_fg = if clash { severity_color(2) } else if shown_key.is_empty() && !recording { ui.visuals().text_color().gamma_multiply(0.4) } else { ui.visuals().strong_text_color() };
                ui.painter().text(chip.center(), egui::Align2::CENTER_CENTER, chip_text, font, chip_fg);
                let mut x = chip.right() + 10.0;
                if clash && !recording {
                    let tip_rect = egui::Rect::from_min_size(egui::pos2(x, rect.center().y - 9.0), Vec2::new(60.0, 18.0));
                    ui.painter().text(tip_rect.left_center(), egui::Align2::LEFT_CENTER, "clash", FontId::proportional(11.0), severity_color(2));
                    ui.interact(tip_rect, Id::new(("clash", cmd_id(cmd))), Sense::hover()).on_hover_text("Another command uses the same keys; the one listed first in the command table wins.");
                    x += 40.0;
                }
                if custom && !recording {
                    ui.painter().text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, "custom", FontId::proportional(11.0), accent);
                }
                // Row buttons on the right: remove, reset
                let mut bx = rect.right() - 8.0;
                if custom {
                    let b = egui::Rect::from_min_max(egui::pos2(bx - 44.0, rect.top() + 6.0), egui::pos2(bx, rect.bottom() - 6.0));
                    let r = ui.interact(b, Id::new(("key-reset", cmd_id(cmd))), Sense::click()).on_hover_text(format!(
                        "Back to the default ({})",
                        default_shortcut(cmd).map(|s| ctx.format_shortcut(&s)).unwrap_or_else(|| "none".into())
                    ));
                    ui.painter().text(b.center(), egui::Align2::CENTER_CENTER, "Reset", FontId::proportional(11.5), if r.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.6) });
                    if r.clicked() {
                        actions.push((cmd, Some(default_shortcut(cmd))));
                    }
                    bx -= 52.0;
                }
                if s.is_some() {
                    let b = egui::Rect::from_center_size(egui::pos2(bx - 11.0, rect.center().y), Vec2::splat(22.0));
                    let r = ui.interact(b, Id::new(("key-remove", cmd_id(cmd))), Sense::click()).on_hover_text("Remove shortcut");
                    icons::paint(ui.painter(), b.shrink(5.0), Icon::Close, if r.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.45) });
                    if r.clicked() {
                        actions.push((cmd, Some(None)));
                    }
                }
                if chip_resp.clicked() || row.double_clicked() {
                    actions.push((cmd, None));
                }
            }
            if !any {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| ui.label(RichText::new(format!("No commands match \"{}\"", sc.query.trim())).weak()));
            }
        });
        for (cmd, a) in actions {
            match a {
                None => sc.recording = if sc.recording == Some(cmd) { None } else { Some(cmd) },
                Some(new) => {
                    sc.recording = None;
                    self.set_binding(cmd, new);
                }
            }
        }
    }
}

impl App {
    /// Do what Vim asked for (`:w`, `:q`, `za`, `gd`, …).
    pub(super) fn run_vim_actions(&mut self, ctx: &egui::Context) {
        use crate::vim::Action as A;
        for a in std::mem::take(&mut self.vim_actions) {
            match a {
                A::Save => self.run(Cmd::Save, ctx),
                A::SaveAll => self.run(Cmd::SaveAll, ctx),
                A::Close { force } => {
                    if let Some(i) = self.active() {
                        if force {
                            self.close_doc(i, true);
                        } else if self.docs[i].dirty() && self.layout.views_of(i) <= 1 {
                            self.notify("No write since last change (add ! to override)");
                        } else {
                            self.close_tab(self.layout.focused, i);
                        }
                    }
                }
                A::SaveClose => {
                    if let Some(i) = self.active() {
                        self.run(Cmd::Save, ctx);
                        if !self.docs.get(i).map(|d| d.dirty()).unwrap_or(false) {
                            self.close_tab(self.layout.focused, i);
                        }
                    }
                }
                A::QuitAll { force } => {
                    if force {
                        self.allow_quit = true;
                    }
                    self.run(Cmd::Quit, ctx);
                }
                A::SaveQuitAll => {
                    self.run(Cmd::SaveAll, ctx);
                    self.run(Cmd::Quit, ctx);
                }
                A::Fold => self.run(Cmd::Fold, ctx),
                A::Unfold => self.run(Cmd::Unfold, ctx),
                A::ToggleFold => self.run(Cmd::ToggleFold, ctx),
                A::FoldAll => self.run(Cmd::FoldAll, ctx),
                A::UnfoldAll => self.run(Cmd::UnfoldAll, ctx),
                A::GotoDefinition => self.run(Cmd::GotoDefinition, ctx),
                A::NextTab => self.run(Cmd::NextTab, ctx),
                A::PrevTab => self.run(Cmd::PrevTab, ctx),
                A::SetRelativeNumbers(on) => self.settings.relative_line_numbers = on,
                A::Message(m) => self.notify(m),
                A::Error(m) => self.notify(m),
                A::Undo | A::Redo => {}
            }
        }
    }
}
