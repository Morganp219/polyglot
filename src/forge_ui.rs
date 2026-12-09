//! The "Build a feature" window. The pipeline itself lives in `crate::forge`.

use super::*;
use crate::forge::{self, Built, Feature, Job, LogKind, Msg, Step, Task};

#[derive(Default)]
pub struct ForgeWindow {
    pub open: bool,
    description: String,
    source: Option<PathBuf>,
    job: Option<Job>,
    /// What the running job is ("Building" / "Undoing").
    job_kind: &'static str,
    step: Option<Step>,
    log: Vec<(LogKind, String)>,
    result: Option<Result<Built, String>>,
    history: Vec<Feature>,
    focus: bool,
    claude_missing: bool,
}

impl ForgeWindow {
    pub fn show(&mut self, settings: &Settings) {
        self.open = true;
        self.focus = self.job.is_none();
        if self.source.is_none() {
            self.source = settings.forge_source.clone().filter(|p| forge::is_source(p)).or_else(forge::guess_source);
        }
        self.reload_history();
        self.claude_missing = crate::claude_cli::find_claude().is_none();
    }
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }
    fn reload_history(&mut self) {
        self.history = self.source.as_deref().map(forge::load_history).unwrap_or_default();
    }
    fn start(&mut self, task: Task) {
        let Some(src) = self.source.clone() else { return };
        self.job_kind = if matches!(task, Task::Undo { .. }) { "Undoing" } else { "Building" };
        self.log.clear();
        self.result = None;
        self.step = None;
        self.job = Some(forge::start(src, task));
    }
    /// Drain messages from the background job. Returns true if anything changed.
    fn poll(&mut self) -> bool {
        let Some(job) = &self.job else { return false };
        let mut changed = false;
        let mut finished = None;
        while let Ok(m) = job.rx.try_recv() {
            changed = true;
            match m {
                Msg::Step(s) => self.step = Some(s),
                Msg::Log(k, t) => forge::push_log(&mut self.log, k, t),
                Msg::Done(r) => finished = Some(r),
            }
        }
        if let Some(r) = finished {
            self.job = None;
            if let Ok(b) = &r {
                if b.feature.is_some() {
                    self.description.clear();
                }
            }
            self.result = Some(r);
            self.reload_history();
        }
        changed
    }
}

