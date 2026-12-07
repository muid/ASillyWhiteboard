//! The whiteboard document: strokes, their geometry and the undo history.
//!
//! Everything here is pure data — no rendering, no files — so the desktop
//! shell, the web build and the tests share it unchanged.

use serde::{Deserialize, Serialize};

/// A point on the canvas, in canvas coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    /// The squared distance to the segment `a`–`b`.
    fn dist_segment_sq(&self, a: Point, b: Point) -> f32 {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq == 0.0 {
            0.0
        } else {
            (((self.x - a.x) * dx + (self.y - a.y) * dy) / len_sq).clamp(0.0, 1.0)
        };
        let (cx, cy) = (a.x + t * dx, a.y + t * dy);
        (self.x - cx) * (self.x - cx) + (self.y - cy) * (self.y - cy)
    }
}

/// How a stroke's points shape it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StrokeKind {
    /// A freehand path.
    #[default]
    Pen,
    /// Two endpoints.
    Line,
    /// Four corners, closed back to the first.
    Rect,
    /// Sampled around its bounding box, closed.
    Ellipse,
    /// A text frame: the outline is its box, `text` is its contents.
    Text,
    /// A pasted image: the outline is its box, `image_png` its pixels.
    Image,
    /// A connector: a line from one object's edge to another's, with an
    /// arrowhead at the end. Its endpoints are re-derived from the linked
    /// objects' bounds every frame.
    Arrow,
    /// A todo list: its items live in the database's `items` table,
    /// grouped under the tag stored in [`Stroke::tag`].
    Todo,
    /// A bullet list — like a todo list, but its rows are plain
    /// bullets instead of checkboxes.
    Items,
    /// A single-item card: the item's name, its description note and
    /// a list of notes — created by dragging an item onto the canvas.
    Item,
    /// A journal: day separators and entries from the `notes` table,
    /// linked by `idfk` to this stroke's id.
    Journal,
    /// A mind-map node: a rounded-rect text label. `tag` links it to
    /// its parent node's stroke id — a root node has none.
    MindMap,
    /// A live clock: local time with seconds plus the date.
    Clock,
    /// A month calendar — pick a day, its todo items list below.
    Calendar,
    /// An upcoming list — items due from two days ago onward.
    Upcoming,
    /// A stopwatch — a Start button and an elapsed-time readout.
    Timer,
    /// A countdown — a settable duration that ticks down to zero.
    Countdown,
    /// A pomodoro — alternating work/break countdowns.
    Pomodoro,
}

/// Stroke ids are UUID v4 strings. Boards saved before them used integers;
/// [`id_from_any`] upgrades those on load.
fn id_from_any<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        S(String),
        N(u64),
    }
    Ok(match Id::deserialize(d)? {
        Id::S(s) => s,
        Id::N(n) => n.to_string(),
    })
}

/// One end of an arrow's attachment: an object id and an anchor on its
/// bounding box. The anchor is normalized to the box's half-extents — one
/// of |x|,|y| is 1 (that edge), the other in \[-1,1\] along it (0 is the
/// edge midpoint).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Link {
    pub id: String,
    pub anchor: Point,
}

/// The anchor points an arrow can attach to: the box's four edge
/// midpoints and four corners, in normalized form (see [`Link::anchor`]).
const ANCHORS: [Point; 8] = [
    Point { x: 0.0, y: -1.0 },
    Point { x: 1.0, y: -1.0 },
    Point { x: 1.0, y: 0.0 },
    Point { x: 1.0, y: 1.0 },
    Point { x: 0.0, y: 1.0 },
    Point { x: -1.0, y: 1.0 },
    Point { x: -1.0, y: 0.0 },
    Point { x: -1.0, y: -1.0 },
];

/// The anchor point `p` snaps to: the nearest of the box's eight anchors
/// (see [`ANCHORS`]).
pub fn anchor_for(p: Point, min: Point, max: Point) -> Point {
    let mut best = ANCHORS[0];
    let mut best_d = f32::MAX;
    for a in ANCHORS {
        let q = anchor_point(a, min, max);
        let d = (q.x - p.x) * (q.x - p.x) + (q.y - p.y) * (q.y - p.y);
        if d < best_d {
            best_d = d;
            best = a;
        }
    }
    best
}

