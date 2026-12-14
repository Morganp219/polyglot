//! Breadcrumbs above each editor pane and the Outline view in the sidebar.
//! Symbols come from `crate::outline` (computed with the fold ranges in the background).

use std::collections::HashSet;
use std::path::PathBuf;

use eframe::egui::{self, Color32, FontId, Id, RichText, ScrollArea, Sense, TextEdit, Ui, Vec2};

use super::{App, GroupAction, GroupId};
use crate::edit_ops;
use crate::outline::{self, SymKind, Symbol};
use crate::workspace::fuzzy;

/// State of the Outline view.
#[derive(Default)]
pub struct OutlinePanel {
    pub filter: String,
    /// Collapsed symbols, by document id and the symbol's name path.
    collapsed: HashSet<(u64, String)>,
    /// Document and symbol last scrolled into view (follow the cursor only when it moves).
    followed: Option<(u64, Option<usize>)>,
}

/// What a click in the breadcrumbs or the outline asks for.
enum Nav {
    Symbol { doc: usize, line: usize, col: usize },
    Open(PathBuf),
}

pub fn kind_color(kind: SymKind, dark: bool) -> Color32 {
    use SymKind::*;
    let (d, l) = match kind {
        Function | Method | Constructor | Macro => ((198, 160, 246), (136, 57, 239)),
        Class | Struct | Interface | Enum | Type | Impl => ((238, 190, 110), (190, 120, 10)),
        Field | Variable | EnumMember => ((125, 196, 228), (30, 120, 190)),
        Constant => ((250, 179, 135), (210, 100, 30)),
        Module | Namespace => ((166, 218, 149), (40, 140, 60)),
        Key | Selector => ((243, 139, 168), (200, 50, 100)),
        Heading => ((137, 180, 250), (30, 102, 245)),
    };
    let c = if dark { d } else { l };
    Color32::from_rgb(c.0, c.1, c.2)
}

/// A symbol's colored kind badge, then its name.
fn symbol_row(ui: &mut Ui, s: &Symbol, selected: bool, width: f32, detail: Option<&str>) -> egui::Response {
    let h = 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width.max(40.0), h), Sense::click());
    let vis = ui.visuals();
    if selected {
        ui.painter().rect_filled(rect, 6.0, vis.selection.bg_fill.gamma_multiply(0.6));
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, vis.widgets.hovered.weak_bg_fill);
    }
    let color = kind_color(s.kind, vis.dark_mode);
    let badge = egui::Rect::from_center_size(rect.left_center() + Vec2::new(10.0, 0.0), Vec2::splat(15.0));
    ui.painter().rect_filled(badge, 4.0, color.gamma_multiply(0.18));
    ui.painter().text(badge.center(), egui::Align2::CENTER_CENTER, s.kind.badge(), FontId::monospace(10.5), color);
    let fg = if selected { vis.strong_text_color() } else { vis.text_color() };
    let name = ui.painter().layout_no_wrap(s.name.clone(), FontId::proportional(13.0), fg);
    let name_w = name.size().x;
    let text_pos = rect.left_center() + Vec2::new(22.0, -name.size().y / 2.0);
    let clip = rect.shrink2(Vec2::new(2.0, 0.0));
    ui.painter().with_clip_rect(clip).galley(text_pos, name, fg);
    if let Some(d) = detail.filter(|d| !d.is_empty()) {
        let g = ui.painter().layout_no_wrap(d.to_string(), FontId::proportional(11.5), fg.gamma_multiply(0.5));
        ui.painter().with_clip_rect(clip).galley(text_pos + Vec2::new(name_w + 8.0, 1.0), g, fg);
    }
    resp.on_hover_text_at_pointer(format!("{} · {} · line {}", s.name, s.kind.label(), s.line + 1))
}

/// Name path of a symbol, used to remember collapsed rows across reparses.
fn key_of(symbols: &[Symbol], i: usize) -> String {
    let p = outline::container_path(symbols, i);
    if p.is_empty() { symbols[i].name.clone() } else { format!("{p} › {}", symbols[i].name) }
}

impl App {
    fn apply_nav(&mut self, nav: Nav) {
        match nav {
            Nav::Symbol { doc, line, col } => self.goto_line_col(doc, line, col),
            Nav::Open(p) => {
                self.open_file(&p);
            }
        }
    }

    /// Put the cursor at a 0-based line and char column of a document.
    pub(super) fn goto_line_col(&mut self, doc: usize, line: usize, col: usize) {
        let Some(d) = self.docs.get_mut(doc) else { return };
        let total = d.text.split('\n').count();
        let line = line.min(total.saturating_sub(1));
        let start = edit_ops::line_start_char(&d.text, line + 1);
        let len = d.text.split('\n').nth(line).map(|s| s.chars().count()).unwrap_or(0);
        let c = start + col.min(len);
        d.jump = Some((c, c));
    }

