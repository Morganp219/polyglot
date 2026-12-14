//! Vector icons drawn with the painter, so the UI never depends on icon fonts.

use eframe::egui::{self, pos2, vec2, Color32, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, Ui};

#[derive(Clone, Copy)]
pub enum Icon {
    Files,
    Search,
    Gear,
    Palette,
    NewFile,
    NewFolder,
    Refresh,
    ChevronRight,
    ChevronDown,
    Folder,
    Menu,
    Sparkle,
    Terminal,
    Plus,
    Close,
    Clear,
    Branch,
    Claude,
    SplitRight,
    SplitDown,
    Bug,
    Play,
    Pause,
    StepOver,
    StepInto,
    StepOut,
    Stop,
    Phone,
    Back,
    Home,
    Recents,
    Moon,
    Camera,
    Blocks,
    /// Live Server: a dot with radio waves on both sides.
    Broadcast,
}

pub fn paint(p: &Painter, r: Rect, icon: Icon, color: Color32) {
    let s = Stroke::new((r.width() / 14.0).clamp(1.2, 1.8), color);
    let c = r.center();
    let u = r.width() / 24.0; // design grid: 24 units
    let at = |x: f32, y: f32| pos2(r.left() + x * u, r.top() + y * u);
    let poly = |pts: &[Pos2]| Shape::line(pts.to_vec(), s);
    match icon {
        Icon::Files => {
            p.add(poly(&[at(14.0, 2.0), at(6.0, 2.0), at(5.0, 3.0), at(5.0, 21.0), at(6.0, 22.0), at(18.0, 22.0), at(19.0, 21.0), at(19.0, 7.0), at(14.0, 2.0), at(14.0, 7.0), at(19.0, 7.0)]));
        }
        Icon::Search => {
            p.circle_stroke(at(10.5, 10.5), 6.5 * u, s);
            p.line_segment([at(15.5, 15.5), at(21.0, 21.0)], s);
        }
        Icon::Gear => {
            p.circle_stroke(c, 3.0 * u, s);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let d = vec2(a.cos(), a.sin());
                p.line_segment([c + d * 6.5 * u, c + d * 9.5 * u], Stroke::new(s.width * 1.8, color));
            }
            p.circle_stroke(c, 6.5 * u, s);
        }
        Icon::Palette => {
            p.circle_stroke(c, 9.0 * u, s);
            for (x, y) in [(8.0, 9.0), (12.0, 7.0), (16.0, 9.0), (8.5, 14.0)] {
                p.circle_filled(at(x, y), 1.5 * u, color);
            }
        }
        Icon::NewFile => {
            p.add(poly(&[at(13.0, 3.0), at(6.0, 3.0), at(6.0, 21.0), at(18.0, 21.0), at(18.0, 8.0), at(13.0, 3.0), at(13.0, 8.0), at(18.0, 8.0)]));
            p.line_segment([at(12.0, 11.0), at(12.0, 18.0)], s);
            p.line_segment([at(8.5, 14.5), at(15.5, 14.5)], s);
        }
        Icon::NewFolder | Icon::Folder => {
            p.add(poly(&[at(3.0, 6.0), at(9.0, 6.0), at(11.0, 8.0), at(21.0, 8.0), at(21.0, 19.0), at(3.0, 19.0), at(3.0, 6.0)]));
            if matches!(icon, Icon::NewFolder) {
                p.line_segment([at(12.0, 10.5), at(12.0, 16.5)], s);
                p.line_segment([at(9.0, 13.5), at(15.0, 13.5)], s);
            }
        }
        Icon::Refresh => {
            let pts: Vec<Pos2> = (0..=20).map(|i| {
                let a = -0.4 + i as f32 / 20.0 * 5.0;
                c + vec2(a.cos(), a.sin()) * 7.0 * u
            }).collect();
            let end = *pts.last().unwrap();
            p.add(Shape::line(pts, s));
            p.line_segment([end, end + vec2(4.0 * u, 0.5 * u)], s);
            p.line_segment([end, end + vec2(0.5 * u, -4.0 * u)], s);
        }
        Icon::ChevronRight => {
            p.add(poly(&[at(9.0, 6.0), at(15.0, 12.0), at(9.0, 18.0)]));
        }
        Icon::Branch => {
            p.circle_stroke(at(7.0, 5.0), 2.4 * u, s);
            p.circle_stroke(at(7.0, 19.0), 2.4 * u, s);
            p.circle_stroke(at(17.0, 7.0), 2.4 * u, s);
            p.line_segment([at(7.0, 7.4), at(7.0, 16.6)], s);
            p.add(Shape::CubicBezier(egui::epaint::CubicBezierShape::from_points_stroke([at(17.0, 9.4), at(17.0, 14.0), at(8.0, 12.0), at(7.0, 16.0)], false, Color32::TRANSPARENT, s)));
        }
        Icon::Menu => {
            for y in [7.0, 12.0, 17.0] {
                p.circle_filled(at(12.0, y), 1.6 * u, color);
            }
        }
        Icon::Sparkle => {
            // A four-pointed star with a small one beside it.
            let star = |cx: f32, cy: f32, r: f32| {
                let k = r * 0.28;
                vec![at(cx, cy - r), at(cx + k, cy - k), at(cx + r, cy), at(cx + k, cy + k), at(cx, cy + r), at(cx - k, cy + k), at(cx - r, cy), at(cx - k, cy - k), at(cx, cy - r)]
            };
            p.add(poly(&star(10.0, 13.0, 8.0)));
            p.add(poly(&star(18.5, 5.5, 3.5)));
        }
        Icon::Claude => {
            // Eight tapered rays of alternating length.
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0 + 0.2;
                let d = vec2(a.cos(), a.sin());
                let n = vec2(-d.y, d.x);
                let len = if i % 2 == 0 { 10.5 } else { 7.5 } * u;
                let w = 1.5 * u;
                p.add(Shape::convex_polygon(vec![c + n * w + d * 1.5 * u, c + d * len, c - n * w + d * 1.5 * u], color, Stroke::NONE));
            }
            p.circle_filled(c, 2.2 * u, color);
        }
        Icon::ChevronDown => {
            p.add(poly(&[at(6.0, 9.0), at(12.0, 15.0), at(18.0, 9.0)]));
        }
        Icon::SplitRight | Icon::SplitDown => {
            let frame = Rect::from_min_max(at(3.5, 4.5), at(20.5, 19.5));
            p.rect_stroke(frame, 2.5 * u, s, egui::StrokeKind::Middle);
            if matches!(icon, Icon::SplitRight) {
                p.line_segment([at(12.0, 4.5), at(12.0, 19.5)], s);
            } else {
                p.line_segment([at(3.5, 12.0), at(20.5, 12.0)], s);
            }
        }
        Icon::Blocks => {
            // Extensions: three blocks and a fourth lifted off the corner.
            for (x, y) in [(3.5, 11.5), (3.5, 3.5), (11.5, 11.5)] {
                p.rect_stroke(Rect::from_min_size(at(x, y), vec2(8.0 * u, 8.0 * u)), 1.5 * u, s, egui::StrokeKind::Middle);
            }
            p.rect_stroke(Rect::from_min_size(at(13.5, 1.5), vec2(8.0 * u, 8.0 * u)), 1.5 * u, s, egui::StrokeKind::Middle);
        }
        Icon::Broadcast => {
            p.circle_filled(c, 2.0 * u, color);
            for (rad, sweep) in [(5.5_f32, 0.75_f32), (9.5, 0.7)] {
                for side in [0.0_f32, std::f32::consts::PI] {
                    let pts: Vec<Pos2> = (0..=10)
                        .map(|k| {
                            let a = side - sweep + 2.0 * sweep * k as f32 / 10.0;
                            c + vec2(a.cos(), a.sin()) * rad * u
                        })
                        .collect();
                    p.add(poly(&pts));
                }
            }
        }
        Icon::Terminal => {
            p.rect_stroke(Rect::from_min_max(at(2.5, 4.0), at(21.5, 20.0)), 3.0 * u, s, egui::StrokeKind::Middle);
            p.add(poly(&[at(7.0, 9.0), at(10.5, 12.0), at(7.0, 15.0)]));
            p.line_segment([at(12.5, 15.5), at(17.0, 15.5)], s);
        }
        Icon::Plus => {
            p.line_segment([at(12.0, 5.0), at(12.0, 19.0)], s);
            p.line_segment([at(5.0, 12.0), at(19.0, 12.0)], s);
        }
        Icon::Close => {
            p.line_segment([at(6.0, 6.0), at(18.0, 18.0)], s);
            p.line_segment([at(18.0, 6.0), at(6.0, 18.0)], s);
        }
        Icon::Bug => {
            // A beetle: round body, head, six legs.
            p.add(Shape::ellipse_stroke(at(12.0, 14.0), vec2(5.0 * u, 6.5 * u), s));
            p.circle_stroke(at(12.0, 5.8), 2.3 * u, s);
            p.line_segment([at(12.0, 9.0), at(12.0, 20.0)], s);
            for (y, dy) in [(11.0, -2.0), (14.5, 0.0), (18.0, 2.0)] {
                p.line_segment([at(7.0, y), at(3.5, y + dy)], s);
                p.line_segment([at(17.0, y), at(20.5, y + dy)], s);
            }
        }
        Icon::Play => {
            p.add(Shape::convex_polygon(vec![at(7.0, 4.5), at(19.5, 12.0), at(7.0, 19.5)], color, Stroke::NONE));
        }
        Icon::Pause => {
            p.rect_filled(Rect::from_min_max(at(6.5, 5.0), at(10.0, 19.0)), 1.0 * u, color);
            p.rect_filled(Rect::from_min_max(at(14.0, 5.0), at(17.5, 19.0)), 1.0 * u, color);
        }
        Icon::Stop => {
            p.rect_filled(Rect::from_min_max(at(5.5, 5.5), at(18.5, 18.5)), 2.0 * u, color);
        }
        Icon::StepOver => {
            // An arc jumping over a dot.
            let pts: Vec<Pos2> = (0..=16).map(|i| {
                let a = std::f32::consts::PI * (1.0 + i as f32 / 16.0);
                at(12.0, 12.0) + vec2(a.cos(), a.sin()) * 7.0 * u
            }).collect();
            let end = *pts.last().unwrap();
            p.add(Shape::line(pts, s));
            p.add(poly(&[end + vec2(-3.5 * u, -0.5 * u), end, end + vec2(0.5 * u, -3.5 * u)]));
            p.circle_filled(at(12.0, 18.5), 2.0 * u, color);
        }
        Icon::StepInto | Icon::StepOut => {
            let (from, to) = if matches!(icon, Icon::StepInto) { (3.5, 13.0) } else { (13.0, 3.5) };
            p.line_segment([at(12.0, from), at(12.0, to)], s);
            let k = if to > from { -1.0 } else { 1.0 };
            p.add(poly(&[at(8.0, to + 4.0 * k), at(12.0, to), at(16.0, to + 4.0 * k)]));
            p.circle_filled(at(12.0, 18.5), 2.0 * u, color);
        }
        Icon::Phone => {
            p.rect_stroke(Rect::from_min_max(at(6.5, 2.5), at(17.5, 21.5)), 2.5 * u, s, egui::StrokeKind::Middle);
            p.line_segment([at(10.5, 18.5), at(13.5, 18.5)], s);
        }
        Icon::Back => {
            p.add(Shape::convex_polygon(vec![at(7.0, 12.0), at(17.0, 6.0), at(17.0, 18.0)], Color32::TRANSPARENT, s));
        }
        Icon::Home => {
            p.circle_stroke(c, 6.5 * u, s);
        }
        Icon::Recents => {
            p.rect_stroke(Rect::from_min_max(at(6.0, 6.0), at(18.0, 18.0)), 1.5 * u, s, egui::StrokeKind::Middle);
        }
        Icon::Moon => {
            // Light / dark: a circle with its left half filled.
            p.circle_stroke(c, 7.5 * u, s);
            let half: Vec<Pos2> = (0..=24).map(|i| {
                let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 24.0;
                c + vec2(a.cos(), a.sin()) * 7.5 * u
            }).collect();
            p.add(Shape::convex_polygon(half, color, Stroke::NONE));
        }
        Icon::Camera => {
            p.add(poly(&[at(3.0, 8.0), at(8.0, 8.0), at(9.5, 5.5), at(14.5, 5.5), at(16.0, 8.0), at(21.0, 8.0), at(21.0, 19.0), at(3.0, 19.0), at(3.0, 8.0)]));
            p.circle_stroke(at(12.0, 13.0), 3.5 * u, s);
        }
        Icon::Clear => {
            // A broom-ish eraser: slanted block with a base line.
            p.add(poly(&[at(9.0, 18.0), at(4.5, 13.5), at(13.5, 4.5), at(20.0, 11.0), at(13.0, 18.0), at(9.0, 18.0)]));
            p.line_segment([at(9.0, 9.0), at(15.5, 15.5)], s);
            p.line_segment([at(13.0, 20.5), at(21.0, 20.5)], s);
        }
    }
}

/// A frameless icon button with hover background and optional "selected" indicator.
pub fn button(ui: &mut Ui, icon: Icon, size: f32, selected: bool, tip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let vis = ui.visuals();
    let mut color = if selected || resp.hovered() { vis.strong_text_color() } else { vis.text_color().gamma_multiply(0.6) };
    if resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, vis.widgets.hovered.weak_bg_fill);
    }
    if selected {
        color = vis.strong_text_color();
    }
    let pad = size * 0.2;
    paint(ui.painter(), rect.shrink(pad), icon, color);
    resp.on_hover_text(tip)
}

pub fn small(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    button(ui, icon, 22.0, false, tip)
}

#[allow(dead_code)]
pub fn stroke_color(ui: &Ui) -> Color32 {
    ui.visuals().text_color()
}

#[allow(dead_code)]
pub fn _unused(_: egui::Context) {}
