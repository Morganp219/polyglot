//! Polyglot — a fast native code editor written in Rust.

mod app;
mod edit_ops;
mod highlight;
mod icons;
mod terminal;
mod workspace;

fn main() -> eframe::Result {
    let start = std::env::args().nth(1).map(std::path::PathBuf::from);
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