/// Where an [`Link::anchor`] lands on the box `(min, max)`.
pub fn anchor_point(anchor: Point, min: Point, max: Point) -> Point {
    Point {
        x: (min.x + max.x) / 2.0 + anchor.x * (max.x - min.x) / 2.0,
        y: (min.y + max.y) / 2.0 + anchor.y * (max.y - min.y) / 2.0,
    }
}

/// One drawn element on the board.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stroke {
    /// Assigned by [`Board::add`]: a UUID v4, unique within a board.
    #[serde(deserialize_with = "id_from_any")]
    pub id: String,
    /// The outline's vertices. A `Line` has two; `Rect` and `Ellipse` are
    /// closed, with the first point repeated at the end.
    pub points: Vec<Point>,
    /// RGB.
    pub color: [u8; 3],
    /// Stroke width in points.
    pub width: f32,
    pub kind: StrokeKind,
    /// A label drawn centred in the stroke's bounding box; empty means none.
    pub text: String,
    /// When the stroke was created, as an ISO 8601 timestamp. Set once by
    /// the shell, never edited; `None` on strokes from before timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_on: Option<String>,
    /// When the stroke was last changed (moved, resized, relabelled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_on: Option<String>,
    /// An image's pixels, PNG-encoded. Kept out of the board file — the
    /// backend writes each image to `<id>.png` next to it and reads them
    /// back on load.
    #[serde(default, skip)]
    pub image_png: Vec<u8>,
    /// For `StrokeKind::Arrow`: the object the arrow starts on and where
    /// on its box. `None` leaves the endpoint free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Link>,
    /// The object the arrow points at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Link>,
    /// For `StrokeKind::Todo`: the tag its items are filed under —
    /// `items.idtag` for every row belonging to this list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// For `StrokeKind::Item`: the `items.id` row the card shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iditem: Option<String>,
}

impl Stroke {
    /// Whether the stroke's outline passes within `radius` of `p` — the
    /// eraser's test.
    pub fn hit(&self, p: Point, radius: f32) -> bool {
        let r = radius + self.width / 2.0;
        let r_sq = r * r;
        self.points
            .windows(2)
            .any(|w| p.dist_segment_sq(w[0], w[1]) <= r_sq)
    }

    /// Whether the select tool's click lands on the stroke: near its
    /// outline, or inside it when the outline is closed.
    pub fn hit_select(&self, p: Point, radius: f32) -> bool {
        self.hit(p, radius) || self.contains(p)
    }

    /// Whether `p` is inside a closed outline (even-odd rule over the
    /// polygon). Open strokes have no inside and answer `false`.
    pub fn contains(&self, p: Point) -> bool {
        match self.kind {
            StrokeKind::Rect
            | StrokeKind::Ellipse
            | StrokeKind::Text
            | StrokeKind::Image
            | StrokeKind::Todo
            | StrokeKind::Items
            | StrokeKind::Item
            | StrokeKind::Journal
            | StrokeKind::MindMap
            | StrokeKind::Clock
            | StrokeKind::Calendar
            | StrokeKind::Upcoming
            | StrokeKind::Timer
            | StrokeKind::Countdown
            | StrokeKind::Pomodoro => {}
            StrokeKind::Pen | StrokeKind::Line | StrokeKind::Arrow => return false,
        }
        let mut inside = false;
        for w in self.points.windows(2) {
            let (a, b) = (w[0], w[1]);
            if (a.y > p.y) != (b.y > p.y) {
                let x = a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y);
                if p.x < x {
                    inside = !inside;
                }
            }
        }
        inside
    }

    /// The stroke's bounding box as `(min, max)` corners; `None` when it
    /// has no points.
    pub fn bounds(&self) -> Option<(Point, Point)> {
        let mut it = self.points.iter();
        let first = *it.next()?;
        let (mut min, mut max) = (first, first);
        for p in it {
            min.x = min.x.min(p.x);
            min.y = min.y.min(p.y);
            max.x = max.x.max(p.x);
            max.y = max.y.max(p.y);
        }
        Some((min, max))
    }

    /// Moves every point by `(dx, dy)`.
    pub fn translate(&mut self, dx: f32, dy: f32) {
        for p in &mut self.points {
            p.x += dx;
            p.y += dy;
        }
    }

    /// Scales every point around `anchor`: `p' = anchor + (p - anchor) * f`.
    /// A negative factor flips the shape across that axis.
    pub fn scale(&mut self, anchor: Point, fx: f32, fy: f32) {
        for p in &mut self.points {
            p.x = anchor.x + (p.x - anchor.x) * fx;
            p.y = anchor.y + (p.y - anchor.y) * fy;
        }
    }
}

