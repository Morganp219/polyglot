//! Built-in terminal: real shells on a pseudo-terminal, drawn with the painter.
//!
//! Each session runs the user's login shell through `portable-pty`, feeds its output into a
//! `vt100` screen on a reader thread, and the panel paints that screen cell by cell.
#![allow(deprecated)] // egui 0.38 deprecates `Id::new`; the rest of the app still uses it too.

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, pos2, vec2, Color32, CornerRadius, FontId, Id, Key, Modifiers, Rect, Sense, Stroke, Ui};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

const SCROLLBACK: usize = 5000;

/// Captures the window title that shells and programs set with OSC 0/2.
#[derive(Default)]
struct Callbacks {
    title: Option<String>,
}
impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        let t = String::from_utf8_lossy(title).trim().to_string();
        self.title = (!t.is_empty()).then_some(t);
    }
}

type Parser = vt100::Parser<Callbacks>;

pub struct Session {
    id: u64,
    shell: String,
    parser: Arc<Mutex<Parser>>,
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    exited: Arc<AtomicBool>,
    size: (u16, u16),
    /// Mouse selection in visible screen cells (row, col): anchor and head.
    selection: Option<((u16, u16), (u16, u16))>,
}

impl Session {
    fn spawn(id: u64, cwd: Option<&Path>, ctx: &egui::Context) -> Result<Self, String> {
        let (rows, cols) = (24u16, 80u16);
        let pty = native_pty_system()
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())?;
        let mut cmd = match cwd.and_then(crate::remote::split) {
            // A remote folder: a login shell on the server, in that folder, over the shared SSH connection.
            // If the server needs a password again, ssh asks for it right in the terminal.
            Some((host, dir)) => {
                let mut c = CommandBuilder::new("ssh");
                c.args(crate::remote::ssh_args(&host, true));
                c.arg(format!("cd {} 2>/dev/null; exec \"$SHELL\" -l", crate::remote::quote(&dir)));
                c
            }
            None => {
                let mut c = CommandBuilder::new_default_prog();
                if let Some(dir) = cwd.filter(|d| d.is_dir()) {
                    c.cwd(dir);
                }
                c
            }
        };
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "Polyglot");
        let child = pty.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pty.master.take_writer().map_err(|e| e.to_string())?;
        let parser = Arc::new(Mutex::new(Parser::new_with_callbacks(nz(rows), nz(cols), SCROLLBACK, Callbacks::default())));
        let exited = Arc::new(AtomicBool::new(false));
        {
            let (parser, exited, ctx) = (parser.clone(), exited.clone(), ctx.clone());
            std::thread::Builder::new()
                .name(format!("polyglot-term-{id}"))
                .spawn(move || {
                    let mut buf = [0u8; 16 * 1024];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if let Ok(mut p) = parser.lock() {
                                    p.process(&buf[..n]);
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                    exited.store(true, Ordering::Relaxed);
                    ctx.request_repaint();
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            id,
            shell: cwd.and_then(crate::remote::host_of).map(|h| format!("ssh {h}")).unwrap_or_else(shell_name),
            parser,
            writer,
            master: pty.master,
            child,
            exited,
            size: (rows, cols),
            selection: None,
        })
    }

    fn write(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(2), cols.max(10));
        if (rows, cols) == self.size {
            return;
        }
        self.size = (rows, cols);
        self.selection = None;
        if let Ok(mut p) = self.parser.lock() {
            p.screen_mut().set_size(nz(rows), nz(cols));
        }
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }

    pub fn title(&self) -> String {
        let t = self.parser.lock().ok().and_then(|p| p.callbacks().title.clone());
        t.unwrap_or_else(|| self.shell.clone())
    }

    fn alive(&self) -> bool {
        !self.exited.load(Ordering::Relaxed)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n.max(1)).unwrap_or(NonZeroU16::MIN)
}

fn shell_name() -> String {
    #[cfg(windows)]
    let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd".into());
    #[cfg(not(windows))]
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    Path::new(&shell).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or(shell)
}

// ------------------------------------------------------------------ panel

/// What the panel asks the app to do after drawing.
pub enum PanelAction {
    None,
    Hide,
}

pub struct Terminal {
    sessions: Vec<Session>,
    active: usize,
    next_id: u64,
    pub open: bool,
    /// Whether the terminal had keyboard focus last frame (so app shortcuts can step aside).
    pub focused: bool,
    focus_next: bool,
    error: Option<String>,
}

impl Default for Terminal {
    fn default() -> Self {
        Self { sessions: vec![], active: 0, next_id: 1, open: false, focused: false, focus_next: false, error: None }
    }
}

