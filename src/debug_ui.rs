//! The debugger's UI: the "Debug" side view (variables, watch, call stack, breakpoints),
//! the debug console card, and the toolbar pill that replaces the search pill while debugging.
//! The protocol client lives in `crate::debugger`.

use super::*;
use crate::debugger::{self, Event as DebugEvent, OutKind, State};
use serde_json::Value;

#[derive(Default)]
pub struct DebugUi {
    pub console_open: bool,
    input: String,
    history: Vec<String>,
    history_pos: Option<usize>,
    focus_input: bool,
    /// Configurations from launch.json, reloaded every few seconds while shown.
    configs: Vec<Value>,
    config_error: Option<String>,
    loaded_at: Option<f64>,
    loaded_for: Option<PathBuf>,
    /// Variables expanded in the tree, by path ("Locals/self/items").
    expanded: std::collections::HashSet<String>,
    /// A variable being edited: (parent reference, name, new value).
    editing: Option<(i64, String, String)>,
    new_watch: String,
    console_seen: u64,
}

/// Name of the built-in "Debug current file" entry in the configuration picker.
pub const CURRENT_FILE: &str = "Debug current file";

fn kind_color(k: OutKind, ui: &Ui, accent: Color32) -> Color32 {
    let v = ui.visuals();
    match k {
        OutKind::Info => v.text_color().gamma_multiply(0.55),
        OutKind::Stdout => v.text_color(),
        OutKind::Stderr | OutKind::Error => severity_color(1),
        OutKind::Input => accent,
        OutKind::Result => v.strong_text_color(),
    }
}

impl App {
    pub(super) fn debug_vars(&self, ctx: &egui::Context) -> debugger::Vars {
        let file = self.active().and_then(|i| self.docs[i].path.clone());
        let line = self.layout.focused().cursor.0;
        debugger::Vars { workspace: self.ws.as_ref().map(|w| w.root.clone()), file, line, selected: self.selected_text(ctx).unwrap_or_default() }
    }

    fn reload_debug_configs(&mut self, now: f64) {
        let root = self.ws.as_ref().map(|w| w.root.clone());
        let fresh = self.dbg.loaded_at.map(|t| now - t < 2.0).unwrap_or(false) && self.dbg.loaded_for == root;
        if fresh {
            return;
        }
        self.dbg.loaded_at = Some(now);
        self.dbg.loaded_for = root.clone();
        let (configs, err) = root.as_deref().map(debugger::load_configs).unwrap_or_default();
        self.dbg.configs = configs;
        self.dbg.config_error = err;
    }

