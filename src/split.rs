//! Editor groups: the open tabs split into panes side by side or stacked.
//!
//! The layout is a binary tree. Each leaf is a group with its own tabs, and each
//! inner node splits its rectangle in a row (side by side) or a column (stacked).
//! Tabs refer to documents by their index in `App::docs`, so one document can be
//! shown in several groups at once and every view edits the same text.

use eframe::egui::{pos2, Rect};

pub type GroupId = u64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    /// Children side by side, `a` on the left.
    Row,
    /// Children stacked, `a` on top.
    Column,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    fn dir(self) -> Dir {
        match self {
            Edge::Left | Edge::Right => Dir::Row,
            Edge::Top | Edge::Bottom => Dir::Column,
        }
    }
    /// Whether the new pane goes first (left / top).
    fn first(self) -> bool {
        matches!(self, Edge::Left | Edge::Top)
    }
}

#[derive(Debug, Clone)]
pub struct Group {
    pub id: GroupId,
    /// Document indices in tab order.
    pub tabs: Vec<usize>,
    pub active: Option<usize>,
    /// Line and column of the cursor in this group's view of its active document.
    pub cursor: (usize, usize),
}

#[derive(Debug, Clone)]
pub enum Node {
    Leaf(GroupId),
    Split { dir: Dir, ratio: f32, a: Box<Node>, b: Box<Node> },
}

/// A draggable divider between two panes.
#[derive(Debug, Clone)]
pub struct Splitter {
    /// Path to the split node: `false` goes to `a`, `true` to `b`.
    pub path: Vec<bool>,
    pub dir: Dir,
    /// The divider's own hit area.
    pub rect: Rect,
    /// The rectangle the split divides, for turning a pointer position into a ratio.
    pub span: Rect,
}

#[derive(Debug, Clone)]
pub struct Layout {
    pub root: Node,
    pub groups: Vec<Group>,
    pub focused: GroupId,
    next_id: GroupId,
}

impl Default for Layout {
    fn default() -> Self {
        Self::new()
    }
}

impl Layout {
    pub fn new() -> Self {
        Self { root: Node::Leaf(1), groups: vec![Group::new(1)], focused: 1, next_id: 2 }
    }

    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    pub fn group_mut(&mut self, id: GroupId) -> Option<&mut Group> {
        self.groups.iter_mut().find(|g| g.id == id)
    }

    pub fn focused(&self) -> &Group {
        self.group(self.focused).expect("focused group exists")
    }

    pub fn focused_mut(&mut self) -> &mut Group {
        let id = self.focused;
        self.group_mut(id).expect("focused group exists")
    }

    /// Groups in reading order (left to right, top to bottom).
    pub fn order(&self) -> Vec<GroupId> {
        fn walk(n: &Node, out: &mut Vec<GroupId>) {
            match n {
                Node::Leaf(id) => out.push(*id),
                Node::Split { a, b, .. } => {
                    walk(a, out);
                    walk(b, out);
                }
            }
        }
        let mut out = vec![];
        walk(&self.root, &mut out);
        out
    }

    /// How many groups show this document.
    pub fn views_of(&self, doc: usize) -> usize {
        self.groups.iter().filter(|g| g.tabs.contains(&doc)).count()
    }

    /// Show `doc` in a group and make it that group's active tab. A new tab goes
    /// right after the group's current tab.
    pub fn show(&mut self, gid: GroupId, doc: usize) {
        let Some(g) = self.group_mut(gid) else { return };
        if !g.tabs.contains(&doc) {
            let at = g.active.and_then(|a| g.tabs.iter().position(|t| *t == a)).map(|p| p + 1).unwrap_or(g.tabs.len());
            g.tabs.insert(at, doc);
        }
        g.active = Some(doc);
    }

    /// Take a tab out of a group. Returns true if the group is now empty.
    pub fn remove_tab(&mut self, gid: GroupId, doc: usize) -> bool {
        let Some(g) = self.group_mut(gid) else { return false };
        if let Some(p) = g.tabs.iter().position(|t| *t == doc) {
            g.tabs.remove(p);
            if g.active == Some(doc) {
                g.active = g.tabs.get(p.min(g.tabs.len().saturating_sub(1))).copied();
            }
        }
        g.tabs.is_empty()
    }