    // -------------------------------------------------------------- breadcrumbs

    /// The path › symbol bar above a pane's editor.
    pub(super) fn breadcrumbs_ui(&mut self, ui: &mut Ui, gid: GroupId, accent: Color32, actions: &mut Vec<GroupAction>) {
        let Some(i) = self.layout.group(gid).and_then(|g| g.active) else { return };
        let cursor_line = self.layout.group(gid).map(|g| g.cursor.0.saturating_sub(1)).unwrap_or(0);
        let d = &self.docs[i];
        let mut nav = None;
        let dark = ui.visuals().dark_mode;
        let weak = ui.visuals().text_color().gamma_multiply(0.55);
        let normal = ui.visuals().text_color().gamma_multiply(0.85);
        let font = FontId::proportional(12.0);
        // Folders relative to the open folder, then the file.
        let mut parts: Vec<(String, Option<PathBuf>)> = vec![];
        if let Some(p) = &d.path {
            let rel = self.ws.as_ref().and_then(|w| p.strip_prefix(&w.root).ok()).map(|r| r.to_path_buf());
            let shown = rel.clone().unwrap_or_else(|| p.file_name().map(PathBuf::from).unwrap_or_default());
            let base = match &rel {
                Some(_) => self.ws.as_ref().map(|w| w.root.clone()),
                None => p.parent().map(|x| x.to_path_buf()),
            };
            let mut dir = base.unwrap_or_default();
            let comps: Vec<_> = shown.components().collect();
            for (n, c) in comps.iter().enumerate() {
                let name = c.as_os_str().to_string_lossy().into_owned();
                if n + 1 < comps.len() {
                    dir = dir.join(&name);
                    parts.push((name, Some(dir.clone())));
                } else {
                    parts.push((name, None));
                }
            }
        } else {
            parts.push((d.title.clone(), None));
        }
        let symbols = &d.outline.symbols;
        let chain = outline::chain_at(symbols, cursor_line);
        let ws_files = self.ws.as_ref().map(|w| w.files.as_slice());
        let row = ui.horizontal(|ui| {
            ui.set_height(20.0);
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.add_space(12.0);
            let sep = |ui: &mut Ui| {
                ui.label(RichText::new("›").size(12.0).color(weak));
            };
            let n_parts = parts.len();
            for (n, (name, dir)) in parts.iter().enumerate() {
                let is_file = n + 1 == n_parts;
                let color = if is_file { normal } else { weak };
                let r = ui.add(egui::Label::new(RichText::new(name).font(font.clone()).color(color)).sense(Sense::click()));
                let r = if r.hovered() { r.highlight() } else { r };
                // A folder lists its files; the file lists its top-level symbols.
                if let Some(dir) = dir {
                    egui::Popup::menu(&r).id(Id::new(("crumb-dir", gid, n))).show(|ui| {
                        ui.set_max_height(360.0);
                        ScrollArea::vertical().show(ui, |ui| {
                            let mut entries = folder_entries(ws_files, dir);
                            entries.retain(|e| !e.1.starts_with('.'));
                            entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.to_lowercase().cmp(&b.1.to_lowercase())));
                            for (is_dir, name, path) in entries.into_iter().take(300) {
                                if is_dir {
                                    ui.add_enabled(false, egui::Button::new(format!("{name}/")).frame(false));
                                } else if ui.add(egui::Button::new(name).frame(false)).clicked() {
                                    nav = Some(Nav::Open(path));
                                }
                            }
                        });
                    });
                } else {
                    let top = outline::siblings(symbols, None);
                    if !top.is_empty() {
                        let picked = symbol_menu(&r, Id::new(("crumb-file", gid)), symbols, &top, chain.first().copied(), dark);
                        if let Some(s) = picked {
                            nav = Some(Nav::Symbol { doc: i, line: symbols[s].line, col: symbols[s].col });
                        }
                    }
                }
                if !is_file || !chain.is_empty() {
                    sep(ui);
                }
            }
            // The symbols around the cursor; each lists its siblings.
            for (n, &s) in chain.iter().enumerate() {
                let sym = &symbols[s];
                let color = kind_color(sym.kind, dark);
                let mut job = egui::text::LayoutJob::default();
                job.append(sym.kind.badge(), 0.0, egui::TextFormat::simple(FontId::monospace(10.5), color));
                job.append(&sym.name, 5.0, egui::TextFormat::simple(font.clone(), if n + 1 == chain.len() { normal } else { weak }));
                let r = ui.add(egui::Label::new(job).sense(Sense::click()).truncate());
                let r = if r.hovered() { r.highlight() } else { r };
                let sibs = outline::siblings(symbols, sym.parent);
                if let Some(pick) = symbol_menu(&r, Id::new(("crumb-sym", gid, n)), symbols, &sibs, Some(s), dark) {
                    nav = Some(Nav::Symbol { doc: i, line: symbols[pick].line, col: symbols[pick].col });
                }
                if n + 1 < chain.len() {
                    sep(ui);
                }
            }
            let _ = accent;
        });
        if row.response.clicked() || nav.is_some() {
            actions.push(GroupAction::Focus(gid));
        }
        if let Some(n) = nav {
            self.apply_nav(n);
        }
    }

    // -------------------------------------------------------------- outline view

    pub(super) fn outline_ui(&mut self, ui: &mut Ui, accent: Color32) {
        let Some(i) = self.active() else {
            ui.add_space(12.0);
            ui.vertical_centered(|ui| ui.weak("Open a file to see its outline"));
            return;
        };
        let doc_id = self.docs[i].id.value();
        let cursor_line = self.layout.focused().cursor.0.saturating_sub(1);
        let mut nav = None;
        let mut collapse_all = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(&self.docs[i].title).size(12.0).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Expand").on_hover_text("Expand all").clicked() {
                    collapse_all = Some(false);
                }
                if ui.small_button("Collapse").on_hover_text("Collapse all").clicked() {
                    collapse_all = Some(true);
                }
            });
        });
        ui.add(TextEdit::singleline(&mut self.outline.filter).hint_text("Filter symbols").desired_width(f32::INFINITY));
        ui.add_space(4.0);
        let d = &self.docs[i];
        let symbols = &d.outline.symbols;
        if symbols.is_empty() {
            ui.add_space(8.0);
            let lsp_on = self.settings.lsp && d.path.as_deref().map(|p| self.lsp.attached(p)).unwrap_or(false);
            ui.weak(if lsp_on { "No symbols found in this file yet." } else { "No symbols found. Polyglot reads symbols with Tree-sitter for 23 languages, Markdown headings, and from a language server when one is installed." });
            return;
        }
        let has_kids: Vec<bool> = (0..symbols.len()).map(|k| symbols.get(k + 1).map(|n| n.parent == Some(k)).unwrap_or(false)).collect();
        let panel = &mut self.outline;
        if let Some(c) = collapse_all {
            panel.collapsed.retain(|k| k.0 != doc_id);
            if c {
                for k in (0..symbols.len()).filter(|k| has_kids[*k]) {
                    panel.collapsed.insert((doc_id, key_of(symbols, k)));
                }
            }
        }
        let chain = outline::chain_at(symbols, cursor_line);
        let current = chain.last().copied();
        let q = panel.filter.trim().to_string();
        // Rows to show: (symbol, fuzzy score) in document order, skipping collapsed subtrees.
        let mut rows: Vec<usize> = vec![];
        if q.is_empty() {
            let mut skip_below: Option<u16> = None;
            for (k, s) in symbols.iter().enumerate() {
                if let Some(dp) = skip_below {
                    if s.depth > dp {
                        continue;
                    }
                    skip_below = None;
                }
                rows.push(k);
                if has_kids[k] && panel.collapsed.contains(&(doc_id, key_of(symbols, k))) {
                    // The cursor's own symbol stays reachable: don't hide it.
                    skip_below = Some(s.depth);
                }
            }
        } else {
            let mut scored: Vec<(i32, usize)> = symbols.iter().enumerate().filter_map(|(k, s)| fuzzy(&q, &s.name).map(|(sc, _)| (sc, k))).collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            rows = scored.into_iter().map(|x| x.1).collect();
        }
        // Follow the cursor: scroll its symbol into view when it changes.
        let follow = panel.followed != Some((doc_id, current));
        panel.followed = Some((doc_id, current));
        let row_h = 22.0;
        let scroll_row = if follow { current.and_then(|c| rows.iter().position(|r| *r == c)) } else { None };
        let mut toggles = vec![];
        let mut sa = ScrollArea::vertical().auto_shrink([false, false]).id_salt(("outline", doc_id));
        if let Some(r) = scroll_row {
            // Keep the current row a few rows below the top when it was off screen.
            let y = (r as f32 * (row_h + ui.spacing().item_spacing.y) - 3.0 * row_h).max(0.0);
            let st = egui::scroll_area::State::load(ui.ctx(), ui.make_persistent_id(("outline", doc_id)));
            let visible = st.map(|s| y + 3.0 * row_h >= s.offset().y && y + 4.0 * row_h <= s.offset().y + ui.available_height()).unwrap_or(false);
            if !visible {
                sa = sa.vertical_scroll_offset(y);
            }
        }
        sa.show_rows(ui, row_h, rows.len(), |ui, range| {
            for &k in &rows[range] {
                let s = &symbols[k];
                let indent = if q.is_empty() { s.depth as f32 * 14.0 } else { 0.0 };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(indent);
                    // Chevron
                    let (cr, cresp) = ui.allocate_exact_size(Vec2::new(14.0, row_h), Sense::click());
                    if q.is_empty() && has_kids[k] {
                        let open = !panel.collapsed.contains(&(doc_id, key_of(symbols, k)));
                        let c = cr.center();
                        let col = ui.visuals().text_color().gamma_multiply(if cresp.hovered() { 0.9 } else { 0.5 });
                        let pts = if open {
                            vec![c + Vec2::new(-3.5, -1.5), c + Vec2::new(3.5, -1.5), c + Vec2::new(0.0, 2.5)]
                        } else {
                            vec![c + Vec2::new(-1.5, -3.5), c + Vec2::new(2.5, 0.0), c + Vec2::new(-1.5, 3.5)]
                        };
                        ui.painter().add(egui::Shape::convex_polygon(pts, col, egui::Stroke::NONE));
                        if cresp.clicked() {
                            toggles.push(k);
                        }
                    }
                    let detail = if q.is_empty() { None } else { Some(outline::container_path(symbols, k)) };
                    let w = ui.available_width();
                    let r = symbol_row(ui, s, Some(k) == current, w, detail.as_deref());
                    if Some(k) == current {
                        ui.painter().rect_filled(egui::Rect::from_min_size(r.rect.left_top() + Vec2::new(0.0, 4.0), Vec2::new(2.5, row_h - 8.0)), 1.5, accent);
                    }
                    if r.clicked() {
                        nav = Some(Nav::Symbol { doc: i, line: s.line, col: s.col });
                    }
                    if r.double_clicked() && has_kids[k] {
                        toggles.push(k);
                    }
                });
            }
        });
        for k in toggles {
            let key = (doc_id, key_of(symbols, k));
            if !panel.collapsed.remove(&key) {
                panel.collapsed.insert(key);
            }
        }
        if let Some(n) = nav {
            self.apply_nav(n);
        }
    }
}