impl Terminal {
    /// Show the panel (starting a shell if there is none) and focus it, or hide it.
    pub fn toggle(&mut self, cwd: Option<&Path>, ctx: &egui::Context) {
        if self.open && self.focused {
            self.open = false;
            self.focused = false;
            return;
        }
        self.open = true;
        if self.sessions.is_empty() {
            self.new_session(cwd, ctx);
        }
        self.focus_next = true;
    }

    pub fn new_session(&mut self, cwd: Option<&Path>, ctx: &egui::Context) {
        self.open = true;
        match Session::spawn(self.next_id, cwd, ctx) {
            Ok(s) => {
                self.next_id += 1;
                self.sessions.push(s);
                self.active = self.sessions.len() - 1;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("Couldn't start a shell: {e}")),
        }
        self.focus_next = true;
    }

    /// Open a new terminal tab and type a command line into its shell (extension commands).
    pub fn run_command(&mut self, line: &str, cwd: Option<&Path>, ctx: &egui::Context) {
        self.new_session(cwd, ctx);
        if self.error.is_none() {
            if let Some(s) = self.sessions.get_mut(self.active) {
                s.write(format!("{line}\r").as_bytes());
            }
        }
    }

    pub fn kill_active(&mut self) {
        if self.active < self.sessions.len() {
            self.sessions.remove(self.active);
            self.active = self.active.min(self.sessions.len().saturating_sub(1));
        }
        if self.sessions.is_empty() {
            self.open = false;
            self.focused = false;
        }
    }

    pub fn clear_active(&mut self) {
        if let Some(s) = self.sessions.get_mut(self.active) {
            if let Ok(mut p) = s.parser.lock() {
                p.screen_mut().clear_scrollback();
            }
            s.write(b"\x0c"); // Ctrl+L: let the shell redraw its prompt at the top
        }
    }

    /// Draw the panel contents: a header with session pills and the active screen.
    pub fn ui(&mut self, ui: &mut Ui, accent: Color32, font_size: f32, cwd: Option<&Path>) -> PanelAction {
        // Shells that exited close their tab, like other editors.
        let before = self.sessions.len();
        self.sessions.retain(|s| s.alive());
        if self.sessions.len() != before {
            self.active = self.active.min(self.sessions.len().saturating_sub(1));
            if self.sessions.is_empty() && self.error.is_none() {
                self.focused = false;
                return PanelAction::Hide;
            }
        }
        let mut action = PanelAction::None;

        // ---- header
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.add_space(4.0);
            let (r, _) = ui.allocate_exact_size(vec2(18.0, 24.0), Sense::hover());
            crate::icons::paint(ui.painter(), Rect::from_center_size(r.center(), vec2(16.0, 16.0)), crate::icons::Icon::Terminal, accent);
            ui.label(egui::RichText::new("Terminal").size(12.5).family(egui::FontFamily::Name("bold".into())));
            ui.add_space(8.0);
            let mut pick = None;
            let mut close = None;
            for (i, s) in self.sessions.iter().enumerate() {
                let on = i == self.active;
                let label = s.title();
                let label = if label.chars().count() > 28 { format!("{}…", label.chars().take(27).collect::<String>()) } else { label };
                let font = FontId::proportional(12.0);
                let fg = if on { ui.visuals().strong_text_color() } else { ui.visuals().text_color().gamma_multiply(0.6) };
                let tw = ui.painter().layout_no_wrap(label.clone(), font.clone(), fg).size().x;
                let (rect, resp) = ui.allocate_exact_size(vec2(tw + 46.0, 24.0), Sense::click());
                let x_rect = Rect::from_center_size(rect.right_center() - vec2(13.0, 0.0), vec2(16.0, 16.0));
                let x_resp = ui.interact(x_rect, Id::new(("term-x", s.id)), Sense::click());
                if on {
                    ui.painter().rect_filled(rect, 12.0, accent.gamma_multiply(0.18));
                } else if resp.hovered() || x_resp.hovered() {
                    ui.painter().rect_filled(rect, 12.0, ui.visuals().widgets.hovered.weak_bg_fill);
                }
                ui.painter().circle_filled(rect.left_center() + vec2(12.0, 0.0), 3.5, if on { accent } else { fg.gamma_multiply(0.6) });
                ui.painter().text(rect.left_center() + vec2(22.0, 0.0), egui::Align2::LEFT_CENTER, label, font, fg);
                if on || resp.hovered() || x_resp.hovered() {
                    if x_resp.hovered() {
                        ui.painter().circle_filled(x_rect.center(), 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
                    }
                    crate::icons::paint(ui.painter(), x_rect.shrink(2.0), crate::icons::Icon::Close, fg);
                }
                if x_resp.clicked() {
                    close = Some(i);
                } else if resp.clicked() {
                    pick = Some(i);
                }
            }
            if crate::icons::button(ui, crate::icons::Icon::Plus, 24.0, false, "New terminal").clicked() {
                self.new_session(cwd, ui.ctx());
            }
            if let Some(i) = pick {
                self.active = i;
                self.focus_next = true;
            }
            if let Some(i) = close {
                self.active = i;
                self.kill_active();
                if self.sessions.is_empty() {
                    action = PanelAction::Hide;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(4.0);
                if crate::icons::button(ui, crate::icons::Icon::ChevronDown, 24.0, false, "Hide panel").clicked() {
                    action = PanelAction::Hide;
                }
                if crate::icons::button(ui, crate::icons::Icon::Clear, 24.0, false, "Clear").clicked() {
                    self.clear_active();
                    self.focus_next = true;
                }
            });
        });
        ui.add_space(4.0);