impl App {
    pub(super) fn forge_ui(&mut self, ctx: &egui::Context, accent: Color32) {
        if self.forge.poll() {
            ctx.request_repaint();
        }
        if self.forge.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        if !self.forge.open {
            return;
        }
        let mut open = !(ctx.input(|i| i.key_pressed(Key::Escape)) && self.modal.is_none() && self.palette.is_none());
        let mut restart = false;
        let mut pick_source = false;
        let mut task = None;
        let f = &mut self.forge;
        egui::Window::new("Build a feature")
            .id(Id::new("forge-window"))
            .title_bar(false)
            .resizable(true)
            .default_size([520.0, 460.0])
            .min_width(380.0)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .frame(egui::Frame::window(&ctx.global_style()).corner_radius(14.0).inner_margin(16.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                    icons::paint(ui.painter(), r, Icon::Sparkle, accent);
                    ui.label(RichText::new("Build a feature").size(16.0).family(egui::FontFamily::Name("bold".into())));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icons::small(ui, Icon::Close, "Close (Esc)").clicked() {
                            open = false;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.label(RichText::new("Describe a feature in plain words. Claude Code writes it into Polyglot's own source, Polyglot rebuilds itself, and you restart into the new version.").weak());
                ui.add_space(8.0);

                // Where Polyglot's source is
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Source").size(12.0).weak());
                    match &f.source {
                        Some(p) => ui.label(RichText::new(p.display().to_string()).monospace().size(12.0)),
                        None => ui.label(RichText::new("Polyglot's source folder wasn't found").size(12.0).color(Color32::from_rgb(0xf3, 0x8b, 0xa8))),
                    };
                    if ui.add_enabled(f.job.is_none(), egui::Button::new("Change…").small()).clicked() {
                        pick_source = true;
                    }
                });
                if f.claude_missing {
                    ui.label(RichText::new("Claude Code isn't installed. Install it from claude.com/claude-code and run `claude` once to sign in.").size(12.0).color(Color32::from_rgb(0xf9, 0xe2, 0xaf)));
                }
                ui.add_space(6.0);

                // The description
                let running = f.job.is_some();
                let r = ui.add_enabled(
                    !running,
                    TextEdit::multiline(&mut f.description)
                        .hint_text("e.g. Add a minimap on the right side of the editor that I can click to jump around")
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                if f.focus {
                    r.request_focus();
                    f.focus = false;
                }
                let submit = r.has_focus() && ui.input(|i| i.modifiers.command && i.key_pressed(Key::Enter));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if running {
                        ui.spinner();
                        ui.label(format!("{}…", f.job_kind));
                        if ui.button("Stop").clicked() {
                            if let Some(j) = &f.job {
                                j.cancel();
                            }
                        }
                    } else {
                        let ready = f.source.is_some() && !f.description.trim().is_empty() && !f.claude_missing;
                        let kb = ui.ctx().format_shortcut(&KeyboardShortcut::new(CMD, Key::Enter));
                        let b = egui::Button::new(RichText::new("Build it").strong().color(Color32::WHITE)).fill(accent).corner_radius(8.0).shortcut_text(RichText::new(kb).color(Color32::WHITE.gamma_multiply(0.7)));
                        if ui.add_enabled(ready, b).clicked() || (submit && ready) {
                            task = Some(Task::Build { description: f.description.clone() });
                        }
                        ui.label(RichText::new("Each feature lands on its own Git branch, so you can undo it.").size(11.5).weak());
                    }
                });

                // Progress
                if running || f.result.is_some() {
                    ui.add_space(10.0);
                    let cur = f.step.map(|s| Step::ALL.iter().position(|x| *x == s).unwrap_or(0));
                    let failed = matches!(f.result, Some(Err(_)));
                    let steps: &[Step] = if f.job_kind == "Undoing" { &[Step::Prepare, Step::Commit, Step::Build] } else { &Step::ALL };
                    ui.horizontal_wrapped(|ui| {
                        let pos = steps.iter().position(|x| Some(Step::ALL.iter().position(|y| y == x).unwrap()) == cur);
                        let red = Color32::from_rgb(0xf3, 0x8b, 0xa8);
                        for (n, s) in steps.iter().enumerate() {
                            // done: filled dot, current: ring, failed: red dot, not yet: faint ring
                            let state = match (pos, f.result.is_some()) {
                                (_, true) if !failed => 0,
                                (Some(p), _) if n < p => 0,
                                (Some(p), true) if n == p => 2,
                                (Some(p), false) if n == p => 1,
                                _ => 3,
                            };
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                            let c = r.center();
                            match state {
                                0 => { ui.painter().circle_filled(c, 5.0, accent); }
                                1 => { ui.painter().circle_stroke(c, 4.5, egui::Stroke::new(2.0, accent)); }
                                2 => { ui.painter().circle_filled(c, 5.0, red); }
                                _ => { ui.painter().circle_stroke(c, 4.5, egui::Stroke::new(1.0, ui.visuals().weak_text_color())); }
                            }
                            let strong = state == 1;
                            ui.label(RichText::new(s.label()).size(12.0).color(if strong { ui.visuals().strong_text_color() } else { ui.visuals().text_color() }));
                            if n + 1 < steps.len() {
                                ui.label(RichText::new("—").weak());
                            }
                        }
                    });
                }

                // Result
                match &f.result {
                    Some(Ok(b)) => {
                        ui.add_space(6.0);
                        egui::Frame::new().fill(accent.gamma_multiply(0.15)).corner_radius(10.0).inner_margin(10.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if !b.summary.is_empty() {
                                ui.label(b.summary.as_str());
                            }
                            if let Some(ft) = &b.feature {
                                ui.label(RichText::new(format!("Saved on branch {}", ft.branch)).size(11.5).weak());
                            }
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui.add(egui::Button::new(RichText::new("Restart into the new version").strong()).corner_radius(8.0)).clicked() {
                                    restart = true;
                                }
                                ui.label(RichText::new("Your files are saved and reopened.").size(11.5).weak());
                            });
                        });
                    }
                    Some(Err(e)) => {
                        ui.add_space(6.0);
                        egui::Frame::new().fill(Color32::from_rgb(0xf3, 0x8b, 0xa8).gamma_multiply(0.15)).corner_radius(10.0).inner_margin(10.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let first: String = e.lines().take(6).collect::<Vec<_>>().join("\n");
                            ui.label(first);
                        });
                    }
                    None => {}
                }

                // Log
                if !f.log.is_empty() {
                    ui.add_space(6.0);
                    egui::CollapsingHeader::new(RichText::new("Details").size(12.0)).id_salt("forge-log").default_open(running).show(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(180.0).stick_to_bottom(true).auto_shrink([false, true]).show(ui, |ui| {
                            for (k, t) in &f.log {
                                let (color, mono) = match k {
                                    LogKind::Claude => (ui.visuals().text_color(), false),
                                    LogKind::Tool => (accent, true),
                                    LogKind::Build => (ui.visuals().weak_text_color(), true),
                                    LogKind::Error => (Color32::from_rgb(0xf3, 0x8b, 0xa8), true),
                                    LogKind::Info => (ui.visuals().weak_text_color(), false),
                                };
                                let mut rt = RichText::new(t.as_str()).size(12.0).color(color);
                                if mono {
                                    rt = rt.monospace();
                                }
                                ui.label(rt);
                            }
                        });
                    });
                }

                // Built features, newest first, with undo
                let active: Vec<&Feature> = f.history.iter().rev().filter(|h| !h.undone).take(8).collect();
                if !active.is_empty() {
                    ui.add_space(6.0);
                    egui::CollapsingHeader::new(RichText::new(format!("Features you've built ({})", active.len())).size(12.0)).id_salt("forge-history").show(ui, |ui| {
                        for h in active {
                            ui.horizontal(|ui| {
                                if ui.add_enabled(!running, egui::Button::new("Undo").small()).on_hover_text(format!("Revert {} and rebuild", &h.commit[..8.min(h.commit.len())])).clicked() {
                                    task = Some(Task::Undo { feature: h.clone() });
                                }
                                ui.label(RichText::new(h.description.lines().next().unwrap_or_default()).size(12.0)).on_hover_text(format!("{}\n{}", h.branch, h.description));
                            });
                        }
                    });
                }
            });
        self.forge.open = open;
        if let Some(t) = task {
            self.forge.start(t);
        }
        if pick_source {
            if let Some(dir) = rfd::FileDialog::new().set_title("Where is Polyglot's source code?").pick_folder() {
                if forge::is_source(&dir) {
                    self.settings.forge_source = Some(dir.clone());
                    self.forge.source = Some(dir);
                    self.forge.reload_history();
                } else {
                    self.modal = Some(Modal::Message(format!("{} doesn't look like Polyglot's source (no Cargo.toml for polyglot).", dir.display())));
                }
            }
        }
        if restart {
            self.restart_into(ctx);
        }
    }

    /// Save everything, swap in the new build and start it, then close this window.
    fn restart_into(&mut self, ctx: &egui::Context) {
        let Some(Ok(built)) = self.forge.result.clone() else { return };
        if self.docs.iter().any(|d| d.dirty() && d.path.is_none()) {
            self.modal = Some(Modal::Message("Save or close your untitled files first, then restart.".into()));
            return;
        }
        for i in 0..self.docs.len() {
            if self.docs[i].dirty() {
                self.save(i, false);
            }
        }
        let exe = match forge::install(&built.binary) {
            Ok(e) => e,
            Err(e) => {
                self.modal = Some(Modal::Message(e));
                return;
            }
        };
        let mut cmd = std::process::Command::new(exe);
        if let Some(p) = self.active().and_then(|i| self.docs[i].path.clone()).or_else(|| self.ws.as_ref().map(|w| w.root.clone())) {
            cmd.arg(p);
        }
        cmd.env("POLYGLOT_CHILD", "1").env("POLYGLOT_RESTARTED", "1");
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        match cmd.spawn() {
            Ok(_) => {
                self.allow_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => self.modal = Some(Modal::Message(format!("Couldn't start the new version: {e}"))),
        }
    }
}
