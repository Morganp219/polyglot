//! The minimap: a tiny rendering of the whole file beside the editor, with the
//! visible region, git change marks and search hits. Click or drag to scroll.
//!
//! It keeps little state: per document the byte offset and the laid-out top of
//! each line (rebuilt when the text or layout changes), and the search hits for
//! the current query. Line tops come from the editor's own layout, so the box
//! stays exact when rows differ in height (fallback glyphs, word wrap).
//! Each frame it draws just the lines that fit in the strip, as one mesh.

use std::sync::Arc;

use eframe::egui::{self, Color32, Galley, Id, Mesh, Pos2, Rect, Sense, Shape, Ui, Vec2};

use crate::git::{Kind, LineMark};
use crate::highlight::DocHighlight;

/// Width of the minimap strip, in points.
pub const WIDTH: f32 = 92.0;
/// Height of one line of code in the minimap.
const LINE_H: f32 = 2.0;
/// Width of one character column in the minimap.
const CHAR_W: f32 = 0.8;
/// Stop collecting search hits after this many, to bound memory and time.
const MAX_HITS: usize = 20_000;

/// Per-document cache.
#[derive(Default)]
pub struct Cache {
    key: u64,
    line_starts: Vec<u32>,
    hits_key: u64,
    /// (line, first char column, length in chars)
    hits: Vec<(u32, u32, u32)>,
    galley_key: (usize, usize, u32),
    /// Top of each line in scroll-content coordinates, plus the bottom of the last.
    tops: Vec<f32>,
}

impl Cache {
    fn update_lines(&mut self, text: &str, key: u64) {
        if self.key == key && !self.line_starts.is_empty() {
            return;
        }
        self.key = key;
        self.line_starts.clear();
        self.line_starts.push(0);
        self.line_starts.extend(text.match_indices('\n').map(|(i, _)| i as u32 + 1));
        self.line_starts.shrink_to_fit();
    }

    fn line<'a>(&self, text: &'a str, ln: usize) -> &'a str {
        let a = self.line_starts.get(ln).copied().unwrap_or(u32::MAX) as usize;
        let b = self.line_starts.get(ln + 1).map(|&b| b as usize - 1).unwrap_or(text.len());
        text.get(a..b.max(a)).unwrap_or("")
    }

    /// Record where the editor laid out each line. `origin_y` is the galley's
    /// top in scroll-content coordinates.
    pub fn set_galley(&mut self, galley: &Arc<Galley>, origin_y: f32) {
        let key = (Arc::as_ptr(galley) as usize, galley.rows.len(), origin_y.to_bits());
        if key == self.galley_key && !self.tops.is_empty() {
            return;
        }
        self.galley_key = key;
        self.tops.clear();
        let mut at_line_start = true;
        for row in &galley.rows {
            if at_line_start {
                self.tops.push(origin_y + row.min_y());
            }
            at_line_start = row.ends_with_newline;
        }
        let bottom = galley.rows.last().map(|r| r.max_y()).unwrap_or(0.0);
        self.tops.push(origin_y + bottom);
        self.tops.shrink_to_fit();
    }

    /// Fractional line at content `y`.
    fn line_at(&self, y: f32) -> f32 {
        let t = &self.tops;
        if t.len() < 2 {
            return 0.0;
        }
        let i = t.partition_point(|&top| top <= y).clamp(1, t.len() - 1) - 1;
        let h = (t[i + 1] - t[i]).max(1e-3);
        (i as f32 + ((y - t[i]) / h).clamp(0.0, 1.0)).max(0.0)
    }

    /// Content `y` of a fractional line.
    fn y_of_line(&self, line: f32) -> f32 {
        let t = &self.tops;
        if t.len() < 2 {
            return 0.0;
        }
        let i = (line.max(0.0).floor() as usize).min(t.len() - 2);
        t[i] + (line - i as f32).clamp(0.0, 1.0) * (t[i + 1] - t[i])
    }

    /// Scroll geometry in lines, from the scroll area's offset and sizes.
    pub fn geometry(&self, offset: f32, view_h: f32, max_offset: f32) -> Option<Geometry> {
        if self.tops.len() < 2 {
            return None;
        }
        let first = self.line_at(offset);
        Some(Geometry {
            lines: self.tops.len() - 1,
            first,
            visible: self.line_at(offset + view_h) - first,
            max_first: self.line_at(max_offset.max(0.0)),
        })
    }

    /// Recompute hits for `query` when the text or the query changed.
    pub fn update_hits(&mut self, text: &str, version: u64, query: &str, case: bool) {
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (version, text.len(), self.galley_key.0, query, case).hash(&mut h);
            h.finish()
        };
        if key == self.hits_key {
            return;
        }
        self.hits_key = key;
        self.hits = find_hits(text, query, case);
    }

    /// Use hits that come from elsewhere (the Find in Files panel).
    pub fn set_hits(&mut self, hits: impl Iterator<Item = (usize, usize, usize)>) {
        self.hits_key = 0;
        self.hits.clear();
        self.hits.extend(hits.take(MAX_HITS).map(|(l, c, n)| (l as u32, c as u32, n as u32)));
    }
}