        if let Some(err) = &self.error {
            ui.label(egui::RichText::new(err).color(ui.visuals().warn_fg_color));
        }
        if matches!(action, PanelAction::Hide) {
            self.focused = false;
            return action;
        }
        let Some(session) = self.sessions.get_mut(self.active) else {
            self.focused = false;
            return action;
        };

        // ---- screen
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let id = Id::new(("terminal-screen", session.id));
        let resp = ui.interact(rect, id, Sense::click_and_drag());
        if self.focus_next || resp.clicked() || resp.drag_started() {
            ui.memory_mut(|m| m.request_focus(id));
            self.focus_next = false;
        }
        let focused = ui.memory(|m| m.has_focus(id));
        self.focused = focused;
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true })
            });
        }

        let font = FontId::monospace((font_size - 1.0).max(8.0));
        let (cw, ch) = ui.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let ch = ch.ceil();
        let inner = rect.shrink2(vec2(12.0, 4.0));
        let rows = ((inner.height() / ch).floor() as u16).max(2);
        let cols = ((inner.width() / cw).floor() as u16).max(10);
        session.resize(rows, cols);

        // Mouse wheel scrolls through history.
        if resp.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                if let Ok(mut p) = session.parser.lock() {
                    let lines = (dy / ch).round() as i64;
                    if lines != 0 && !p.screen().alternate_screen() {
                        let cur = p.screen().scrollback() as i64;
                        p.screen_mut().set_scrollback((cur + lines).max(0) as usize);
                    }
                }
            }
        }

        // Mouse selection, in cells.
        let cell_at = |p: egui::Pos2| -> (u16, u16) {
            let c = ((p.x - inner.left()) / cw).floor().clamp(0.0, (cols - 1) as f32) as u16;
            let r = ((p.y - inner.top()) / ch).floor().clamp(0.0, (rows - 1) as f32) as u16;
            (r, c)
        };
        if resp.drag_started() {
            if let Some(p) = resp.interact_pointer_pos() {
                let c = cell_at(p);
                session.selection = Some((c, c));
            }
        } else if resp.dragged() {
            if let (Some(p), Some(sel)) = (resp.interact_pointer_pos(), session.selection.as_mut()) {
                sel.1 = cell_at(p);
            }
        } else if resp.clicked() {
            session.selection = None;
        }
        let selection = session.selection.map(|(a, b)| if a <= b { (a, b) } else { (b, a) }).filter(|(a, b)| a != b);

        // ---- keyboard
        if focused {
            let (events, app_cursor, bracketed) = {
                let p = session.parser.lock().ok();
                let app_cursor = p.as_ref().map(|p| p.screen().application_cursor()).unwrap_or(false);
                let bracketed = p.as_ref().map(|p| p.screen().bracketed_paste()).unwrap_or(false);
                (ui.input(|i| i.events.clone()), app_cursor, bracketed)
            };
            let mut out: Vec<u8> = vec![];
            for ev in events {
                match ev {
                    egui::Event::Text(t) => out.extend_from_slice(t.as_bytes()),
                    egui::Event::Paste(t) => {
                        let t = t.replace("\r\n", "\r").replace('\n', "\r");
                        if bracketed {
                            out.extend_from_slice(b"\x1b[200~");
                            out.extend_from_slice(t.as_bytes());
                            out.extend_from_slice(b"\x1b[201~");
                        } else {
                            out.extend_from_slice(t.as_bytes());
                        }
                    }
                    egui::Event::Copy | egui::Event::Cut => {
                        // With text selected, copy it. Otherwise Ctrl+C / Ctrl+X go to the shell.
                        if let Some(((r0, c0), (r1, c1))) = selection {
                            if let Ok(p) = session.parser.lock() {
                                ui.ctx().copy_text(p.screen().contents_between(r0, c0, r1, c1 + 1));
                            }
                            session.selection = None;
                        } else if !cfg!(target_os = "macos") {
                            out.push(if matches!(ev, egui::Event::Copy) { 0x03 } else { 0x18 });
                        }
                    }
                    egui::Event::Key { key, pressed: true, modifiers, .. } => {
                        if let Some(bytes) = key_bytes(key, modifiers, app_cursor) {
                            out.extend_from_slice(&bytes);
                        }
                    }
                    _ => {}
                }
            }
            if !out.is_empty() {
                session.selection = None;
                if let Ok(mut p) = session.parser.lock() {
                    p.screen_mut().set_scrollback(0);
                }
                session.write(&out);
            }
        }

        // ---- paint
        let painter = ui.painter_at(rect);
        let vis = ui.visuals();
        let dark = vis.dark_mode;
        let default_fg = vis.text_color();
        let Ok(p) = session.parser.lock() else { return action };
        let screen = p.screen();
        let (srows, scols) = screen.size();
        let (srows, scols) = (srows.get().min(rows), scols.get().min(cols));
        let sel_contains = |r: u16, c: u16| selection.map(|(a, b)| (r, c) >= a && (r, c) <= b).unwrap_or(false);
        for r in 0..srows {
            let y = inner.top() + r as f32 * ch;
            let mut c = 0;
            while c < scols {
                let Some(cell) = screen.cell(r, c) else { break };
                if cell.is_wide_continuation() {
                    c += 1;
                    continue;
                }
                let width = if cell.is_wide() { 2 } else { 1 };
                let x = inner.left() + c as f32 * cw;
                let mut fg = ansi(cell.fgcolor(), default_fg, dark, true);
                let mut bg = ansi(cell.bgcolor(), Color32::TRANSPARENT, dark, false);
                if cell.bold() && matches!(cell.fgcolor(), vt100::Color::Idx(0..=7)) {
                    if let vt100::Color::Idx(i) = cell.fgcolor() {
                        fg = ansi(vt100::Color::Idx(i + 8), default_fg, dark, true);
                    }
                }
                if cell.dim() {
                    fg = fg.gamma_multiply(0.6);
                }
                if cell.inverse() {
                    let f = if bg == Color32::TRANSPARENT { vis.extreme_bg_color } else { bg };
                    bg = fg;
                    fg = f;
                }
                if sel_contains(r, c) {
                    bg = accent.gamma_multiply(0.35);
                }
                let cell_rect = Rect::from_min_size(pos2(x, y), vec2(cw * width as f32, ch));
                if bg != Color32::TRANSPARENT {
                    painter.rect_filled(cell_rect.expand2(vec2(0.3, 0.0)), 0.0, bg);
                }
                let text = cell.contents();
                if !text.is_empty() && text != " " {
                    painter.text(pos2(x, y), egui::Align2::LEFT_TOP, text, font.clone(), fg);
                }
                if cell.underline() {
                    painter.line_segment([pos2(x, y + ch - 1.5), pos2(x + cw * width as f32, y + ch - 1.5)], Stroke::new(1.0, fg));
                }
                c += width;
            }
        }
        // Cursor: a solid block when focused, an outline when not.
        if screen.scrollback() == 0 && !screen.hide_cursor() {
            let (cr, cc) = screen.cursor_position();
            let r = Rect::from_min_size(pos2(inner.left() + cc as f32 * cw, inner.top() + cr as f32 * ch), vec2(cw, ch));
            if focused {
                painter.rect_filled(r, CornerRadius::same(2), accent.gamma_multiply(0.85));
                if let Some(cell) = screen.cell(cr, cc) {
                    let t = cell.contents();
                    if !t.is_empty() {
                        painter.text(r.min, egui::Align2::LEFT_TOP, t, font.clone(), vis.extreme_bg_color);
                    }
                }
            } else {
                painter.rect_stroke(r, CornerRadius::same(2), Stroke::new(1.0, accent.gamma_multiply(0.7)), egui::StrokeKind::Inside);
            }
        }
        // History indicator
        if screen.scrollback() > 0 {
            let label = format!("↑ {} lines", screen.scrollback());
            let g = painter.layout_no_wrap(label, FontId::proportional(11.0), vis.text_color());
            let chip = Rect::from_min_size(pos2(rect.right() - g.size().x - 26.0, rect.top() + 4.0), g.size() + vec2(16.0, 6.0));
            painter.rect_filled(chip, 10.0, vis.faint_bg_color);
            painter.galley(chip.min + vec2(8.0, 3.0), g, vis.text_color());
        }
        action
    }
}