    /// A document was removed from `App::docs`: drop its tabs and shift the
    /// indices above it. Empty groups are closed (one group always stays).
    pub fn doc_removed(&mut self, doc: usize) {
        let ids: Vec<GroupId> = self.groups.iter().map(|g| g.id).collect();
        for id in ids {
            self.remove_tab(id, doc);
        }
        for g in &mut self.groups {
            for t in g.tabs.iter_mut() {
                if *t > doc {
                    *t -= 1;
                }
            }
            if let Some(a) = &mut g.active {
                if *a > doc {
                    *a -= 1;
                }
            }
        }
        self.prune();
    }

    /// Close every empty group, as long as at least one group remains.
    pub fn prune(&mut self) {
        while self.groups.len() > 1 {
            let Some(id) = self.groups.iter().find(|g| g.tabs.is_empty()).map(|g| g.id) else { break };
            self.close_group(id);
        }
    }

    /// Split `target`, putting a new empty group on the given edge. Returns its id.
    pub fn split(&mut self, target: GroupId, edge: Edge) -> GroupId {
        let id = self.next_id;
        self.next_id += 1;
        self.groups.push(Group::new(id));
        fn replace(n: &mut Node, target: GroupId, new: GroupId, edge: Edge) -> bool {
            match n {
                Node::Leaf(t) if *t == target => {
                    let (old, fresh) = (Box::new(Node::Leaf(target)), Box::new(Node::Leaf(new)));
                    let (a, b) = if edge.first() { (fresh, old) } else { (old, fresh) };
                    *n = Node::Split { dir: edge.dir(), ratio: 0.5, a, b };
                    true
                }
                Node::Leaf(_) => false,
                Node::Split { a, b, .. } => replace(a, target, new, edge) || replace(b, target, new, edge),
            }
        }
        replace(&mut self.root, target, id, edge);
        id
    }

    /// Remove a group and give its space to its sibling. Its tabs are dropped
    /// (the documents stay open if another group shows them).
    pub fn close_group(&mut self, id: GroupId) {
        if self.groups.len() <= 1 || self.group(id).is_none() {
            return;
        }
        /// Returns the replacement for `n` if `n` is the split directly holding the leaf.
        fn remove(n: &mut Node, id: GroupId) -> bool {
            let Node::Split { a, b, .. } = n else { return false };
            let sibling = if matches!(**a, Node::Leaf(x) if x == id) {
                Some(std::mem::replace(&mut **b, Node::Leaf(0)))
            } else if matches!(**b, Node::Leaf(x) if x == id) {
                Some(std::mem::replace(&mut **a, Node::Leaf(0)))
            } else {
                None
            };
            match sibling {
                Some(s) => {
                    *n = s;
                    true
                }
                None => remove(a, id) || remove(b, id),
            }
        }
        let order = self.order();
        remove(&mut self.root, id);
        self.groups.retain(|g| g.id != id);
        if self.focused == id {
            // Focus the neighbour that came before it, or the first one.
            let p = order.iter().position(|g| *g == id).unwrap_or(0);
            let left = self.order();
            self.focused = left[p.saturating_sub(1).min(left.len() - 1)];
        }
    }

    /// Move a tab to another group (or to another spot in the same group) and focus it there.
    /// `index` is the position in the target's tab list; None puts it after the active tab.
    pub fn move_tab(&mut self, from: GroupId, doc: usize, to: GroupId, index: Option<usize>) {
        if from == to {
            if let (Some(g), Some(index)) = (self.group_mut(to), index) {
                if let Some(p) = g.tabs.iter().position(|t| *t == doc) {
                    g.tabs.remove(p);
                    let index = if index > p { index - 1 } else { index };
                    g.tabs.insert(index.min(g.tabs.len()), doc);
                }
                g.active = Some(doc);
            }
            self.focused = to;
            return;
        }
        self.remove_tab(from, doc);
        if let Some(g) = self.group_mut(to) {
            if let Some(p) = g.tabs.iter().position(|t| *t == doc) {
                g.tabs.remove(p);
            }
            match index {
                Some(i) => g.tabs.insert(i.min(g.tabs.len()), doc),
                None => {
                    let at = g.active.and_then(|a| g.tabs.iter().position(|t| *t == a)).map(|p| p + 1).unwrap_or(g.tabs.len());
                    g.tabs.insert(at, doc);
                }
            }
            g.active = Some(doc);
        }
        self.focused = to;
        self.prune();
    }