/// A folder's entries as (is_dir, name, path). Uses the workspace's file index (no disk or
/// SSH round trip per frame); a folder outside the workspace is read from local disk.
fn folder_entries(ws_files: Option<&[PathBuf]>, dir: &std::path::Path) -> Vec<(bool, String, PathBuf)> {
    if let Some(files) = ws_files {
        let mut seen = HashSet::new();
        let mut out = vec![];
        for f in files {
            let Ok(rest) = f.strip_prefix(dir) else { continue };
            let mut comps = rest.components();
            let Some(first) = comps.next() else { continue };
            let name = first.as_os_str().to_string_lossy().into_owned();
            let is_dir = comps.next().is_some();
            if seen.insert(name.clone()) {
                out.push((is_dir, name.clone(), dir.join(&name)));
            }
        }
        if !out.is_empty() || crate::remote::is_remote(dir) {
            return out;
        }
    }
    if crate::remote::is_remote(dir) {
        return vec![];
    }
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| (e.path().is_dir(), e.file_name().to_string_lossy().into_owned(), e.path())).collect())
        .unwrap_or_default()
}

/// A dropdown of symbols under a breadcrumb; returns the one clicked.
fn symbol_menu(r: &egui::Response, id: Id, symbols: &[Symbol], items: &[usize], current: Option<usize>, _dark: bool) -> Option<usize> {
    let mut picked = None;
    egui::Popup::menu(r).id(id).width(280.0).show(|ui| {
        ui.set_min_width(240.0);
        let row_h = 22.0;
        let scroll_to = current.and_then(|c| items.iter().position(|x| *x == c));
        let first_open = ui.ctx().memory(|m| !m.data.get_temp::<bool>(id.with("seen")).unwrap_or(false));
        ui.ctx().memory_mut(|m| m.data.insert_temp(id.with("seen"), true));
        ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            for (n, &k) in items.iter().enumerate() {
                let resp = symbol_row(ui, &symbols[k], Some(k) == current, ui.available_width().max(240.0), None);
                if first_open && Some(n) == scroll_to {
                    resp.scroll_to_me(Some(egui::Align::Center));
                }
                if resp.clicked() {
                    picked = Some(k);
                    ui.close();
                }
            }
        });
        let _ = row_h;
    });
    // Forget the "already scrolled" mark when the menu closes, so it centers again next time.
    if !egui::Popup::is_id_open(&r.ctx, id) {
        r.ctx.memory_mut(|m| m.data.remove::<bool>(id.with("seen")));
    }
    picked
}