/// Every occurrence of `query` as (0-based line, char column, char length).
pub fn find_hits(text: &str, query: &str, case: bool) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    if query.is_empty() || query.contains('\n') {
        return out;
    }
    let needle = if case { query.to_string() } else { query.to_lowercase() };
    let qlen = needle.chars().count() as u32;
    for (ln, line) in text.split('\n').enumerate() {
        let lowered;
        let hay = if case {
            line
        } else {
            lowered = line.to_lowercase();
            lowered.as_str()
        };
        let mut from = 0;
        while let Some(i) = hay[from..].find(&needle) {
            let b = from + i;
            out.push((ln as u32, hay[..b].chars().count() as u32, qlen));
            if out.len() >= MAX_HITS {
                return out;
            }
            from = b + needle.len().max(1);
        }
    }
    out
}

/// Where the editor is scrolled, in lines.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub lines: usize,
    /// Fractional line at the top of the view.
    pub first: f32,
    /// Lines that fit in the view.
    pub visible: f32,
    /// `first` when scrolled all the way down.
    pub max_first: f32,
}

/// Placement of the minimap for a strip `strip_h` tall.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// How far the minimap's own content is scrolled, in points.
    pub scroll: f32,
    /// Top of the visible-region box, relative to the strip.
    pub slider_top: f32,
    pub slider_h: f32,
    /// Change of `slider_top` per line scrolled.
    k: f32,
    max_first: f32,
}

impl Geometry {
    pub fn place(&self, strip_h: f32) -> Placement {
        let total = self.lines.max(1) as f32 * LINE_H;
        let range = (total - strip_h).max(0.0);
        let frac = if self.max_first > 0.0 { (self.first / self.max_first).clamp(0.0, 1.0) } else { 0.0 };
        let scroll = frac * range;
        let slider_top = self.first * LINE_H - scroll;
        let slider_h = (self.visible * LINE_H).max(6.0).min(strip_h);
        let k = LINE_H - if self.max_first > 0.0 { range / self.max_first } else { 0.0 };
        Placement { scroll, slider_top, slider_h, k, max_first: self.max_first }
    }
}

impl Placement {
    /// The top line that puts the top of the box at `slider_top`.
    pub fn first_for(&self, slider_top: f32) -> f32 {
        if self.k <= f32::EPSILON {
            return 0.0;
        }
        (slider_top / self.k).clamp(0.0, self.max_first)
    }
}

/// Things drawn over the code.
pub struct Overlay<'a> {
    pub marks: &'a [Option<LineMark>],
    pub cursor_line: usize, // 1-based
    pub accent: Color32,
    pub fg: Color32,
    pub hit: Color32,
    pub tab_size: usize,
}

/// Handle clicks, drags and the wheel on the strip. Call before the editor's
/// scroll area is shown, with last frame's geometry; returns a new offset.
pub fn interact(ui: &Ui, rect: Rect, id: Id, cache: &Cache, offset: f32, view_h: f32, max_offset: f32) -> Option<f32> {
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let g = cache.geometry(offset, view_h, max_offset)?;
    let p = g.place(rect.height());
    let mut new_offset = None;
    let grab_id = id.with("grab");
    if let Some(pos) = resp.interact_pointer_pos() {
        let y = pos.y - rect.top();
        let pressed = resp.drag_started() || resp.clicked() || ui.data(|d| d.get_temp::<f32>(grab_id)).is_none();
        if pressed {
            // Grab the box where it was pressed, or center it on the click.
            let grab = if y >= p.slider_top && y <= p.slider_top + p.slider_h { y - p.slider_top } else { p.slider_h / 2.0 };
            ui.data_mut(|d| d.insert_temp(grab_id, grab));
        }
        let grab = ui.data(|d| d.get_temp::<f32>(grab_id)).unwrap_or(p.slider_h / 2.0);
        new_offset = Some(cache.y_of_line(p.first_for(y - grab)).clamp(0.0, max_offset.max(0.0)));
    }
    if !resp.is_pointer_button_down_on() {
        ui.data_mut(|d| d.remove::<f32>(grab_id));
    }
    if resp.hovered() {
        let dy = ui.input(|i| i.smooth_scroll_delta.y);
        if dy != 0.0 {
            new_offset = Some((new_offset.unwrap_or(offset) - dy).clamp(0.0, max_offset.max(0.0)));
        }
        if new_offset.is_none() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
        }
    }
    if new_offset.is_some() {
        ui.ctx().request_repaint();
    }
    new_offset
}

