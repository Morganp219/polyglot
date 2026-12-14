//! "Connect to SSH Host…": pick a server and a folder, sign in, and open it as the workspace.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

use eframe::egui::{self, Color32, Id, Key, RichText, TextEdit};

use crate::remote;

pub struct ConnectDialog {
    host: String,
    folder: String,
    password: String,
    /// Hosts from `~/.ssh/config`, read when the dialog opens.
    config_hosts: Vec<String>,
    job: Option<Receiver<Result<PathBuf, String>>>,
    error: Option<String>,
    focus: bool,
}

pub enum Outcome {
    Open,
    Connected(PathBuf),
    Closed,
}

impl ConnectDialog {
    pub fn new(host: &str, folder: &str) -> Self {
        Self {
            host: host.into(),
            folder: if folder.is_empty() { "~".into() } else { folder.into() },
            password: String::new(),
            config_hosts: remote::config_hosts(),
            job: None,
            error: None,
            focus: true,
        }
    }

    /// Open the dialog and start connecting right away (for `polyglot ssh://…` and recent remotes).
    pub fn connecting(uri: &str, ctx: &egui::Context) -> Self {
        let (host, folder) = parse_target(uri);
        let mut d = Self::new(&host, &folder);
        d.start(ctx);
        d
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let (host, folder, ctx) = (self.host.trim().to_string(), self.folder.clone(), ctx.clone());
        let pw = Some(self.password.clone()).filter(|p| !p.is_empty());
        std::thread::spawn(move || {
            let _ = tx.send(remote::connect(&host, &folder, pw));
            ctx.request_repaint();
        });
        self.error = None;
        self.job = Some(rx);
    }

    pub fn ui(&mut self, ctx: &egui::Context, accent: Color32, recent: &[String]) -> Outcome {
        if let Some(rx) = &self.job {
            match rx.try_recv() {
                Ok(Ok(root)) => return Outcome::Connected(root),
                Ok(Err(e)) => {
                    self.error = Some(e);
                    self.job = None;
                }
                Err(_) => {}
            }
        }
        let busy = self.job.is_some();
        let mut connect = false;
        let mut cancel = false;
        let resp = egui::Modal::new(Id::new("ssh-connect")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(RichText::new("Connect to SSH Host").size(16.0).strong());
            ui.add_space(2.0);
            ui.label(RichText::new("Open a folder on another machine. Polyglot uses your ssh setup (~/.ssh/config, keys, agent); nothing is installed on the server.").weak().size(12.0));
            ui.add_space(10.0);
            let enter = |r: &egui::Response, ui: &egui::Ui| r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.add_enabled_ui(!busy, |ui| {
                egui::Grid::new("ssh-form").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                    ui.label("Host");
                    let r = ui.add(TextEdit::singleline(&mut self.host).hint_text("me@example.com, box:2222 or a ~/.ssh/config name").desired_width(f32::INFINITY));
                    if self.focus {
                        r.request_focus();
                        self.focus = false;
                    }
                    connect |= enter(&r, ui);
                    ui.end_row();
                    ui.label("Folder");
                    let r = ui.add(TextEdit::singleline(&mut self.folder).hint_text("~/projects/app").desired_width(f32::INFINITY));
                    connect |= enter(&r, ui);
                    ui.end_row();
                    ui.label("Password");
                    let r = ui.add(TextEdit::singleline(&mut self.password).password(true).hint_text("only if you don't use a key").desired_width(f32::INFINITY));
                    connect |= enter(&r, ui);
                    ui.end_row();
                });
                let chips: Vec<(String, String)> = recent
                    .iter()
                    .map(|r| (r.clone(), r.trim_start_matches(remote::SCHEME).to_string()))
                    .chain(self.config_hosts.iter().filter(|h| !recent.iter().any(|r| parse_target(r).0 == **h)).map(|h| (h.clone(), h.clone())))
                    .take(10)
                    .collect();
                if !chips.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("Recent and configured hosts").weak().size(11.5));
                    ui.horizontal_wrapped(|ui| {
                        for (value, label) in chips {
                            let b = egui::Button::new(RichText::new(label).size(12.0)).corner_radius(10.0).fill(ui.visuals().widgets.inactive.weak_bg_fill);
                            if ui.add(b).clicked() {
                                let (h, f) = parse_target(&value);
                                self.host = h;
                                if !f.is_empty() {
                                    self.folder = f;
                                    connect = true;
                                }
                            }
                        }
                    });
                }
            });
            if let Some(e) = &self.error {
                ui.add_space(8.0);
                ui.label(RichText::new(e).color(Color32::from_rgb(235, 110, 100)));
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if busy {
                    ui.spinner();
                    ui.label(format!("Connecting to {}…", self.host.trim()));
                } else if ui.add(egui::Button::new(RichText::new("Connect").color(Color32::WHITE)).fill(accent)).clicked() {
                    connect = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if (resp.should_close() && !busy) || cancel {
            // A connection still in flight just finishes in the background and is dropped.
            return Outcome::Closed;
        }
        if connect && !busy {
            if self.host.trim().is_empty() {
                self.error = Some("Enter a host first".into());
            } else {
                self.start(ctx);
            }
        }
        Outcome::Open
    }
}

/// `ssh://me@box/~/app` or `me@box` -> (host, folder). The folder may start with `~`.
pub fn parse_target(s: &str) -> (String, String) {
    let rest = s.trim().trim_start_matches(remote::SCHEME);
    match rest.find('/') {
        Some(i) => {
            let f = &rest[i..];
            let f = if f.starts_with("/~") { &f[1..] } else { f };
            (rest[..i].to_string(), f.to_string())
        }
        None => (rest.to_string(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_target;
    #[test]
    fn targets() {
        assert_eq!(parse_target("ssh://me@box/~/app"), ("me@box".into(), "~/app".into()));
        assert_eq!(parse_target("ssh://box:22/srv/www"), ("box:22".into(), "/srv/www".into()));
        assert_eq!(parse_target("dev"), ("dev".into(), String::new()));
    }
}