/// Bytes a key press sends to the shell, xterm style.
fn key_bytes(key: Key, m: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let csi_mod = |base: &str, fin: char| -> Vec<u8> {
        let n = 1 + (m.shift as u8) + 2 * (m.alt as u8) + 4 * (m.ctrl as u8);
        if n > 1 { format!("\x1b[1;{n}{fin}").into_bytes() } else { format!("{base}{fin}").into_bytes() }
    };
    let arrow = |fin: char| csi_mod(if app_cursor { "\x1bO" } else { "\x1b[" }, fin);
    let tilde = |code: u8| -> Vec<u8> {
        let n = 1 + (m.shift as u8) + 2 * (m.alt as u8) + 4 * (m.ctrl as u8);
        if n > 1 { format!("\x1b[{code};{n}~").into_bytes() } else { format!("\x1b[{code}~").into_bytes() }
    };
    let b = match key {
        Key::Enter => if m.alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() },
        Key::Backspace => if m.alt || (cfg!(target_os = "macos") && m.mac_cmd) { b"\x1b\x7f".to_vec() } else if m.ctrl { b"\x08".to_vec() } else { b"\x7f".to_vec() },
        Key::Tab => if m.shift { b"\x1b[Z".to_vec() } else { b"\t".to_vec() },
        Key::Escape => b"\x1b".to_vec(),
        Key::ArrowUp => arrow('A'),
        Key::ArrowDown => arrow('B'),
        Key::ArrowRight => if cfg!(target_os = "macos") && m.alt { b"\x1bf".to_vec() } else { arrow('C') },
        Key::ArrowLeft => if cfg!(target_os = "macos") && m.alt { b"\x1bb".to_vec() } else { arrow('D') },
        Key::Home => arrow('H'),
        Key::End => arrow('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F1 => b"\x1bOP".to_vec(),
        Key::F2 => b"\x1bOQ".to_vec(),
        Key::F3 => b"\x1bOR".to_vec(),
        Key::F4 => b"\x1bOS".to_vec(),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        _ if m.ctrl && !m.mac_cmd => {
            // Ctrl+letter and friends → control characters. (Plain letters arrive as Text events.)
            let name = key.symbol_or_name();
            let c = name.chars().next()?;
            let code = match c {
                'A'..='Z' if name.len() == 1 => c as u8 - b'A' + 1,
                'a'..='z' if name.len() == 1 => c as u8 - b'a' + 1,
                '[' => 0x1b,
                '\\' => 0x1c,
                ']' => 0x1d,
                '6' | '^' => 0x1e,
                '-' | '_' => 0x1f,
                '2' | '@' | ' ' => 0x00,
                _ => return None,
            };
            let mut v = vec![];
            if m.alt {
                v.push(0x1b);
            }
            v.push(code);
            v
        }
        _ => return None,
    };
    Some(b)
}