/// Draw the minimap into `rect`. Call after the editor is shown and
/// [`Cache::set_galley`] has recorded its layout.
#[allow(clippy::too_many_arguments)]
pub fn paint(ui: &Ui, rect: Rect, id: Id, cache: &mut Cache, text: &str, hl: &DocHighlight, offset: f32, view_h: f32, max_offset: f32, o: &Overlay) {
    // The galley changes on every edit, which also covers big files that aren't highlighted.
    let key = hl.version() ^ (text.len() as u64).rotate_left(32) ^ cache.galley_key.0 as u64;
    cache.update_lines(text, key);
    let Some(g) = cache.geometry(offset, view_h, max_offset) else { return };
    let painter = ui.painter_at(rect);
    let p = g.place(rect.height());
    let n = cache.line_starts.len();
    let first = (p.scroll / LINE_H).floor() as usize;
    let last = (first + (rect.height() / LINE_H).ceil() as usize + 1).min(n);
    let y_of = |ln: usize| rect.top() + ln as f32 * LINE_H - p.scroll;
    let code_left = rect.left() + 6.0;
    let max_cols = ((rect.width() - 10.0) / CHAR_W) as usize;
    let tab = o.tab_size.max(1);

    // Faint rail so the strip reads as its own surface
    painter.line_segment([rect.left_top(), rect.left_bottom()], egui::Stroke::new(1.0, o.fg.gamma_multiply(0.06)));

    // Current line
    if o.cursor_line >= 1 && o.cursor_line - 1 >= first && o.cursor_line - 1 < last {
        let y = y_of(o.cursor_line - 1);
        painter.rect_filled(Rect::from_min_max(Pos2::new(rect.left() + 1.0, y), Pos2::new(rect.right(), y + LINE_H)), 0.0, o.accent.gamma_multiply(0.35));
    }

    // Code as colored blocks, one rect per token
    let mut mesh = Mesh::default();
    let dim = |c: Color32| c.gamma_multiply(0.72);
    for ln in first..last {
        let line = cache.line(text, ln);
        let y = y_of(ln) + 0.25;
        let mut spans = hl.line_spans(ln);
        let (mut span_end, mut color) = match spans.next() {
            Some((len, c)) => (len, c),
            None => (usize::MAX, o.fg),
        };
        let mut col = 0usize;
        let mut run: Option<(usize, usize, Color32)> = None; // (start col, end col, color)
        let flush = |run: &mut Option<(usize, usize, Color32)>, mesh: &mut Mesh| {
            if let Some((a, b, c)) = run.take() {
                let r = Rect::from_min_size(Pos2::new(code_left + a as f32 * CHAR_W, y), Vec2::new((b - a) as f32 * CHAR_W, LINE_H - 0.5));
                mesh.add_colored_rect(r, dim(c));
            }
        };
        for (bi, ch) in line.char_indices() {
            while bi >= span_end {
                match spans.next() {
                    Some((len, c)) => {
                        span_end += len;
                        color = c;
                    }
                    None => {
                        span_end = usize::MAX;
                        color = o.fg;
                    }
                }
            }
            if col >= max_cols {
                break;
            }
            if ch == '\t' {
                flush(&mut run, &mut mesh);
                col = (col / tab + 1) * tab;
                continue;
            }
            if ch.is_whitespace() {
                flush(&mut run, &mut mesh);
                col += 1;
                continue;
            }
            match &mut run {
                Some((_, end, c)) if *c == color && *end == col => *end += 1,
                _ => {
                    flush(&mut run, &mut mesh);
                    run = Some((col, col + 1, color));
                }
            }
            col += 1;
        }
        flush(&mut run, &mut mesh);
    }
    painter.add(Shape::mesh(mesh));

    // Search hits: a box over the match and a tick on the right edge
    let lo = cache.hits.partition_point(|h| (h.0 as usize) < first);
    for &(ln, c, len) in cache.hits[lo..].iter().take_while(|h| (h.0 as usize) < last) {
        let y = y_of(ln as usize);
        let x = code_left + c as f32 * CHAR_W;
        let w = (len as f32 * CHAR_W).max(2.0);
        painter.rect_filled(Rect::from_min_size(Pos2::new(x - 0.5, y - 0.5), Vec2::new(w + 1.0, LINE_H + 1.0)), 0.5, o.hit);
        painter.rect_filled(Rect::from_min_size(Pos2::new(rect.right() - 4.0, y - 0.5), Vec2::new(3.0, LINE_H + 1.0)), 1.0, o.hit);
    }

    // Git change marks on the left edge
    for ln in first..last.min(o.marks.len()) {
        let Some(m) = o.marks[ln] else { continue };
        let y = y_of(ln);
        let (kind, r) = match m {
            LineMark::Added => (Kind::Added, Rect::from_min_size(Pos2::new(rect.left() + 1.5, y), Vec2::new(2.5, LINE_H))),
            LineMark::Modified => (Kind::Modified, Rect::from_min_size(Pos2::new(rect.left() + 1.5, y), Vec2::new(2.5, LINE_H))),
            LineMark::DeletedAbove => (Kind::Deleted, Rect::from_min_size(Pos2::new(rect.left() + 1.0, y - 1.0), Vec2::new(4.0, 2.0))),
        };
        painter.rect_filled(r, 0.5, crate::app::kind_color(kind));
    }

    // The visible region
    let active = ui.ctx().is_being_dragged(id) || ui.ctx().dragged_id() == Some(id);
    let hovered = ui.rect_contains_pointer(rect);
    let fill = o.accent.gamma_multiply(if active { 0.26 } else if hovered { 0.18 } else { 0.11 });
    let slider = Rect::from_min_size(Pos2::new(rect.left() + 1.0, rect.top() + p.slider_top), Vec2::new(rect.width() - 2.0, p.slider_h));
    painter.rect_filled(slider, 3.0, fill);
    painter.rect_stroke(slider, 3.0, egui::Stroke::new(1.0, o.accent.gamma_multiply(if hovered || active { 0.55 } else { 0.3 })), egui::StrokeKind::Inside);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(first: f32) -> Geometry {
        // 1000 lines, 20 visible
        Geometry { lines: 1000, first, visible: 20.0, max_first: 980.0 }
    }

    #[test]
    fn box_tracks_the_view_at_both_ends() {
        let strip = 600.0;
        let top = g(0.0).place(strip);
        assert_eq!(top.scroll, 0.0);
        assert_eq!(top.slider_top, 0.0);
        assert!((top.slider_h - 40.0).abs() < 1e-3); // 20 lines * 2px
        let bottom = g(980.0).place(strip);
        assert!((bottom.slider_top + bottom.slider_h - strip).abs() < 1e-2);
        assert!((bottom.scroll - (2000.0 - strip)).abs() < 1e-2);
    }

    #[test]
    fn dragging_inverts_placement() {
        let strip = 600.0;
        for first in [0.0, 6.15, 250.0, 980.0] {
            let p = g(first).place(strip);
            assert!((p.first_for(p.slider_top) - first).abs() < 0.01, "first {first}");
        }
    }

    #[test]
    fn short_files_do_not_scroll_the_minimap() {
        let geo = Geometry { lines: 50, first: 15.0, visible: 20.0, max_first: 30.0 };
        let p = geo.place(600.0);
        assert_eq!(p.scroll, 0.0);
        assert!((p.slider_top - 30.0).abs() < 1e-3);
        assert!((p.first_for(p.slider_top) - 15.0).abs() < 0.01);
        let tiny = Geometry { lines: 5, first: 0.0, visible: 5.0, max_first: 0.0 };
        assert_eq!(tiny.place(600.0).first_for(50.0), 0.0);
    }

    #[test]
    fn uneven_rows_map_both_ways() {
        let c = Cache { tops: vec![2.0, 20.0, 44.0, 62.0], ..Default::default() };
        assert_eq!(c.line_at(0.0), 0.0);
        assert!((c.line_at(32.0) - 1.5).abs() < 1e-4); // halfway through the tall line
        assert!((c.y_of_line(1.5) - 32.0).abs() < 1e-4);
        assert_eq!(c.line_at(1_000.0), 3.0);
        let geo = c.geometry(20.0, 24.0, 30.0).unwrap();
        assert_eq!((geo.lines, geo.first, geo.visible), (3, 1.0, 1.0));
    }

    #[test]
    fn finds_hits_with_columns() {
        let t = "let a = foo;\nFOO(foo)\n";
        assert_eq!(find_hits(t, "foo", true), vec![(0, 8, 3), (1, 4, 3)]);
        assert_eq!(find_hits(t, "foo", false), vec![(0, 8, 3), (1, 0, 3), (1, 4, 3)]);
        assert!(find_hits(t, "", false).is_empty());
        assert_eq!(find_hits("éé x", "x", true), vec![(0, 3, 1)]);
    }

    #[test]
    fn line_lookup() {
        let mut c = Cache::default();
        let t = "one\ntwo\n\nfour";
        c.update_lines(t, 1);
        assert_eq!((c.line(t, 0), c.line(t, 1), c.line(t, 2), c.line(t, 3), c.line(t, 4)), ("one", "two", "", "four", ""));
    }
}