    /// Put every tab back into one group.
    pub fn join_all(&mut self) {
        let keep = self.focused;
        let mut tabs = self.focused().tabs.clone();
        let active = self.focused().active;
        for id in self.order() {
            if let Some(g) = self.group(id) {
                for t in &g.tabs {
                    if !tabs.contains(t) {
                        tabs.push(*t);
                    }
                }
            }
        }
        let mut g = Group::new(keep);
        g.tabs = tabs;
        g.active = active.or(g.tabs.first().copied());
        g.cursor = self.focused().cursor;
        self.groups = vec![g];
        self.root = Node::Leaf(keep);
    }

    /// The neighbouring group in reading order (wrapping around).
    pub fn neighbour(&self, id: GroupId, forward: bool) -> GroupId {
        let order = self.order();
        let n = order.len();
        let p = order.iter().position(|g| *g == id).unwrap_or(0);
        order[if forward { (p + 1) % n } else { (p + n - 1) % n }]
    }

    /// Divide `rect` among the groups, leaving `gap` between panes.
    pub fn rects(&self, rect: Rect, gap: f32) -> (Vec<(GroupId, Rect)>, Vec<Splitter>) {
        fn walk(n: &Node, r: Rect, gap: f32, path: &mut Vec<bool>, out: &mut Vec<(GroupId, Rect)>, splitters: &mut Vec<Splitter>) {
            match n {
                Node::Leaf(id) => out.push((*id, r)),
                Node::Split { dir, ratio, a, b } => {
                    let (ra, rb, div) = match dir {
                        Dir::Row => {
                            let x = r.left() + (r.width() - gap) * ratio;
                            (
                                Rect::from_min_max(r.min, pos2(x, r.bottom())),
                                Rect::from_min_max(pos2(x + gap, r.top()), r.max),
                                Rect::from_min_max(pos2(x, r.top()), pos2(x + gap, r.bottom())),
                            )
                        }
                        Dir::Column => {
                            let y = r.top() + (r.height() - gap) * ratio;
                            (
                                Rect::from_min_max(r.min, pos2(r.right(), y)),
                                Rect::from_min_max(pos2(r.left(), y + gap), r.max),
                                Rect::from_min_max(pos2(r.left(), y), pos2(r.right(), y + gap)),
                            )
                        }
                    };
                    splitters.push(Splitter { path: path.clone(), dir: *dir, rect: div, span: r });
                    path.push(false);
                    walk(a, ra, gap, path, out, splitters);
                    path.pop();
                    path.push(true);
                    walk(b, rb, gap, path, out, splitters);
                    path.pop();
                }
            }
        }
        let (mut out, mut splitters) = (vec![], vec![]);
        walk(&self.root, rect, gap, &mut vec![], &mut out, &mut splitters);
        (out, splitters)
    }

    pub fn set_ratio(&mut self, path: &[bool], value: f32) {
        let mut n = &mut self.root;
        for step in path {
            match n {
                Node::Split { a, b, .. } => n = if *step { b } else { a },
                Node::Leaf(_) => return,
            }
        }
        if let Node::Split { ratio, .. } = n {
            *ratio = value.clamp(0.12, 0.88);
        }
    }
}

impl Group {
    fn new(id: GroupId) -> Self {
        Self { id, tabs: vec![], active: None, cursor: (1, 1) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_tabs(tabs: &[usize]) -> Layout {
        let mut l = Layout::new();
        for t in tabs {
            l.show(1, *t);
        }
        l
    }

    #[test]
    fn show_inserts_after_active() {
        let mut l = with_tabs(&[0, 1]);
        l.show(1, 0);
        l.show(1, 2);
        assert_eq!(l.focused().tabs, vec![0, 2, 1]);
        assert_eq!(l.focused().active, Some(2));
    }

    #[test]
    fn split_right_and_down() {
        let mut l = with_tabs(&[0]);
        let r = l.split(1, Edge::Right);
        let d = l.split(r, Edge::Bottom);
        assert_eq!(l.order(), vec![1, r, d]);
        let (rects, splitters) = l.rects(Rect::from_min_max(pos2(0.0, 0.0), pos2(210.0, 110.0)), 10.0);
        assert_eq!(splitters.len(), 2);
        let get = |id| rects.iter().find(|(g, _)| *g == id).unwrap().1;
        assert_eq!(get(1), Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 110.0)));
        assert_eq!(get(r), Rect::from_min_max(pos2(110.0, 0.0), pos2(210.0, 50.0)));
        assert_eq!(get(d), Rect::from_min_max(pos2(110.0, 60.0), pos2(210.0, 110.0)));
    }

