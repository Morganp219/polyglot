#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! Polyglot — a fast native code editor written in Rust.
//!
//! Command line:
//!   polyglot                open the last folder
//!   polyglot .              open the current folder
//!   polyglot path/to/dir    open a folder
//!   polyglot file.py        open a file (created if it doesn't exist yet)
//!   polyglot ssh://me@box/~/project   open a folder on another machine over SSH
//!   polyglot -w …           stay attached to the terminal until the window closes

mod app;
mod code_view;
mod claude_cli;
mod claude;
mod devices;
mod edit_ops;
mod extensions;
mod forge;
mod git;
mod highlight;
mod syntax_tree;
mod outline;
mod icons;
mod split;
mod minimap;
mod multi_cursor;
mod terminal;
mod lsp;
mod debugger;
mod remote;
mod remote_ui;
mod live_server;
mod workspace;
mod vim;
mod keymap;

use std::path::PathBuf;

pub struct Start {
    pub folder: Option<PathBuf>,
    pub file: Option<PathBuf>,
}

fn parse_args() -> Result<(Start, bool), String> {
    let mut wait = false;
    let mut target = None;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "-w" | "--wait" => wait = true,
            "-h" | "--help" => {
                println!("Usage: polyglot [-w] [folder | file | ssh://[user@]host[:port]/path]\n  polyglot .                  open the current folder\n  polyglot notes.md           open (or create) a file\n  polyglot ssh://box/~/app    open a folder on another machine over SSH");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("polyglot {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => target = Some(a),
        }
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let Some(t) = target else { return Ok((Start { folder: None, file: None }, wait)) };
    if t.starts_with(remote::SCHEME) {
        // Connected (and `~` resolved) once the window is up.
        return Ok((Start { folder: Some(PathBuf::from(t)), file: None }, wait));
    }
    let wants_dir = t.ends_with('/') || t.ends_with(std::path::MAIN_SEPARATOR);
    let path = cwd.join(&t);
    if path.is_dir() {
        return Ok((Start { folder: Some(path.canonicalize().unwrap_or(path)), file: None }, wait));
    }
    if !path.exists() {
        if wants_dir {
            std::fs::create_dir_all(&path).map_err(|e| format!("Could not create {}: {e}", path.display()))?;
            return Ok((Start { folder: Some(path.canonicalize().unwrap_or(path)), file: None }, wait));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, "").map_err(|e| format!("Could not create {}: {e}", path.display()))?;
    }
    let file = path.canonicalize().unwrap_or(path);
    // Open the folder you're standing in when the file is inside it, otherwise the file's own folder.
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let folder = if file.starts_with(&cwd) { cwd } else { file.parent().map(PathBuf::from).unwrap_or(cwd) };
    Ok((Start { folder: Some(folder), file: Some(file) }, wait))
}

fn main() -> eframe::Result {
    // `ssh` runs Polyglot as its SSH_ASKPASS helper to get the password typed in the connect dialog.
    if std::env::var_os(remote::ASKPASS_ENV).is_some() {
        let prompt = std::env::args().nth(1).unwrap_or_default().to_lowercase();
        // Only answer password and passphrase prompts, never yes/no questions.
        if prompt.contains("password") || prompt.contains("passphrase") || prompt.contains("pin") {
            println!("{}", std::env::var(remote::PASSWORD_ENV).unwrap_or_default());
            std::process::exit(0);
        }
        std::process::exit(1);
    }
    let (start, wait) = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("polyglot: {e}");
            std::process::exit(1);
        }
    };
    // Like `code .`: hand the window to a background process and give the terminal back.
    if !wait && std::env::var_os("POLYGLOT_CHILD").is_none() && std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("own path"));
        if let Some(p) = start.file.as_ref().or(start.folder.as_ref()) {
            cmd.arg(p);
        }
        cmd.env("POLYGLOT_CHILD", "1").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        if cmd.spawn().is_ok() {
            return Ok(());
        }
    }
    // Restarted by "Build a feature": give the old window a moment to close and save its settings.
    if std::env::var_os("POLYGLOT_RESTARTED").is_some() {
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Polyglot")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([480.0, 320.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("Polyglot", options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, start)))))
}