    fn config_names(&self) -> Vec<String> {
        let mut names = vec![CURRENT_FILE.to_string()];
        names.extend(self.dbg.configs.iter().filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_string)));
        names
    }

    /// The configuration F5 starts: the one picked in the Debug view, else the first in
    /// launch.json, else one made for the current file.
    fn chosen_config(&mut self, ctx: &egui::Context) -> Result<Value, String> {
        self.reload_debug_configs(ctx.input(|i| i.time));
        let pick = self.settings.debug_config.clone().or_else(|| self.dbg.configs.first().and_then(|c| c.get("name")?.as_str().map(str::to_string)));
        if let Some(name) = pick.filter(|n| n != CURRENT_FILE) {
            if let Some(c) = self.dbg.configs.iter().find(|c| c.get("name").and_then(Value::as_str) == Some(name.as_str())) {
                return Ok(c.clone());
            }
        }
        match self.active().and_then(|i| self.docs[i].path.clone()) {
            Some(p) => debugger::current_file_config(&p),
            None => Err("Open a file to debug, or add a configuration to .vscode/launch.json.".into()),
        }
    }

    /// F5: continue when paused, otherwise start the chosen configuration.
    pub(super) fn debug_start(&mut self, ctx: &egui::Context) {
        match self.debug.state() {
            Some(State::Stopped) => return self.debug.continue_(),
            Some(_) => return,
            None => {}
        }
        match self.chosen_config(ctx) {
            Ok(cfg) => self.debug_launch(cfg, ctx),
            Err(e) => {
                self.side = SideView::Debug;
                self.settings.show_sidebar = true;
                self.notify(e);
            }
        }
    }

    pub(super) fn debug_launch(&mut self, cfg: Value, ctx: &egui::Context) {
        // Debug what's on screen: save edited files first.
        for i in 0..self.docs.len() {
            if self.docs[i].path.is_some() && self.docs[i].dirty() {
                self.save(i, false);
            }
        }
        let vars = self.debug_vars(ctx);
        self.debug.start(cfg, vars);
        self.side = SideView::Debug;
        self.settings.show_sidebar = true;
        self.dbg.console_open = true;
    }

    pub(super) fn on_debug(&mut self, ev: DebugEvent, ctx: &egui::Context) {
        match ev {
            DebugEvent::Show(path, line) => self.debug_show(&path, line),
            DebugEvent::Message(m) => {
                self.dbg.console_open = true;
                self.notify(m);
            }
            DebugEvent::Ended => {
                self.dbg.editing = None;
                ctx.request_repaint();
            }
        }
    }

    fn debug_show(&mut self, path: &Path, line: usize) {
        if let Some(i) = self.open_file(path) {
            let d = &mut self.docs[i];
            let at = edit_ops::line_start_char(&d.text, line + 1);
            d.jump = Some((at, at));
        }
    }

    /// Toggle a breakpoint on the cursor line of the focused editor (F9).
    pub(super) fn toggle_breakpoint_here(&mut self) {
        let Some(i) = self.active() else { return };
        let Some(path) = self.docs[i].path.clone() else {
            self.notify("Save the file before adding breakpoints");
            return;
        };
        let line = self.layout.focused().cursor.0.saturating_sub(1);
        self.debug.toggle_breakpoint(&path, line);
        self.store_breakpoints();
    }

    pub(super) fn store_breakpoints(&mut self) {
        self.settings.breakpoints = self.debug.breakpoints.iter().map(|(p, l)| (p.clone(), l.clone())).collect();
    }

    /// Open (creating if needed) `.vscode/launch.json`.
    pub(super) fn open_launch_json(&mut self, ctx: &egui::Context) {
        let Some(root) = self.ws.as_ref().map(|w| w.root.clone()) else {
            self.notify("Open a folder first");
            return;
        };
        let existing = [root.join(".polyglot/launch.json"), root.join(".vscode/launch.json")].into_iter().find(|p| p.is_file());
        let path = match existing {
            Some(p) => p,
            None => {
                let p = root.join(".vscode/launch.json");
                let mut cfg = self.active().and_then(|i| self.docs[i].path.clone()).and_then(|f| debugger::current_file_config(&f).ok()).unwrap_or_else(|| {
                    serde_json::json!({ "name": "Python: current file", "type": "debugpy", "request": "launch", "program": "${file}" })
                });
                // Use the portable variables rather than this machine's paths.
                if let Some(o) = cfg.as_object_mut() {
                    if o.get("cwd").and_then(Value::as_str).map(|c| Path::new(c) == root).unwrap_or(false) {
                        o.insert("cwd".into(), Value::from("${workspaceFolder}"));
                    }
                }
                let doc = serde_json::json!({ "version": "0.2.0", "configurations": [cfg] });
                let text = format!(
                    "// Debug configurations, in VS Code's format (Polyglot reads .vscode/launch.json and .polyglot/launch.json).\n// Types: debugpy (Python), lldb / lldb-dap / cppdbg / gdb (Rust, C, C++), go (Delve).\n{}\n",
                    serde_json::to_string_pretty(&doc).unwrap_or_default()
                );
                if let Err(e) = std::fs::create_dir_all(root.join(".vscode")).and_then(|_| std::fs::write(&p, text)) {
                    self.notify(format!("Could not create launch.json: {e}"));
                    return;
                }
                if let Some(ws) = &mut self.ws {
                    ws.refresh();
                }
                p
            }
        };
        self.open_file(&path);
        self.dbg.loaded_at = None;
        let _ = ctx;
    }

    // -------------------------------------------------------------- top bar pill

    /// The debug toolbar, drawn in place of the search pill while a session runs.
    pub(super) fn debug_pill(&mut self, ui: &mut Ui, full: egui::Rect, accent: Color32, card: Color32) {
        let state = self.debug.state();
        let stopped = state == Some(State::Stopped);
        let label = match state {
            Some(State::Preparing) => "Starting…".to_string(),
            Some(State::Starting) => "Launching…".to_string(),
            Some(State::Running) => "Running".to_string(),
            Some(State::Stopped) => {
                let s = self.debug.session.as_ref();
                match s.map(|s| s.stop_reason.as_str()) {
                    Some("breakpoint") => "Paused on breakpoint".into(),
                    Some("exception") => "Paused on exception".into(),
                    Some("step") => "Paused".into(),
                    Some("entry") => "Paused on entry".into(),
                    _ => "Paused".into(),
                }
            }
            None => return,
        };
        let name = self.debug.session_name().unwrap_or_default();
        let font = FontId::proportional(12.5);
        let text = format!("{name}  ·  {label}");
        let tw = ui.painter().layout_no_wrap(text.clone(), font.clone(), Color32::WHITE).size().x.min(360.0);
        let n_buttons = 6.0;
        let w = 26.0 + tw + 14.0 + n_buttons * 28.0 + 10.0;
        let pill = egui::Rect::from_center_size(full.center(), Vec2::new(w, 30.0));
        let vis = ui.visuals().clone();
        let tint = if stopped { Color32::from_rgb(246, 190, 72) } else { accent };
        ui.painter().rect_filled(pill, 15.0, card.lerp_to_gamma(tint, 0.10));
        ui.painter().rect_stroke(pill, 15.0, egui::Stroke::new(1.0, tint.gamma_multiply(0.7)), egui::StrokeKind::Inside);
        let dot = pill.left_center() + Vec2::new(16.0, 0.0);
        if stopped {
            ui.painter().circle_filled(dot, 4.0, tint);
        } else {
            // A small spinner-ish pulse while running.
            let t = ui.input(|i| i.time) as f32;
            ui.painter().circle_filled(dot, 3.0 + (t * 4.0).sin().abs() * 1.5, tint);
            if state != Some(State::Running) {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(60));
            }
        }
        let text_rect = egui::Rect::from_min_size(pill.left_top() + Vec2::new(26.0, 0.0), Vec2::new(tw, 30.0));
        ui.painter().with_clip_rect(text_rect).text(text_rect.left_center(), egui::Align2::LEFT_CENTER, text, font, vis.text_color());
        let mut x = text_rect.right() + 14.0;
        let mut button = |ui: &mut Ui, icon: Icon, enabled: bool, tip: &str, color: Color32| -> bool {
            let r = egui::Rect::from_min_size(egui::pos2(x, pill.top() + 2.0), Vec2::splat(26.0));
            x += 28.0;
            let resp = ui.interact(r, Id::new(("debug-pill", tip)), if enabled { Sense::click() } else { Sense::hover() });
            if resp.hovered() && enabled {
                ui.painter().rect_filled(r, 8.0, vis.widgets.hovered.weak_bg_fill);
            }
            let c = if enabled { color } else { vis.text_color().gamma_multiply(0.3) };
            icons::paint(ui.painter(), r.shrink(6.0), icon, c);
            resp.on_hover_text(tip).clicked() && enabled
        };
        let keys: Vec<(Cmd, String)> = [Cmd::DebugStart, Cmd::DebugPause, Cmd::DebugStepOver, Cmd::DebugStepInto, Cmd::DebugStepOut, Cmd::DebugRestart, Cmd::DebugStop]
            .into_iter()
            .map(|c| (c, self.shortcut(c).map(|s| format!(" ({})", ui.ctx().format_shortcut(&s))).unwrap_or_default()))
            .collect();
        let kb = |_: &Ui, cmd: Cmd| keys.iter().find(|k| k.0 == cmd).map(|k| k.1.clone()).unwrap_or_default();
        let fg = vis.strong_text_color();
        if stopped {
            if button(ui, Icon::Play, true, &format!("Continue{}", kb(ui, Cmd::DebugStart)), Color32::from_rgb(90, 190, 120)) {
                self.debug.continue_();
            }
        } else if button(ui, Icon::Pause, state == Some(State::Running), &format!("Pause{}", kb(ui, Cmd::DebugPause)), fg) {
            self.debug.pause();
        }
        if button(ui, Icon::StepOver, stopped, &format!("Step Over{}", kb(ui, Cmd::DebugStepOver)), fg) {
            self.debug.step_over();
        }
        if button(ui, Icon::StepInto, stopped, &format!("Step Into{}", kb(ui, Cmd::DebugStepInto)), fg) {
            self.debug.step_in();
        }
        if button(ui, Icon::StepOut, stopped, &format!("Step Out{}", kb(ui, Cmd::DebugStepOut)), fg) {
            self.debug.step_out();
        }
        if button(ui, Icon::Refresh, true, &format!("Restart{}", kb(ui, Cmd::DebugRestart)), Color32::from_rgb(90, 190, 120)) {
            self.debug.restart();
            self.dbg.console_open = true;
        }
        if button(ui, Icon::Stop, true, &format!("Stop{}", kb(ui, Cmd::DebugStop)), severity_color(1)) {
            self.debug.stop();
        }
    }

    // -------------------------------------------------------------- side view

    pub(super) fn debug_side_ui(&mut self, ui: &mut Ui, accent: Color32) {
        let ctx = ui.ctx().clone();
        self.reload_debug_configs(ctx.input(|i| i.time));
        let active = self.debug.active();
        // Configuration picker and the start button.
        ui.horizontal(|ui| {
            let names = self.config_names();
            let current = self.settings.debug_config.clone().filter(|n| names.contains(n)).unwrap_or_else(|| names.get(1).cloned().unwrap_or_else(|| CURRENT_FILE.into()));
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(30.0, 26.0), Sense::click());
            let green = Color32::from_rgb(90, 190, 120);
            ui.painter().rect_filled(rect, 8.0, if resp.hovered() { green.gamma_multiply(0.35) } else { green.gamma_multiply(0.2) });
            icons::paint(ui.painter(), rect.shrink2(Vec2::new(8.0, 6.0)), if self.debug.state() == Some(State::Stopped) { Icon::Play } else if active { Icon::Refresh } else { Icon::Play }, green);
            let tip = if active { "Restart" } else { "Start Debugging (F5)" };
            if resp.on_hover_text(tip).clicked() {
                if active {
                    self.debug.restart();
                } else {
                    self.debug_start(&ctx);
                }
            }
            let mut pick = current.clone();
            egui::ComboBox::from_id_salt("debug-config").width(ui.available_width() - 30.0).selected_text(RichText::new(&current).size(12.5)).show_ui(ui, |ui| {
                for n in &names {
                    ui.selectable_value(&mut pick, n.clone(), n);
                }
            });
            if pick != current {
                self.settings.debug_config = Some(pick);
            }
            if icons::small(ui, Icon::Gear, "Open launch.json").clicked() {
                self.open_launch_json(&ctx);
            }
        });
        if let Some(e) = &self.dbg.config_error {
            ui.label(RichText::new(format!("launch.json: {e}")).size(11.5).color(severity_color(1)));
        }
        ui.add_space(4.0);
        ScrollArea::vertical().id_salt("debug-side").auto_shrink(false).show(ui, |ui| {
            if !active {
                ui.add_space(6.0);
                let weak = ui.visuals().text_color().gamma_multiply(0.6);
                ui.label(RichText::new("Click left of a line number (or press F9) to add a breakpoint, then press F5.").size(12.0).color(weak));
                ui.add_space(4.0);
                ui.label(RichText::new("Python (debugpy), Rust, C and C++ (lldb-dap, CodeLLDB or GDB) and Go (Delve). Configurations in .vscode/launch.json work too.").size(12.0).color(weak));
                ui.add_space(4.0);
                if ui.link(RichText::new("Show installed debuggers").size(12.0)).clicked() {
                    self.pending_cmds.push(Cmd::DebugAdapters);
                }
                ui.add_space(10.0);
            } else {
                if let Some(s) = self.debug.session.as_ref().filter(|s| s.state == State::Stopped) {
                    if let Some(t) = &s.stop_text {
                        if s.stop_reason == "exception" {
                            egui::Frame::new().fill(severity_color(1).gamma_multiply(0.15)).corner_radius(8.0).inner_margin(6.0).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(t).size(12.0).color(severity_color(1)));
                            });
                        }
                    }
                }
                self.debug_variables_ui(ui, accent);
                self.debug_watch_ui(ui, accent);
                self.debug_stack_ui(ui, accent);
            }
            self.debug_breakpoints_ui(ui, accent);
        });
    }

    fn section(ui: &mut Ui, id: &str, title: &str, body: impl FnOnce(&mut Ui)) {
        egui::CollapsingHeader::new(RichText::new(title).size(12.0).strong()).id_salt(id).default_open(true).show(ui, body);
    }

    fn debug_variables_ui(&mut self, ui: &mut Ui, accent: Color32) {
        Self::section(ui, "dbg-vars", "VARIABLES", |ui| {
            let scopes = self.debug.session.as_ref().map(|s| s.scopes.clone()).unwrap_or_default();
            if self.debug.state() != Some(State::Stopped) {
                ui.label(RichText::new("Not paused").size(12.0).weak());
                return;
            }
            for (k, sc) in scopes.iter().enumerate() {
                let key = format!("{}", sc.name);
                // Scopes are open by default except expensive ones (globals, registers).
                let default_open = !sc.expensive && k == 0;
                let open_key = format!("{key}#open");
                let open = if default_open { !self.dbg.expanded.contains(&format!("{key}#closed")) } else { self.dbg.expanded.contains(&open_key) };
                let resp = self.tree_row(ui, 0, Some(open), &sc.name, "", "", accent, true);
                if resp.clicked() {
                    if default_open {
                        let c = format!("{key}#closed");
                        if !self.dbg.expanded.remove(&c) { self.dbg.expanded.insert(c); }
                    } else if !self.dbg.expanded.remove(&open_key) {
                        self.dbg.expanded.insert(open_key);
                    }
                }
                if open {
                    self.var_children(ui, sc.reference, 1, &key, accent);
                }
            }
        });
    }

    fn var_children(&mut self, ui: &mut Ui, reference: i64, depth: usize, path: &str, accent: Color32) {
        let Some(vars) = self.debug.children(reference).cloned() else {
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 12.0 + 16.0);
                ui.label(RichText::new("…").weak());
            });
            return;
        };
        if vars.is_empty() && depth == 1 {
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 12.0 + 16.0);
                ui.label(RichText::new("(none)").size(12.0).weak());
            });
        }
        for v in vars.iter().take(500) {
            let key = format!("{path}/{}", v.name);
            let open = self.dbg.expanded.contains(&key);
            let editing = self.dbg.editing.as_ref().filter(|e| e.0 == reference && e.1 == v.name).is_some();
            if editing {
                let mut done = None;
                ui.horizontal(|ui| {
                    ui.add_space(depth as f32 * 12.0 + 16.0);
                    ui.label(RichText::new(format!("{}:", v.name)).monospace().size(12.0));
                    if let Some(e) = self.dbg.editing.as_mut() {
                        let r = ui.add(TextEdit::singleline(&mut e.2).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
                        r.request_focus();
                        if ui.input(|i| i.key_pressed(Key::Enter)) {
                            done = Some(true);
                        } else if ui.input(|i| i.key_pressed(Key::Escape)) || r.lost_focus() {
                            done = Some(false);
                        }
                    }
                });
                match done {
                    Some(true) => {
                        if let Some((p, n, val)) = self.dbg.editing.take() {
                            self.debug.set_variable(p, &n, &val);
                        }
                    }
                    Some(false) => self.dbg.editing = None,
                    None => {}
                }
                continue;
            }
            let expandable = v.reference > 0;
            let resp = self.tree_row(ui, depth, expandable.then_some(open), &v.name, &v.value, &v.ty, accent, false);
            if resp.clicked() && expandable {
                if !self.dbg.expanded.remove(&key) {
                    self.dbg.expanded.insert(key.clone());
                }
            }
            if resp.double_clicked() && self.debug.can_set_variable() {
                self.dbg.editing = Some((reference, v.name.clone(), v.value.clone()));
            }
            resp.context_menu(|ui| {
                if ui.button("Copy Value").clicked() {
                    ui.ctx().copy_text(v.value.clone());
                    ui.close();
                }
                if ui.button("Add to Watch").clicked() {
                    self.debug.add_watch(v.name.clone());
                    ui.close();
                }
                if self.debug.can_set_variable() && ui.button("Set Value").clicked() {
                    self.dbg.editing = Some((reference, v.name.clone(), v.value.clone()));
                    ui.close();
                }
            });
            if open && expandable && depth < 12 {
                self.var_children(ui, v.reference, depth + 1, &key, accent);
            }
        }
    }

    /// One row of the variables tree: chevron, name, value. Returns the row's response.
    #[allow(clippy::too_many_arguments)]
    fn tree_row(&self, ui: &mut Ui, depth: usize, open: Option<bool>, name: &str, value: &str, ty: &str, accent: Color32, header: bool) -> egui::Response {
        let h = 20.0;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::click());
        let vis = ui.visuals();
        if resp.hovered() {
            ui.painter().rect_filled(rect, 4.0, vis.widgets.hovered.weak_bg_fill);
        }
        let x0 = rect.left() + depth as f32 * 12.0;
        if let Some(o) = open {
            icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(x0 + 7.0, rect.center().y), Vec2::splat(12.0)), if o { Icon::ChevronDown } else { Icon::ChevronRight }, vis.text_color().gamma_multiply(0.6));
        }
        let painter = ui.painter().with_clip_rect(rect);
        let font = if header { FontId::proportional(12.5) } else { FontId::monospace(12.0) };
        let name_col = if header { vis.strong_text_color() } else { accent.lerp_to_gamma(vis.strong_text_color(), 0.35) };
        let g = painter.layout_no_wrap(name.to_string(), font.clone(), name_col);
        let nw = g.size().x;
        painter.galley(egui::pos2(x0 + 16.0, rect.center().y - g.size().y / 2.0), g, name_col);
        if !value.is_empty() {
            let one_line: String = value.chars().take(400).map(|c| if c == '\n' { ' ' } else { c }).collect();
            painter.text(egui::pos2(x0 + 16.0 + nw, rect.center().y), egui::Align2::LEFT_CENTER, format!(": {one_line}"), FontId::monospace(12.0), vis.text_color());
        }
        if !value.is_empty() || !ty.is_empty() {
            let tip = if ty.is_empty() { value.to_string() } else { format!("{ty}\n{value}") };
            return resp.on_hover_text(RichText::new(tip).monospace());
        }
        resp
    }

    fn debug_watch_ui(&mut self, ui: &mut Ui, accent: Color32) {
        Self::section(ui, "dbg-watch", "WATCH", |ui| {
            let mut remove = None;
            for k in 0..self.debug.watches.len() {
                let w = self.debug.watches[k].clone();
                let value = match &w.value {
                    Some(Ok(v)) => v.clone(),
                    Some(Err(e)) => e.clone(),
                    None => "not available".into(),
                };
                let key = format!("watch:{k}:{}", w.expr);
                let expandable = w.reference > 0;
                let open = self.dbg.expanded.contains(&key);
                let resp = self.tree_row(ui, 0, expandable.then_some(open), &w.expr, &value, "", accent, false);
                if resp.clicked() && expandable && !self.dbg.expanded.remove(&key) {
                    self.dbg.expanded.insert(key.clone());
                }
                resp.context_menu(|ui| {
                    if ui.button("Remove Expression").clicked() {
                        remove = Some(k);
                        ui.close();
                    }
                });
                if open && expandable {
                    self.var_children(ui, w.reference, 1, &key, accent);
                }
            }
            if let Some(k) = remove {
                self.debug.watches.remove(k);
            }
            let r = ui.add(TextEdit::singleline(&mut self.dbg.new_watch).hint_text("Add expression…").desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !self.dbg.new_watch.trim().is_empty() {
                let e = std::mem::take(&mut self.dbg.new_watch).trim().to_string();
                self.debug.add_watch(e);
            }
        });
    }

    fn debug_stack_ui(&mut self, ui: &mut Ui, accent: Color32) {
        Self::section(ui, "dbg-stack", "CALL STACK", |ui| {
            let Some(s) = self.debug.session.as_ref() else { return };
            let threads = s.threads.clone();
            let thread = s.thread;
            let frames = s.frames.clone();
            let sel = s.frame;
            if threads.len() > 1 {
                let mut pick = thread;
                let label = threads.iter().find(|t| Some(t.0) == thread).map(|t| t.1.clone()).unwrap_or_default();
                egui::ComboBox::from_id_salt("debug-thread").width(ui.available_width()).selected_text(label).show_ui(ui, |ui| {
                    for t in &threads {
                        ui.selectable_value(&mut pick, Some(t.0), &t.1);
                    }
                });
                if pick != thread {
                    if let Some(t) = pick {
                        self.debug.select_thread(t);
                    }
                }
            }
            if frames.is_empty() {
                ui.label(RichText::new(if self.debug.state() == Some(State::Stopped) { "…" } else { "Running" }).size(12.0).weak());
            }
            for (k, f) in frames.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::click());
                let vis = ui.visuals();
                if k == sel {
                    ui.painter().rect_filled(rect, 6.0, accent.gamma_multiply(0.18));
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 6.0, vis.widgets.hovered.weak_bg_fill);
                }
                let has_src = f.path.as_ref().map(|p| p.is_file()).unwrap_or(false);
                let painter = ui.painter().with_clip_rect(rect);
                let c = if has_src { vis.strong_text_color() } else { vis.text_color().gamma_multiply(0.5) };
                painter.text(rect.left_top() + Vec2::new(8.0, 3.0), egui::Align2::LEFT_TOP, &f.name, FontId::monospace(12.0), c);
                let loc = f.path.as_ref().map(|p| format!("{}:{}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), f.line)).unwrap_or_else(|| "no source".into());
                painter.text(rect.left_bottom() + Vec2::new(8.0, -3.0), egui::Align2::LEFT_BOTTOM, loc, FontId::proportional(11.0), vis.text_color().gamma_multiply(0.55));
                let resp = match &f.path { Some(p) => resp.on_hover_text(format!("{}:{}", p.display(), f.line)), None => resp };
                if resp.clicked() {
                    if let Some((p, line)) = self.debug.select_frame(k) {
                        if p.is_file() {
                            self.debug_show(&p, line);
                        }
                    }
                }
            }
        });
    }

    fn debug_breakpoints_ui(&mut self, ui: &mut Ui, accent: Color32) {
        Self::section(ui, "dbg-bps", "BREAKPOINTS", |ui| {
            let filters = self.debug.exception_filters.clone();
            for f in filters {
                let mut on = f.on;
                if ui.checkbox(&mut on, RichText::new(&f.label).size(12.0)).changed() {
                    self.debug.set_exception_filter(&f.id, on);
                }
            }
            let all: Vec<(PathBuf, debugger::Breakpoint)> = self.debug.breakpoints.iter().flat_map(|(p, l)| l.iter().map(move |b| (p.clone(), b.clone()))).collect();
            if all.is_empty() {
                ui.label(RichText::new("No breakpoints").size(12.0).weak());
            }
            let mut changed = false;
            for (p, b) in all {
                ui.horizontal(|ui| {
                    let mut on = b.enabled;
                    if ui.checkbox(&mut on, "").changed() {
                        self.debug.edit_breakpoint(&p, b.line, |x| x.enabled = on);
                        changed = true;
                    }
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let mut text = format!("{name}:{}", b.line + 1);
                    if !b.condition.is_empty() {
                        text.push_str(&format!("  if {}", b.condition));
                    }
                    if !b.log.is_empty() {
                        text.push_str(&format!("  log {}", b.log));
                    }
                    let color = match b.verified {
                        Some(false) => ui.visuals().text_color().gamma_multiply(0.45),
                        _ => ui.visuals().text_color(),
                    };
                    let r = ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).sense(Sense::click()).truncate());
                    let tip = b.message.clone().unwrap_or_else(|| p.display().to_string());
                    if r.on_hover_text(tip).clicked() {
                        self.debug_show(&p, b.line);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icons::small(ui, Icon::Close, "Remove breakpoint").clicked() {
                            self.debug.toggle_breakpoint(&p, b.line);
                            changed = true;
                        }
                    });
                });
            }
            if !self.debug.breakpoints.is_empty() && ui.link(RichText::new("Remove all").size(11.5)).clicked() {
                self.debug.remove_all_breakpoints();
                changed = true;
            }
            if changed {
                self.store_breakpoints();
            }
            let _ = accent;
        });
    }

    // -------------------------------------------------------------- console

    pub(super) fn debug_console_ui(&mut self, ui: &mut Ui, accent: Color32) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Debug Console").size(12.5).strong());
            if let Some(n) = self.debug.session_name() {
                ui.label(RichText::new(n).size(12.0).weak());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::small(ui, Icon::Close, "Hide").clicked() {
                    self.dbg.console_open = false;
                }
                if icons::small(ui, Icon::Clear, "Clear console").clicked() {
                    self.debug.clear_console();
                }
            });
        });
        let font = FontId::monospace(self.settings.font_size - 1.0);
        let input_h = 28.0;
        let stick = self.debug.console_version != self.dbg.console_seen;
        self.dbg.console_seen = self.debug.console_version;
        let row_h = ui.fonts_mut(|f| f.row_height(&font));
        let lines: Vec<(OutKind, String)> = self.debug.console_lines().cloned().collect();
        let mut sa = ScrollArea::both().id_salt("debug-console").auto_shrink(false).max_height((ui.available_height() - input_h).max(40.0)).stick_to_bottom(true);
        if stick {
            // New output: follow it (rows are a fixed height, so the end is known).
            sa = sa.vertical_scroll_offset((lines.len() as f32 * (row_h + ui.spacing().item_spacing.y)).max(0.0));
        }
        sa.show_rows(ui, row_h, lines.len(), |ui, range| {
            let range = range.start.min(lines.len())..range.end.min(lines.len());
            for (k, text) in &lines[range] {
                let color = kind_color(*k, ui, accent);
                ui.add(egui::Label::new(RichText::new(text).font(font.clone()).color(color)).extend());
            }
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("›").font(font.clone()).color(accent));
            let hint = if self.debug.state() == Some(State::Stopped) { "Evaluate an expression" } else { "Evaluate (pause the program first for local variables)" };
            let r = ui.add(TextEdit::singleline(&mut self.dbg.input).id(Id::new("debug-input")).font(font.clone()).frame(egui::Frame::NONE).hint_text(hint).desired_width(f32::INFINITY));
            if self.dbg.focus_input {
                r.request_focus();
                self.dbg.focus_input = false;
            }
            if r.has_focus() {
                let (up, down) = ui.input(|i| (i.key_pressed(Key::ArrowUp), i.key_pressed(Key::ArrowDown)));
                if up && !self.dbg.history.is_empty() {
                    let p = self.dbg.history_pos.map(|p| p.saturating_sub(1)).unwrap_or(self.dbg.history.len() - 1);
                    self.dbg.history_pos = Some(p);
                    self.dbg.input = self.dbg.history[p].clone();
                }
                if down {
                    if let Some(p) = self.dbg.history_pos {
                        if p + 1 < self.dbg.history.len() {
                            self.dbg.history_pos = Some(p + 1);
                            self.dbg.input = self.dbg.history[p + 1].clone();
                        } else {
                            self.dbg.history_pos = None;
                            self.dbg.input.clear();
                        }
                    }
                }
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let e = std::mem::take(&mut self.dbg.input);
                if !e.trim().is_empty() {
                    self.dbg.history.retain(|h| h != &e);
                    self.dbg.history.push(e.clone());
                    self.dbg.history_pos = None;
                    self.debug.repl(&e);
                }
                self.dbg.focus_input = true;
            }
        });
    }
}