    #[test]
    fn split_left_puts_new_group_first() {
        let mut l = with_tabs(&[0]);
        let n = l.split(1, Edge::Left);
        assert_eq!(l.order(), vec![n, 1]);
        let t = l.split(1, Edge::Top);
        assert_eq!(l.order(), vec![n, t, 1]);
    }

    #[test]
    fn same_doc_in_two_groups() {
        let mut l = with_tabs(&[0, 1]);
        let r = l.split(1, Edge::Right);
        l.show(r, 1);
        assert_eq!(l.views_of(1), 2);
        assert_eq!(l.views_of(0), 1);
    }

    #[test]
    fn closing_last_tab_closes_group() {
        let mut l = with_tabs(&[0, 1]);
        let r = l.split(1, Edge::Right);
        l.move_tab(1, 1, r, None);
        assert_eq!(l.focused, r);
        assert_eq!(l.group(1).unwrap().tabs, vec![0]);
        // Removing doc 0 empties the first group, which closes; doc 1 shifts to 0.
        l.doc_removed(0);
        assert_eq!(l.groups.len(), 1);
        assert_eq!(l.order(), vec![r]);
        assert_eq!(l.focused().tabs, vec![0]);
        assert_eq!(l.focused().active, Some(0));
    }

    #[test]
    fn moving_only_tab_closes_source_group() {
        let mut l = with_tabs(&[0, 1]);
        let r = l.split(1, Edge::Right);
        l.move_tab(1, 1, r, None);
        l.move_tab(r, 1, 1, Some(0));
        assert_eq!(l.groups.len(), 1);
        assert_eq!(l.focused().tabs, vec![1, 0]);
        assert!(matches!(l.root, Node::Leaf(1)));
    }

    #[test]
    fn reorder_within_group() {
        let mut l = with_tabs(&[0, 1, 2]);
        // tabs are [0, 1, 2]; drag 0 to the end
        l.move_tab(1, 0, 1, Some(3));
        assert_eq!(l.focused().tabs, vec![1, 2, 0]);
        l.move_tab(1, 0, 1, Some(0));
        assert_eq!(l.focused().tabs, vec![0, 1, 2]);
    }

    #[test]
    fn moving_to_group_that_already_shows_doc() {
        let mut l = with_tabs(&[0, 1]);
        let r = l.split(1, Edge::Right);
        l.show(r, 0);
        l.show(r, 1);
        l.move_tab(1, 0, r, Some(2));
        assert_eq!(l.group(r).unwrap().tabs, vec![1, 0]);
        assert_eq!(l.group(1).unwrap().tabs, vec![1]);
    }

    #[test]
    fn close_group_in_middle_keeps_tree() {
        let mut l = with_tabs(&[0]);
        let r = l.split(1, Edge::Right);
        let d = l.split(r, Edge::Bottom);
        l.focused = r;
        l.close_group(r);
        assert_eq!(l.order(), vec![1, d]);
        assert_eq!(l.focused, 1);
        l.close_group(d);
        l.close_group(1); // last group stays
        assert_eq!(l.order(), vec![1]);
    }

    #[test]
    fn join_all_collects_tabs() {
        let mut l = with_tabs(&[0, 1]);
        let r = l.split(1, Edge::Right);
        l.show(r, 2);
        l.show(r, 0);
        l.focused = r;
        l.join_all();
        assert_eq!(l.groups.len(), 1);
        assert_eq!(l.focused().tabs, vec![2, 0, 1]);
        assert_eq!(l.focused().active, Some(0));
    }

    #[test]
    fn ratio_is_clamped_and_addressed_by_path() {
        let mut l = with_tabs(&[0]);
        let r = l.split(1, Edge::Right);
        l.split(r, Edge::Bottom);
        l.set_ratio(&[true], 0.99);
        l.set_ratio(&[], 0.3);
        let Node::Split { ratio, b, .. } = &l.root else { panic!() };
        assert_eq!(*ratio, 0.3);
        let Node::Split { ratio, .. } = &**b else { panic!() };
        assert_eq!(*ratio, 0.88);
    }

    #[test]
    fn neighbour_wraps() {
        let mut l = with_tabs(&[0]);
        let r = l.split(1, Edge::Right);
        assert_eq!(l.neighbour(1, true), r);
        assert_eq!(l.neighbour(r, true), 1);
        assert_eq!(l.neighbour(1, false), r);
    }
}