/// Map a vt100 color to egui, with a palette tuned for dark or light themes.
fn ansi(c: vt100::Color, default: Color32, dark: bool, _fg: bool) -> Color32 {
    const DARK: [(u8, u8, u8); 16] = [
        (69, 71, 90), (243, 139, 168), (166, 227, 161), (249, 226, 175), (137, 180, 250), (245, 194, 231), (148, 226, 213), (186, 194, 222),
        (88, 91, 112), (243, 139, 168), (166, 227, 161), (249, 226, 175), (137, 180, 250), (245, 194, 231), (148, 226, 213), (230, 233, 245),
    ];
    const LIGHT: [(u8, u8, u8); 16] = [
        (92, 95, 119), (210, 15, 57), (64, 160, 43), (223, 142, 29), (30, 102, 245), (234, 118, 203), (23, 146, 153), (172, 176, 190),
        (108, 111, 133), (210, 15, 57), (64, 160, 43), (223, 142, 29), (30, 102, 245), (234, 118, 203), (23, 146, 153), (76, 79, 105),
    ];
    match c {
        vt100::Color::Default => default,
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
        vt100::Color::Idx(i) if i < 16 => {
            let (r, g, b) = if dark { DARK[i as usize] } else { LIGHT[i as usize] };
            Color32::from_rgb(r, g, b)
        }
        vt100::Color::Idx(i) if i < 232 => {
            let i = i - 16;
            let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Color32::from_rgb(step(i / 36), step((i / 6) % 6), step(i % 6))
        }
        vt100::Color::Idx(i) => {
            let v = 8 + (i - 232) * 10;
            Color32::from_rgb(v, v, v)
        }
    }
}