/// The points of the `kind` shape dragged out from `a` to `b`. Pen strokes
/// collect their own points; this is the preview and final geometry for
/// line, rectangle and ellipse.
pub fn shape_points(kind: StrokeKind, a: Point, b: Point) -> Vec<Point> {
    match kind {
        StrokeKind::Pen | StrokeKind::Line | StrokeKind::Arrow => vec![a, b],
        StrokeKind::Rect
        | StrokeKind::Text
        | StrokeKind::Image
        | StrokeKind::Todo
        | StrokeKind::Items
        | StrokeKind::Item
        | StrokeKind::Journal
        | StrokeKind::MindMap
        | StrokeKind::Clock
        | StrokeKind::Calendar
        | StrokeKind::Upcoming
        | StrokeKind::Timer
        | StrokeKind::Countdown
        | StrokeKind::Pomodoro => {
            vec![a, Point { x: b.x, y: a.y }, b, Point { x: a.x, y: b.y }, a]
        }
        StrokeKind::Ellipse => {
            let (cx, cy) = ((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
            let (rx, ry) = ((b.x - a.x).abs() / 2.0, (b.y - a.y).abs() / 2.0);
            let mut points: Vec<Point> = (0..48)
                .map(|i| {
                    let t = std::f32::consts::TAU * i as f32 / 48.0;
                    Point {
                        x: cx + rx * t.cos(),
                        y: cy + ry * t.sin(),
                    }
                })
                .collect();
            // Close with the sampled start point: cos(TAU) is a hair off
            // cos(0), and the outline should end where it began.
            if let Some(&first) = points.first() {
                points.push(first);
            }
            points
        }
    }
}

/// A reversible change to a board.
#[derive(Clone, Debug, PartialEq)]
enum Edit {
    /// The stroke was added; undo removes it.
    Add(Stroke),
    /// The strokes were removed; undo re-adds them.
    Removed(Vec<Stroke>),
    /// `after` took `before`'s place (same id): a move, resize or restyle.
    /// Undo puts `before` back.
    Replaced { before: Stroke, after: Box<Stroke> },
}

/// The document: the strokes on the canvas plus undo history. History isn't
/// saved with the board.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Board {
    /// A stable whiteboard identity — the row it saves to in a database.
    /// Old board files without it get a fresh one on load.
    #[serde(default = "new_board_id")]
    pub id: String,
    /// Its display name — usually the file it was first saved as.
    #[serde(default)]
    pub name: String,
    pub strokes: Vec<Stroke>,
    /// The canvas zoom the board was last saved at — 1.0 is 100 %. Boards
    /// from before zoom existed get the default.
    pub zoom: f32,
    #[serde(skip)]
    undone: Vec<Edit>,
    #[serde(skip)]
    redone: Vec<Edit>,
    /// How many content changes the board has seen — the UI's
    /// "pending changes" flag compares it against the revision it
    /// last saved. Not persisted.
    #[serde(skip)]
    revision: u64,
}

/// A fresh UUID v4 string — object, whiteboard and tag ids share it.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A fresh whiteboard id — also serde's default for older board files.
fn new_board_id() -> String {
    new_id()
}

impl Default for Board {
    /// An empty board at 100 % zoom with a fresh id.
    fn default() -> Self {
        Self {
            id: new_board_id(),
            name: String::new(),
            strokes: Vec::new(),
            zoom: 1.0,
            undone: Vec::new(),
            redone: Vec::new(),
            revision: 0,
        }
    }
}

impl Board {
    /// The content revision — bumps on every change, so comparing it to
    /// the revision at the last save tells whether edits are pending.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Adds a stroke (assigning and returning a fresh UUID v4 id) and
    /// clears the redo history.
    pub fn add(&mut self, mut stroke: Stroke) -> String {
        stroke.id = uuid::Uuid::new_v4().to_string();
        let id = stroke.id.clone();
        self.strokes.push(stroke.clone());
        self.undone.push(Edit::Add(stroke));
        self.redone.clear();
        self.revision += 1;
        id
    }

    /// Removes every stroke whose outline passes within `radius` of `p` —
    /// the eraser's drag. Returns how many were erased.
    pub fn erase_at(&mut self, p: Point, radius: f32) -> usize {
        let mut removed = Vec::new();
        self.strokes.retain(|s| {
            if s.hit(p, radius) {
                removed.push(s.clone());
                false
            } else {
                true
            }
        });
        if removed.is_empty() {
            return 0;
        }
        let n = removed.len();
        self.undone.push(Edit::Removed(removed));
        self.redone.clear();
        self.revision += 1;
        n
    }

    /// A stroke by id — the selection's handle on what it edits.
    pub fn get(&self, id: &str) -> Option<&Stroke> {
        self.strokes.iter().find(|s| s.id == id)
    }

    /// The id of the topmost stroke the select tool would pick at `p`, if
    /// any. Later strokes draw over earlier ones, so the last match wins.
    pub fn hit_at(&self, p: Point, radius: f32) -> Option<String> {
        self.strokes
            .iter()
            .rev()
            .find(|s| s.hit_select(p, radius))
            .map(|s| s.id.clone())
    }

    /// Replaces the stroke sharing `stroke`'s id — a move, resize or
    /// restyle committed at the end of a drag. Undoable. Does nothing when
    /// no stroke has the id or nothing changed.
    pub fn replace(&mut self, stroke: Stroke) {
        if let Some(slot) = self.strokes.iter_mut().find(|s| s.id == stroke.id) {
            if *slot != stroke {
                let before = std::mem::replace(slot, stroke.clone());
                self.undone.push(Edit::Replaced {
                    before,
                    after: Box::new(stroke),
                });
                self.redone.clear();
                self.revision += 1;
            }
        }
    }

    /// Removes the stroke with `id`, undoably. False when there is none.
    pub fn remove(&mut self, id: &str) -> bool {
        if let Some(pos) = self.strokes.iter().position(|s| s.id == id) {
            let removed = self.strokes.remove(pos);
            self.undone.push(Edit::Removed(vec![removed]));
            self.redone.clear();
            self.revision += 1;
            true
        } else {
            false
        }
    }

    /// Removes every stroke (undoable).
    pub fn clear(&mut self) {
        let all = std::mem::take(&mut self.strokes);
        if !all.is_empty() {
            self.undone.push(Edit::Removed(all));
            self.redone.clear();
            self.revision += 1;
        }
    }

    /// Whether there is an edit to undo.
    /// Re-derives every arrow's endpoints from its linked objects' current
    /// bounds. `previews` substitutes in-flight drag results for the
    /// strokes being moved, so arrows track the pointer. Derived data — not
    /// recorded in undo history.
    pub fn fix_links(&mut self, previews: &[&Stroke]) {
        let mut bounds: std::collections::HashMap<String, (Point, Point)> =
            std::collections::HashMap::new();
        for s in &self.strokes {
            if let Some(b) = s.bounds() {
                bounds.insert(s.id.clone(), b);
            }
        }
        for s in previews {
            if let Some(b) = s.bounds() {
                bounds.insert(s.id.clone(), b);
            }
        }
        let mut changed = false;
        for s in &mut self.strokes {
            if s.kind != StrokeKind::Arrow {
                continue;
            }
            let mut points = s.points.clone();
            if let Some(link) = &s.from {
                if let Some(&(min, max)) = bounds.get(&link.id) {
                    if let Some(p) = points.first_mut() {
                        *p = anchor_point(link.anchor, min, max);
                    }
                }
            }
            if let Some(link) = &s.to {
                if let Some(&(min, max)) = bounds.get(&link.id) {
                    if let Some(p) = points.last_mut() {
                        *p = anchor_point(link.anchor, min, max);
                    }
                }
            }
            if points != s.points {
                s.points = points;
                changed = true;
            }
        }
        if changed {
            self.revision += 1;
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undone.is_empty()
    }

    /// Whether there is an edit to redo.
    pub fn can_redo(&self) -> bool {
        !self.redone.is_empty()
    }

    /// Reverses the latest edit. False when there is nothing to undo.
    pub fn undo(&mut self) -> bool {
        let applied = match self.undone.pop() {
            Some(Edit::Add(s)) => {
                self.strokes.retain(|x| x.id != s.id);
                self.redone.push(Edit::Add(s));
                true
            }
            Some(Edit::Removed(ss)) => {
                self.strokes.extend(ss.iter().cloned());
                self.redone.push(Edit::Removed(ss));
                true
            }
            Some(Edit::Replaced { before, after }) => {
                if let Some(slot) = self.strokes.iter_mut().find(|s| s.id == before.id) {
                    *slot = before.clone();
                }
                self.redone.push(Edit::Replaced { before, after });
                true
            }
            None => false,
        };
        if applied {
            self.revision += 1;
        }
        applied
    }

    /// Re-applies the latest undone edit. False when there is nothing to redo.
    pub fn redo(&mut self) -> bool {
        let applied = match self.redone.pop() {
            Some(Edit::Add(s)) => {
                self.strokes.push(s.clone());
                self.undone.push(Edit::Add(s));
                true
            }
            Some(Edit::Removed(ss)) => {
                let ids: std::collections::BTreeSet<&String> = ss.iter().map(|s| &s.id).collect();
                self.strokes.retain(|s| !ids.contains(&s.id));
                self.undone.push(Edit::Removed(ss));
                true
            }
            Some(Edit::Replaced { before, after }) => {
                if let Some(slot) = self.strokes.iter_mut().find(|s| s.id == after.id) {
                    *slot = after.as_ref().clone();
                }
                self.undone.push(Edit::Replaced { before, after });
                true
            }
            None => false,
        };
        if applied {
            self.revision += 1;
        }
        applied
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn pen_stroke(points: &[(f32, f32)]) -> Stroke {
        Stroke {
            points: points.iter().map(|&(x, y)| Point { x, y }).collect(),
            ..Stroke::default()
        }
    }

    #[test]
    fn add_and_undo_a_stroke() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (10.0, 10.0)]));
        assert_eq!(board.strokes.len(), 1);
        assert!(board.can_undo());
        assert!(board.undo());
        assert!(board.strokes.is_empty());
        assert!(board.redo());
        assert_eq!(board.strokes.len(), 1);
    }

    #[test]
    fn a_new_edit_clears_the_redo_history() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (5.0, 5.0)]));
        board.undo();
        board.add(pen_stroke(&[(1.0, 1.0), (6.0, 6.0)]));
        assert!(!board.can_redo());
    }

    #[test]
    fn the_eraser_removes_only_strokes_it_touches() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (10.0, 0.0)]));
        board.add(pen_stroke(&[(0.0, 100.0), (10.0, 100.0)]));
        assert_eq!(board.erase_at(Point { x: 5.0, y: 2.0 }, 5.0), 1);
        assert_eq!(board.strokes.len(), 1);
        assert_eq!(board.strokes[0].points[1], Point { x: 10.0, y: 100.0 });
        // Far away: nothing erased.
        assert_eq!(board.erase_at(Point { x: 5.0, y: 50.0 }, 5.0), 0);
        // The erase is undoable.
        assert!(board.undo());
        assert_eq!(board.strokes.len(), 2);
    }

    #[test]
    fn clear_is_undoable() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (1.0, 1.0)]));
        board.clear();
        assert!(board.strokes.is_empty());
        assert!(board.undo());
        assert_eq!(board.strokes.len(), 1);
    }

    #[test]
    fn hit_at_picks_the_topmost_stroke_under_the_pointer() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (10.0, 0.0)]));
        board.add(pen_stroke(&[(0.0, 1.0), (10.0, 1.0)]));
        let p = Point { x: 5.0, y: 0.5 };
        assert_eq!(
            board.hit_at(p, 2.0),
            board.strokes.last().map(|s| s.id.clone())
        );
        assert_eq!(board.hit_at(Point { x: 5.0, y: 50.0 }, 2.0), None);
    }

    #[test]
    fn closed_shapes_select_on_their_inside() {
        let rect = Stroke {
            kind: StrokeKind::Rect,
            points: shape_points(
                StrokeKind::Rect,
                Point { x: 0.0, y: 0.0 },
                Point { x: 20.0, y: 10.0 },
            ),
            ..Stroke::default()
        };
        assert!(rect.hit_select(Point { x: 10.0, y: 5.0 }, 0.0));
        // A pen stroke with the same outline has no inside to click.
        let pen = Stroke {
            points: rect.points.clone(),
            ..Stroke::default()
        };
        assert!(!pen.hit_select(Point { x: 10.0, y: 5.0 }, 0.0));
    }

    #[test]
    fn moving_and_resizing_a_stroke_is_undoable() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (10.0, 10.0)]));
        let id = board.strokes[0].id.clone();

        let mut moved = board.get(&id).cloned().unwrap();
        moved.translate(5.0, -5.0);
        board.replace(moved);
        assert_eq!(board.strokes[0].points[0], Point { x: 5.0, y: -5.0 });

        let mut grown = board.strokes[0].clone();
        grown.scale(Point { x: 5.0, y: -5.0 }, 2.0, 2.0);
        board.replace(grown);
        assert_eq!(board.strokes[0].points[1], Point { x: 25.0, y: 15.0 });

        assert!(board.undo());
        assert_eq!(board.strokes[0].points[0], Point { x: 5.0, y: -5.0 });
        assert!(board.undo());
        assert_eq!(board.strokes[0].points[0], Point { x: 0.0, y: 0.0 });
        assert!(board.redo());
        assert_eq!(board.strokes[0].points[0], Point { x: 5.0, y: -5.0 });
    }

    #[test]
    fn replacing_with_an_identical_stroke_is_not_an_edit() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (1.0, 1.0)]));
        let same = board.strokes[0].clone();
        board.replace(same);
        // The one undoable edit is still the add: undo removes the stroke.
        assert!(board.undo());
        assert!(board.strokes.is_empty());
        assert!(!board.can_undo());
    }

    #[test]
    fn remove_by_id_is_undoable() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (1.0, 1.0)]));
        let id = board.strokes[0].id.clone();
        assert!(board.remove(&id));
        assert!(board.strokes.is_empty());
        assert!(!board.remove(&id));
        assert!(board.undo());
        assert_eq!(board.strokes.len(), 1);
    }

    #[test]
    fn rect_and_ellipse_outlines_are_closed() {
        let a = Point { x: 0.0, y: 0.0 };
        let b = Point { x: 20.0, y: 10.0 };
        let rect = shape_points(StrokeKind::Rect, a, b);
        assert_eq!(rect.first(), rect.last());
        assert_eq!(rect.len(), 5);
        let ellipse = shape_points(StrokeKind::Ellipse, a, b);
        assert_eq!(ellipse.first(), ellipse.last());
    }

    #[test]
    fn a_stroke_label_survives_a_serde_round_trip() {
        let stroke = Stroke {
            text: "hello".into(),
            ..pen_stroke(&[(0.0, 0.0), (1.0, 1.0)])
        };
        let json = serde_json::to_string(&stroke).unwrap();
        let back: Stroke = serde_json::from_str(&json).unwrap();
        assert_eq!(back.text, "hello");
        // Boards saved before labels existed still load, with none.
        let old: Stroke = serde_json::from_str(
            r#"{"id":1,"points":[{"x":0.0,"y":0.0}],"color":[0,0,0],"width":2.0,"kind":"pen"}"#,
        )
        .unwrap();
        assert_eq!(old.text, "");
    }

    #[test]
    fn stroke_timestamps_survive_a_serde_round_trip() {
        let stroke = Stroke {
            created_on: Some("2026-11-03T09:55:00Z".into()),
            modified_on: Some("2026-11-03T10:00:00Z".into()),
            ..pen_stroke(&[(0.0, 0.0), (1.0, 1.0)])
        };
        let json = serde_json::to_string(&stroke).unwrap();
        let back: Stroke = serde_json::from_str(&json).unwrap();
        assert_eq!(back.created_on.as_deref(), Some("2026-11-03T09:55:00Z"));
        assert_eq!(back.modified_on.as_deref(), Some("2026-11-03T10:00:00Z"));
        // Unset timestamps stay out of the file entirely.
        let bare = serde_json::to_string(&pen_stroke(&[(0.0, 0.0), (1.0, 1.0)])).unwrap();
        assert!(!bare.contains("created_on"));
    }

    #[test]
    fn the_board_s_zoom_survives_a_serde_round_trip() {
        let mut board = Board {
            zoom: 2.5,
            ..Board::default()
        };
        board.add(pen_stroke(&[(0.0, 0.0), (1.0, 1.0)]));
        let json = serde_json::to_string(&board).unwrap();
        let back: Board = serde_json::from_str(&json).unwrap();
        assert_eq!(back.zoom, 2.5);
        // A board saved before zoom existed loads at 100 %.
        let old: Board = serde_json::from_str(r#"{"strokes":[],"next_id":1}"#).unwrap();
        assert_eq!(old.zoom, 1.0);
    }

    #[test]
    fn image_bytes_stay_out_of_the_json() {
        let img = Stroke {
            kind: StrokeKind::Image,
            image_png: vec![137, 80, 78, 71],
            ..pen_stroke(&[(0.0, 0.0), (1.0, 1.0)])
        };
        let json = serde_json::to_string(&img).unwrap();
        assert!(json.contains("\"kind\":\"image\""));
        assert!(!json.contains("image_png"));
        // And they load back empty, ready for the backend to fill in.
        let back: Stroke = serde_json::from_str(&json).unwrap();
        assert!(back.image_png.is_empty());
    }

    #[test]
    fn an_arrow_tracks_its_linked_objects() {
        let mut b = Board::default();
        let rect = Stroke {
            kind: StrokeKind::Rect,
            points: shape_points(
                StrokeKind::Rect,
                Point { x: 0.0, y: 0.0 },
                Point { x: 10.0, y: 10.0 },
            ),
            ..Stroke::default()
        };
        let rect_id = b.add(rect);
        // An arrow ending on the rect's right-edge midpoint.
        let arrow = Stroke {
            kind: StrokeKind::Arrow,
            points: vec![Point { x: -5.0, y: 0.0 }, Point { x: 10.0, y: 5.0 }],
            to: Some(Link {
                id: rect_id.clone(),
                anchor: Point { x: 1.0, y: 0.0 },
            }),
            ..Stroke::default()
        };
        let arrow_id = b.add(arrow);
        // Move the rect; the arrow's tip must follow.
        let mut moved = b.get(&rect_id).unwrap().clone();
        moved.translate(20.0, 0.0);
        b.replace(moved);
        b.fix_links(&[]);
        let a = b.get(&arrow_id).unwrap();
        assert_eq!(a.points.last(), Some(&Point { x: 30.0, y: 5.0 }));
    }

    #[test]
    fn the_board_survives_a_serde_round_trip() {
        let mut board = Board::default();
        board.add(pen_stroke(&[(0.0, 0.0), (3.0, 4.0)]));
        let json = serde_json::to_string(&board).unwrap();
        let mut back: Board = serde_json::from_str(&json).unwrap();
        assert_eq!(back.strokes.len(), 1);
        // History doesn't come back, and new ids are unique UUIDs.
        back.add(pen_stroke(&[(9.0, 9.0), (9.0, 9.0)]));
        assert!(back.strokes[1].id != back.strokes[0].id);
        assert!(!back.strokes[1].id.is_empty());
    }
}
