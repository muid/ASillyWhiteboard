//! The shared UI: [`BoardUi`] draws the toolbar and canvas and talks to the
//! backend; [`Host`] is the shell's half of the deal.
//!
//! A frame is: drain the backend's [`Event`]s, read this frame's pointer
//! input, then draw. Nothing in here knows whether the backend saves to disk
//! (desktop) or keeps the board in memory (web).

use std::path::PathBuf;

use aswb_core::board::{self, Board, Point, Stroke, StrokeKind};
use aswb_core::protocol::{Backend, BoardRef, Capabilities, Command, Event, Note, Tag, TodoItem};

use crate::settings::{Settings, Tool};
use crate::theme::{self, PALETTE, WIDTHS};
use crate::widgets;

/// The eraser's hit radius, in points.
const ERASER_RADIUS: f32 = 12.0;
/// How near an outline the select tool still counts as a hit, in points.
const SELECT_RADIUS: f32 = 6.0;
/// The selection handles' side length and grab distance, in points.
const HANDLE_SIZE: f32 = 8.0;
/// The gap the arrange tools leave between neighbouring objects, in
/// canvas units.
const ARRANGE_GAP: f32 = 12.0;
/// The per-click size factor of the +/− actions.
const GROW_STEP: f32 = 1.15;
/// How long a status message stays up, in seconds.
const STATUS_SECS: f64 = 3.0;

/// How often the open file's change counter is polled — a shared file
/// edited by another instance shows up within this window.
const REV_POLL_SECS: f64 = 4.0;
/// The file name a Save As dialog starts with.
const SUGGESTED_FILE: &str = "a-silly-whiteboard.aswb";

/// The app's version as users see it — `major.minor`, so 0.1.0 shows 0.1.
const APP_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);
/// Body text size for labels and text frames, in points.
const FONT_SIZE: f32 = 14.0;
/// A text frame's padding — the gap between its box and the text inside.
const TEXT_PAD: f32 = 4.0;
/// The view-mode input strip on a journal, under its title row.
const JOURNAL_INPUT_H: f32 = 44.0;
/// The frame a click with the text tool creates (a drag sizes its own).
const TEXT_FRAME_DEFAULT: (f32, f32) = (240.0, 120.0);
/// The closest and farthest the canvas zooms.
const ZOOM_RANGE: std::ops::RangeInclusive<f32> = 0.2..=8.0;

/// The camera over the infinite canvas: a canvas point `p` lands on screen
/// at `origin + pan + p * zoom`.
#[derive(Clone, Copy, Debug)]
struct View {
    /// Screen-space offset of the canvas origin.
    pan: egui::Vec2,
    /// Canvas points per screen point is `zoom` — 1.0 is 100 %.
    zoom: f32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            pan: egui::Vec2::ZERO,
            zoom: 1.0,
        }
    }
}

impl View {
    /// A canvas point on screen.
    fn screen_pos(&self, origin: egui::Pos2, p: Point) -> egui::Pos2 {
        origin + self.pan + egui::vec2(p.x, p.y) * self.zoom
    }

    /// A screen point on the canvas — `screen_pos`'s inverse.
    fn canvas_pos(&self, origin: egui::Pos2, p: egui::Pos2) -> Point {
        let v = (p - origin - self.pan) / self.zoom;
        Point { x: v.x, y: v.y }
    }

    /// A screen-space length (a handle, a hit radius) in canvas units.
    fn scale(&self, len: f32) -> f32 {
        len / self.zoom
    }
}

/// A zoom the UI can live with: finite, positive, inside `ZOOM_RANGE`.
/// Anything else — a corrupted board file, say — falls back to 100 %.
fn sane_zoom(z: f32) -> f32 {
    if z.is_finite() && z > 0.0 {
        z.clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end())
    } else {
        1.0
    }
}

/// Who draws the title bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleBar {
    /// The OS draws it.
    Native,
    /// The UI draws it inside the window.
    Custom,
}

/// What the window's host can do for the UI. The desktop shell implements
/// this; the web shell gets the defaults.
pub trait Host {
    /// Who draws the title bar.
    fn title_bar(&self) -> TitleBar {
        TitleBar::Native
    }
    /// Shows a system notification.
    fn notify(&mut self, _title: &str, _body: &str) {}
    /// The OS asks for fewer animations.
    fn reduce_motion(&self) -> bool {
        false
    }
    /// Quit the app for real.
    fn quit(&mut self) {}
    /// Whether the shell can show file dialogs — if not, the UI hides
    /// Save As and Open.
    fn can_pick_files(&self) -> bool {
        false
    }
    /// Ask the user where to save the board; `None` cancels. `suggested`
    /// is the file name the dialog starts with.
    fn pick_save_path(&mut self, _suggested: &str) -> Option<PathBuf> {
        None
    }
    /// Ask the user which board file to open; `None` cancels.
    fn pick_open_path(&mut self) -> Option<PathBuf> {
        None
    }
    /// The shell's wall-clock time as an ISO 8601 string — stamped onto
    /// strokes' `created_on`/`modified_on` metadata. Empty when the shell
    /// has no clock; the UI then leaves the fields unset.
    fn now_iso(&self) -> String {
        String::new()
    }
    /// An image on the clipboard as `(width, height, RGBA8 bytes)`, if the
    /// platform clipboard has one.
    fn clipboard_image(&self) -> Option<(usize, usize, Vec<u8>)> {
        None
    }
}

/// A selection drag in progress. The stroke it holds is the one the drag
/// began on — the frame's result is derived from it, never accumulated.
enum DragOp {
    /// The whole stroke follows the pointer.
    Move { original: Stroke, start: Point },
    /// A bounding-box handle: `moving` is the grabbed point's start
    /// position, `anchor` the opposite corner or edge it scales from;
    /// `x`/`y` mark the axes the handle moves.
    Resize {
        original: Stroke,
        anchor: Point,
        moving: Point,
        x: bool,
        y: bool,
    },
    /// Re-attaching one end of an arrow: `to` marks the arrowhead end
    /// (the last point), `false` the tail. The caller computes the
    /// snapped preview — `apply` can't, it has no board access.
    Relink { original: Stroke, to: bool },
    /// A whole pick set follows the pointer together — the previews
    /// live in `preview_group`, so `apply` never sees this variant.
    GroupMove {
        originals: Vec<Stroke>,
        start: Point,
    },
}

impl DragOp {
    /// The stroke as the pointer at `p` leaves it this frame.
    /// `None` for `GroupMove` — its previews live in `preview_group`.
    fn apply(&self, p: Point) -> Option<Stroke> {
        Some(match self {
            DragOp::Move { original, start } => {
                let mut s = original.clone();
                s.translate(p.x - start.x, p.y - start.y);
                s
            }
            DragOp::Resize {
                original,
                anchor,
                moving,
                x,
                y,
            } => {
                let factor = |p: f32, a: f32, m: f32, on: bool| {
                    if on && (m - a).abs() > f32::EPSILON {
                        (p - a) / (m - a)
                    } else {
                        1.0
                    }
                };
                let mut s = original.clone();
                s.scale(
                    *anchor,
                    factor(p.x, anchor.x, moving.x, *x),
                    factor(p.y, anchor.y, moving.y, *y),
                );
                s
            }
            DragOp::Relink { original, .. } => original.clone(),
            DragOp::GroupMove { .. } => return None,
        })
    }
}

/// The whole UI. One instance per window.
pub struct BoardUi {
    backend: Box<dyn Backend>,
    pub settings: Settings,
    board: Board,
    /// The stroke being drawn right now (previewed until the drag ends).
    current: Option<Stroke>,
    /// The object an arrow drag started on, and the one it hovers over —
    /// set during an arrow drag, consumed on release.
    link_from: Option<board::Link>,
    link_to: Option<board::Link>,
    /// Where a re-landed arrow end snaps to during a select-drag, if an
    /// object is under the pointer.
    relink_link: Option<board::Link>,
    /// The board manager window: the file's boards, while it's open —
    /// plus whether the launch file demands a pick (no Close).
    pending_boards: Option<(std::path::PathBuf, Vec<BoardRef>, bool)>,
    /// The selected row in the board manager.
    board_sel: Option<String>,
    /// The Boards button asked for the list: always show the picker,
    /// even for a single-board file.
    boards_picker_only: bool,
    /// The name being typed in the new-board dialog, while it's open.
    new_board_name: Option<String>,
    /// First frame of the new-board dialog: give the field keyboard focus.
    focus_new_board: bool,
    /// The tags manager: open flag, the fetched list, the selected row,
    /// and the `(id, name)` being added or edited (empty id = new tag).
    tags_open: bool,
    tag_list: Vec<Tag>,
    tag_sel: Option<String>,
    tag_edit: Option<(String, String)>,
    focus_tag: bool,
    /// This board's todo items, as the backend last sent them.
    items: Vec<TodoItem>,
    /// The todo list open for editing, and the new-item field's contents.
    todo_editing: Option<String>,
    /// A todo item being dragged out of the editor, heading for
    /// another list.
    drag_item: Option<String>,
    /// A journal entry being dragged out — `(note id, content)`; the
    /// drop clones its text into a list rather than moving the note.
    drag_journal: Option<(String, String)>,
    /// Screen rects of the item rows in the todo editor, for the
    /// reorder drop.
    item_rows: Vec<(String, egui::Rect)>,
    /// The item being edited in the transient dialog — an item id.
    note_editing: Option<String>,
    /// Canvas point the dialog should open near (e.g. a list's edge).
    note_rect: Option<(Point, Point)>,
    /// The card being edited in place — a `StrokeKind::Item` stroke id.
    card_editing: Option<String>,
    /// The journal being edited — a `StrokeKind::Journal` stroke id.
    journal_editing: Option<String>,
    /// The view-mode entry inputs on journal cards, by stroke id.
    journal_input: std::collections::HashMap<String, String>,
    /// Rearranged strokes animating to their spot — `id → (dy, t0)`.
    anim: std::collections::HashMap<String, (f32, f64)>,
    /// Notes by `idfk` — every fetched object's rows, so view-mode
    /// cards show their notes too.
    notes: std::collections::HashMap<String, Vec<Note>>,
    /// The description field's buffer — committed on focus loss.
    desc_buf: String,
    /// The due-date field's buffer + the calendar popup's month.
    due_buf: String,
    cal_month: Option<(i16, i8)>,
    /// Each calendar object's displayed month and picked day.
    cal_months: std::collections::HashMap<String, (i16, i8)>,
    cal_days: std::collections::HashMap<String, i8>,
    /// The item a calendar list row opened — a readonly view.
    cal_view: Option<String>,
    /// The calendar in edit mode — double-click toggles; event rows
    /// grow a `×` delete button.
    cal_editing: Option<String>,
    /// The calendar's `+` dialog — `(stroke, iso date)` + its name
    /// field.
    cal_event: Option<(String, String)>,
    event_buf: String,
    /// Optional `HH:MM` on a new event — empty means all-day.
    event_time_buf: String,
    /// The event dialog focuses its name field once, on open.
    focus_event: bool,
    /// Running timers — `id → start time` (egui `i.time` seconds).
    timer_start: std::collections::HashMap<String, f64>,
    /// Running countdowns — `id → (start, duration secs)` — and the
    /// duration fields while stopped.
    count_start: std::collections::HashMap<String, (f64, f64)>,
    count_buf: std::collections::HashMap<String, String>,
    /// Armed alarms — `id → seconds-of-day` — and the `HH:MM` fields.
    alarm_arm: std::collections::HashMap<String, f64>,
    alarm_buf: std::collections::HashMap<String, String>,
    /// Pomodoro state — `id → (start, duration, work?, paused?)`,
    /// the next phase, and the work/break/auto settings.
    pomo_run: std::collections::HashMap<String, (f64, f64, bool, Option<f64>)>,
    pomo_next: std::collections::HashMap<String, bool>,
    pomo_w: std::collections::HashMap<String, String>,
    pomo_b: std::collections::HashMap<String, String>,
    pomo_auto: std::collections::HashMap<String, bool>,
    /// Pomodoros whose settings strip is open.
    pomo_set: std::collections::HashMap<String, bool>,
    /// The name field's buffer — committed as `items.name` on Enter
    /// or focus loss.
    name_buf: String,
    /// The new-note input at the bottom of the card editor.
    note_input: String,
    /// First frame of the card editor: focus the description field.
    focus_desc: bool,
    new_item_text: String,
    focus_new_item: bool,
    /// The window title as last sent, so it's only re-set on change.
    last_title: Option<String>,
    /// The window was asked to close: a save is in flight, the real
    /// close follows `Event::Saved`.
    closing: bool,
    /// The final `ViewportCommand::Close` went out — never send
    /// `CancelClose` after it or the app can't exit.
    close_sent: bool,
    /// The reason the quit dialog is up — the save-on-quit failed, or a
    /// second quit click arrived while it was still running. Answering
    /// "quit anyway" exits without saving.
    confirm_quit: Option<String>,
    /// The selected stroke's id, while the select tool is active.
    selected: Option<String>,
    /// The pick set: objects the alignment/normalize actions and the
    /// group drag operate on — one entry per member, `selected`
    /// included.
    multi_sel: Vec<String>,
    /// The move or resize under way, if the pointer is down on the
    /// selection.
    drag: Option<DragOp>,
    /// The stroke as `drag` leaves it — drawn in the original's place and
    /// committed with `Board::replace` when the drag ends.
    preview: Option<Stroke>,
    /// The in-flight group move: every picked stroke translated by
    /// the drag delta — committed per stroke on release.
    preview_group: Option<Vec<Stroke>>,
    /// The alignment marquee's drag start and current corner
    /// (canvas coordinates).
    marquee: Option<Point>,
    marquee_to: Option<Point>,
    /// The file the board was last saved to or loaded from; `None` means
    /// the backend's default board file.
    path: Option<PathBuf>,
    /// The label field's buffer and the stroke it edits. Reloaded when the
    /// selection changes; committed to `Board::replace` when the field
    /// loses focus, so one label edit is one undo step.
    label_edit: Option<(String, String)>,
    /// The text frame being edited on the canvas: its stroke id and the
    /// editor's buffer. Committed like `label_edit` — one session, one
    /// undoable `replace`.
    editing: Option<(String, String)>,
    /// Set when an editing session opens: the next frame's editor grabs
    /// keyboard focus, so typing works without a click first.
    focus_editor: bool,
    /// The camera: pan and zoom over the infinite canvas.
    view: View,
    /// The canvas' screen rect this frame — the centre the zoom buttons
    /// zoom on.
    canvas_rect: Option<egui::Rect>,
    /// The pointer's canvas position when it's over the canvas — where a
    /// pasted image lands.
    hover_canvas: Option<Point>,
    /// Textures for image strokes, decoded lazily by stroke id and dropped
    /// when another board loads.
    textures: std::collections::HashMap<String, egui::TextureHandle>,
    /// What the backend can do here (how durable a save is).
    caps: Capabilities,
    /// Transient footer text (Saved, Loaded, a failure) and the egui time it
    /// hides at.
    status: Option<(String, f64)>,
    /// The file's change counter as this instance last saw it — every
    /// backend event that carries one refreshes it, so a polled mismatch
    /// means *another* instance wrote.
    known_rev: Option<i64>,
    /// The egui time the next `CheckRev` poll goes out.
    rev_due: f64,
    /// The board revision the last save captured — `board.revision()`
    /// past it means pending changes.
    saved_rev: u64,
    /// The board revision the in-flight save captured.
    inflight_rev: u64,
    /// A `Save` command is out and its `Saved` hasn't come back — the
    /// autosave won't fire a second one.
    save_in_flight: bool,
}

impl BoardUi {
    /// Builds the UI around `backend` and migrates the settings in memory. The
    /// shell owns persisting them.
    pub fn new(_ctx: &egui::Context, backend: Box<dyn Backend>, settings: Settings) -> Self {
        let mut settings = settings;
        settings.migrate();
        // Always start in select mode — whatever the last session used.
        settings.tool = Tool::Select;
        Self {
            caps: backend.capabilities(),
            backend,
            settings,
            board: Board::default(),
            current: None,
            selected: None,
            multi_sel: Vec::new(),
            drag: None,
            preview: None,
            preview_group: None,
            marquee: None,
            marquee_to: None,
            path: None,
            label_edit: None,
            editing: None,
            focus_editor: false,
            view: View::default(),
            canvas_rect: None,
            hover_canvas: None,
            link_from: None,
            link_to: None,
            relink_link: None,
            pending_boards: None,
            board_sel: None,
            boards_picker_only: false,
            new_board_name: None,
            focus_new_board: false,
            tags_open: false,
            tag_list: Vec::new(),
            tag_sel: None,
            tag_edit: None,
            focus_tag: false,
            items: Vec::new(),
            todo_editing: None,
            drag_item: None,
            drag_journal: None,
            item_rows: Vec::new(),
            note_editing: None,
            note_rect: None,
            card_editing: None,
            journal_editing: None,
            journal_input: std::collections::HashMap::new(),
            anim: std::collections::HashMap::new(),
            notes: std::collections::HashMap::new(),
            desc_buf: String::new(),
            name_buf: String::new(),
            due_buf: String::new(),
            cal_month: None,
            cal_months: std::collections::HashMap::new(),
            cal_days: std::collections::HashMap::new(),
            cal_view: None,
            cal_editing: None,
            cal_event: None,
            event_buf: String::new(),
            event_time_buf: String::new(),
            focus_event: false,
            timer_start: std::collections::HashMap::new(),
            count_start: std::collections::HashMap::new(),
            count_buf: std::collections::HashMap::new(),
            alarm_arm: std::collections::HashMap::new(),
            alarm_buf: std::collections::HashMap::new(),
            pomo_run: std::collections::HashMap::new(),
            pomo_next: std::collections::HashMap::new(),
            pomo_w: std::collections::HashMap::new(),
            pomo_b: std::collections::HashMap::new(),
            pomo_auto: std::collections::HashMap::new(),
            pomo_set: std::collections::HashMap::new(),
            note_input: String::new(),
            focus_desc: false,
            new_item_text: String::new(),
            focus_new_item: false,
            last_title: None,
            closing: false,
            close_sent: false,
            confirm_quit: None,
            textures: std::collections::HashMap::new(),
            status: None,
            known_rev: None,
            rev_due: 0.0,
            saved_rev: 0,
            inflight_rev: 0,
            save_in_flight: false,
        }
    }

    /// A draw, drag or open editor is in flight — a shared-file reload
    /// defers to the next poll rather than pull the rug mid-gesture.
    fn busy(&self) -> bool {
        self.current.is_some()
            || self.drag.is_some()
            || self.editing.is_some()
            || self.label_edit.is_some()
            || self.todo_editing.is_some()
            || self.note_editing.is_some()
            || self.card_editing.is_some()
            || self.journal_editing.is_some()
            || self.cal_editing.is_some()
            || self.cal_event.is_some()
            || self.pending_boards.is_some()
    }

    /// The file's change counter as last read — a quiet file is the
    /// autosave opportunity, a changed one the reload cue.
    fn handle_rev(&mut self, rev: i64, now: f64) {
        let Some(known) = self.known_rev else {
            // First poll — just set the baseline.
            self.known_rev = Some(rev);
            return;
        };
        if known == rev {
            // The file is quiet — a good moment to flush pending edits.
            if self.board.revision() != self.saved_rev && !self.save_in_flight {
                self.send_save(self.path.clone());
            }
            return;
        }
        // Another instance wrote. With local edits pending, keep them
        // and warn — a Save overwrites; otherwise reload, unless a drag
        // or editor is in flight (the next poll retries).
        if self.board.revision() != self.saved_rev {
            self.status = Some((
                tl!("The file changed elsewhere — unsaved local changes kept").to_owned(),
                now + STATUS_SECS,
            ));
        } else if !self.busy() {
            self.backend.send(Command::Load {
                path: self.path.clone(),
                board_id: Some(self.board.id.clone()),
            });
            self.status = Some((
                tl!("Reloaded — the file changed elsewhere").to_owned(),
                now + STATUS_SECS,
            ));
        }
    }

    /// One frame: drain events, read the keyboard, draw the bars and canvas.
    pub fn ui(&mut self, ctx: &egui::Context, host: &mut dyn Host) {
        let tokens = theme::apply(ctx, self.settings.theme);
        let now = ctx.input(|i| i.time);
        // The shell's wall clock, fetched once so a frame's strokes all get
        // the same stamp. Empty when the shell has no clock.
        let now_iso = host.now_iso();

        for event in self.backend.poll() {
            match event {
                Event::Loaded { board, path, rev } => {
                    self.known_rev = Some(rev);
                    self.view.zoom = sane_zoom(board.zoom);
                    self.board = board;
                    self.saved_rev = self.board.revision();
                    self.save_in_flight = false;
                    self.current = None;
                    self.selected = None;
                    self.multi_sel.clear();
                    self.drag = None;
                    self.preview = None;
                    self.preview_group = None;
                    self.path = path.clone();
                    self.label_edit = None;
                    self.editing = None;
                    self.textures.clear();
                    self.todo_editing = None;
                    self.note_editing = None;
                    self.cal_view = None;
                    self.cal_event = None;
                    self.cal_editing = None;
                    self.card_editing = None;
                    self.journal_editing = None;
                    self.drag_item = None;
                    self.drag_journal = None;
                    self.note_editing = None;
                    self.cal_view = None;
                    self.cal_event = None;
                    self.cal_editing = None;
                    self.card_editing = None;
                    self.journal_editing = None;
                    self.notes.clear();
                    self.backend.send(Command::ListItems {
                        path: path.clone(),
                        board_id: self.board.id.clone(),
                    });
                    self.backend.send(Command::ListTags { path: path.clone() });
                    // Cards fetch their notes; journals their entries.
                    for fk in self
                        .board
                        .strokes
                        .iter()
                        .filter_map(|s| {
                            s.iditem.clone().or_else(|| {
                                matches!(
                                    s.kind,
                                    StrokeKind::Journal | StrokeKind::Text | StrokeKind::MindMap
                                )
                                .then(|| s.id.clone())
                            })
                        })
                        .collect::<Vec<_>>()
                    {
                        self.backend.send(Command::ListNotes {
                            path: path.clone(),
                            idfk: fk,
                        });
                    }
                    self.status = Some((tl!("Loaded").to_owned(), now + STATUS_SECS));
                }
                Event::Saved { path, rev } => {
                    self.known_rev = Some(rev);
                    // The save captured `inflight_rev` — edits after that
                    // stay pending and flush on a later poll.
                    self.saved_rev = self.inflight_rev;
                    self.save_in_flight = false;
                    if path.is_some() {
                        self.path = path;
                    }
                    let msg = if self.caps.durable {
                        tl!("Saved")
                    } else {
                        tl!("Saved for this session")
                    };
                    self.status = Some((msg.to_owned(), now + STATUS_SECS));
                    // A close was waiting on this save — let it happen.
                    if self.closing {
                        self.close_sent = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                Event::Boards {
                    path,
                    boards,
                    must_pick,
                    rev,
                } => {
                    self.known_rev = Some(rev);
                    // The manager is open or asked for the list → show
                    // the picker; more than one board in the file → ask
                    // which; else go straight to loading. `must_pick`
                    // only disarms Close when the picker does appear.
                    let picker = self.boards_picker_only
                        || self.pending_boards.is_some()
                        || boards.len() > 1;
                    self.boards_picker_only = false;
                    if picker {
                        self.board_sel = None;
                        self.pending_boards =
                            Some((path.clone().unwrap_or_default(), boards.clone(), must_pick));
                    } else {
                        self.backend.send(Command::Load {
                            path,
                            board_id: boards.first().map(|b| b.id.clone()),
                        });
                    }
                }
                Event::Rev { rev } => self.handle_rev(rev, now),
                Event::Tags { tags, rev } => {
                    self.tag_list = tags;
                    self.known_rev = Some(rev);
                }
                Event::Items { mut items, rev } => {
                    self.known_rev = Some(rev);
                    // Biggest priority first — most important on top.
                    items.sort_by_key(|a| std::cmp::Reverse(a.priority));
                    self.items = items;
                    // Item names live in the notes table — prefetch.
                    for it in &self.items {
                        self.backend.send(Command::ListNotes {
                            path: self.path.clone(),
                            idfk: it.id.clone(),
                        });
                    }
                }
                Event::Notes { idfk, notes, rev } => {
                    self.notes.insert(idfk, notes);
                    self.known_rev = Some(rev);
                }
                Event::Failed { message } => {
                    // A failed save-on-quit can't just swallow the close —
                    // ask whether to exit anyway, unsaved changes and all.
                    if self.closing {
                        self.confirm_quit = Some(message.clone());
                    }
                    self.closing = false;
                    self.save_in_flight = false;
                    self.status = Some((message, now + STATUS_SECS));
                }
            }
        }

        // Another instance sharing this file may have written to it —
        // poll its change counter every few seconds.
        if self.caps.durable && self.path.is_some() && now >= self.rev_due {
            self.rev_due = now + REV_POLL_SECS;
            self.backend.send(Command::CheckRev {
                path: self.path.clone(),
            });
        }

        // Undo/redo from the keyboard — not while a text field owns the
        // keyboard, where Z is a letter.
        if !ctx.wants_keyboard_input() {
            let (undo, redo) = ctx.input_mut(|i| {
                let undo = i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z);
                let redo = i.consume_key(
                    egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                    egui::Key::Z,
                ) || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y);
                (undo, redo)
            });
            if undo {
                self.board.undo();
            }
            if redo {
                self.board.redo();
            }
        }

        // Ctrl+V pastes a clipboard image onto the canvas. egui-winit eats
        // the V *press* (it becomes an `Event::Paste`, which only fires for
        // text clipboards) — but the V *release* comes through with
        // `command` still set, so that's the image-paste trigger. A
        // focused text field keeps its normal paste.
        if !ctx.wants_keyboard_input() {
            let paste = ctx.input(|i| {
                i.events.iter().any(|e| {
                    matches!(e, egui::Event::Paste(_))
                        || matches!(e, egui::Event::Key {
                            key: egui::Key::V,
                            pressed: false,
                            modifiers,
                            ..
                        } if modifiers.command)
                })
            });
            if paste {
                match host.clipboard_image() {
                    Some((w, h, rgba)) => self.insert_image(w, h, &rgba, now, &now_iso),
                    None => {
                        self.status = Some((
                            tl!("no image on the clipboard").to_owned(),
                            now + STATUS_SECS,
                        ));
                    }
                }
            }
        }

        // Selection keys: Escape drops it, Delete removes it — but never
        // while a field (the label editor) owns the keyboard.
        self.selection_keys(ctx, &now_iso);

        self.tools(ctx, host, &tokens);
        self.align_bar(ctx, host);

        // The window title follows the open file and board.
        let mut parts = vec![format!("A Silly Whiteboard {APP_VERSION}")];
        if let Some(f) = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            parts.push(f.to_owned());
        }
        if !self.board.name.is_empty() {
            parts.push(self.board.name.clone());
        }
        self.close_request(ctx, host);

        let title = parts.join(" - ");
        if self.last_title.as_deref() != Some(title.as_str()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = Some(title);
        }

        egui::CentralPanel::default().show(ctx, |ui| self.canvas(ui, &tokens, &now_iso));

        // The status bar: transient messages and the selection's metadata
        // on the left, the view controls and zoom level pinned right.
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some((msg, until)) = &self.status {
                    if now < *until {
                        ui.label(msg);
                        ctx.request_repaint_after(std::time::Duration::from_secs_f64(until - now));
                    } else {
                        self.status = None;
                    }
                }
                self.label_field(ui, &now_iso);
                self.metadata_label(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(format!("{:.0}%", self.view.zoom * 100.0)).weak());
                    if ui.button(tl!("+")).clicked() {
                        self.zoom_by(1.25);
                    }
                    if ui.button(tl!("−")).clicked() {
                        self.zoom_by(1.0 / 1.25);
                    }
                    if ui.button(tl!("Reset view")).clicked() {
                        self.view = View::default();
                    }
                });
            });
        });

        self.boards_window(ctx);

        // The new-board dialog: type a name, Create or Enter commits it.
        if self.new_board_name.is_some() {
            let mut create = false;
            let mut cancel = false;
            egui::Window::new(tl!("New whiteboard"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(tl!("Name"));
                        if let Some(name) = self.new_board_name.as_mut() {
                            let resp = ui.text_edit_singleline(name);
                            if self.focus_new_board {
                                resp.request_focus();
                                self.focus_new_board = false;
                            }
                            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                create = true;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.button(tl!("Create")).clicked() {
                            create = true;
                        }
                        if ui.button(tl!("Cancel")).clicked() {
                            cancel = true;
                        }
                    });
                });
            if create {
                let mut b = Board::default();
                b.name = self.new_board_name.take().unwrap_or_default();
                self.board = b;
                // A fresh board is a pending change — the autosave puts
                // it in the file on the next quiet poll.
                self.saved_rev = u64::MAX;
                self.selected = None;
                self.multi_sel.clear();
                self.label_edit = None;
                self.editing = None;
                self.textures.clear();
                self.items.clear();
                self.todo_editing = None;
                self.note_editing = None;
                self.cal_view = None;
                self.cal_event = None;
                self.cal_editing = None;
                self.card_editing = None;
                self.journal_editing = None;
                self.drag_item = None;
                self.drag_journal = None;
                self.items.clear();
                // Reached from the manager — close it so the fresh
                // canvas is what's underneath.
                self.pending_boards = None;
                self.board_sel = None;
                self.status = Some((tl!("New board").to_owned(), now + STATUS_SECS));
            } else if cancel {
                self.new_board_name = None;
            }
        }

        self.tags_window(ctx, &now_iso);
        self.quit_dialog(ctx);
    }

    /// The "couldn't save — quit anyway?" dialog: shown when the
    /// save-on-quit failed, or a second quit arrived while it ran.
    fn quit_dialog(&mut self, ctx: &egui::Context) {
        let Some(reason) = self.confirm_quit.clone() else {
            return;
        };
        let mut quit = false;
        let mut stay = false;
        egui::Window::new(tl!("Unsaved changes"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(&reason);
                ui.label(tl!(
                    "Quit anyway? Changes since the last save will be lost."
                ));
                ui.horizontal(|ui| {
                    if ui.button(tl!("Quit anyway")).clicked() {
                        quit = true;
                    }
                    if ui.button(tl!("Stay")).clicked() {
                        stay = true;
                    }
                });
            });
        if quit {
            self.confirm_quit = None;
            self.closing = false;
            self.close_sent = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if stay {
            self.confirm_quit = None;
        }
    }

    /// The window was asked to close → save first; `Event::Saved` sends
    /// the real Close. A second click while the save is still out asks
    /// whether to quit anyway — a hung share shouldn't trap the app.
    fn close_request(&mut self, ctx: &egui::Context, host: &mut dyn Host) {
        // `close_requested` may stay latched after the request — once
        // the real Close went out, don't cancel it back.
        if self.close_sent || !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if self.closing {
            self.confirm_quit = Some(tl!("the save is still running").to_owned());
            return;
        }
        let path = match self.path.clone() {
            Some(p) => Some(p),
            None => host.pick_save_path(SUGGESTED_FILE),
        };
        if path.is_some() || !host.can_pick_files() {
            self.closing = true;
            self.send_save(path);
        } else {
            // The Save As dialog was cancelled → close without saving.
            self.close_sent = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// The board manager: list, open, create and delete boards.
    fn boards_window(&mut self, ctx: &egui::Context) {
        // The board manager: list, open, create and delete boards.
        if let Some((path, boards, must_pick)) = &self.pending_boards {
            let boards = boards.clone();
            let path = path.clone();
            let must_pick = *must_pick;
            let mut open: Option<String> = None;
            let mut new = false;
            let mut delete: Option<String> = None;
            let mut close = false;
            egui::Window::new(tl!("Boards"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    if boards.is_empty() {
                        ui.weak(tl!("no boards yet"));
                    }
                    for b in &boards {
                        if ui
                            .selectable_label(
                                self.board_sel.as_deref() == Some(b.id.as_str()),
                                &b.name,
                            )
                            .clicked()
                        {
                            self.board_sel = Some(b.id.clone());
                        }
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(self.board_sel.is_some(), egui::Button::new(tl!("Open")))
                            .clicked()
                        {
                            open = self.board_sel.clone();
                        }
                        if ui.button(tl!("New")).clicked() {
                            new = true;
                        }
                        if ui
                            .add_enabled(self.board_sel.is_some(), egui::Button::new(tl!("Delete")))
                            .clicked()
                        {
                            delete = self.board_sel.clone();
                        }
                        if ui
                            .add_enabled(!must_pick, egui::Button::new(tl!("Close")))
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            if let Some(id) = open {
                self.pending_boards = None;
                self.board_sel = None;
                self.backend.send(Command::Load {
                    path: Some(path),
                    board_id: Some(id),
                });
            } else if let Some(id) = delete {
                self.backend.send(Command::DeleteBoard {
                    path: Some(path),
                    board_id: id.clone(),
                });
                self.board_sel = None;
                // Deleting the board on the canvas clears it too — it
                // can't be resurrected by the next save.
                if id == self.board.id {
                    self.board = Board::default();
                    // The deletion is already in the file — the empty
                    // board isn't a pending change to autosave back.
                    self.saved_rev = self.board.revision();
                    self.selected = None;
                    self.multi_sel.clear();
                    self.editing = None;
                    self.todo_editing = None;
                    self.note_editing = None;
                    self.cal_view = None;
                    self.cal_event = None;
                    self.cal_editing = None;
                    self.card_editing = None;
                    self.journal_editing = None;
                    self.drag_item = None;
                    self.drag_journal = None;
                    self.items.clear();
                    self.textures.clear();
                }
            } else if new {
                self.new_board_name = Some(String::new());
                self.focus_new_board = true;
            } else if close {
                self.pending_boards = None;
                self.board_sel = None;
            }
        }
    }

    /// The tags manager: add, rename and remove the global tags.
    fn tags_window(&mut self, ctx: &egui::Context, now_iso: &str) {
        if !self.tags_open {
            return;
        }
        let mut close = false;
        let mut commit = false;
        let mut cancel_edit = false;
        let list = self.tag_list.clone();
        egui::Window::new(tl!("Tags"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                if list.is_empty() {
                    ui.weak(tl!("no tags yet"));
                }
                for t in &list {
                    if ui
                        .selectable_label(self.tag_sel.as_deref() == Some(t.id.as_str()), &t.name)
                        .clicked()
                    {
                        self.tag_sel = Some(t.id.clone());
                    }
                }
                ui.separator();
                if self.tag_edit.is_some() {
                    ui.horizontal(|ui| {
                        if let Some((_, name)) = self.tag_edit.as_mut() {
                            let resp = ui.text_edit_singleline(name);
                            if self.focus_tag {
                                resp.request_focus();
                                self.focus_tag = false;
                            }
                            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                commit = true;
                            }
                        }
                        if ui.button(tl!("Save")).clicked() {
                            commit = true;
                        }
                        if ui.button(tl!("Cancel")).clicked() {
                            cancel_edit = true;
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        if ui.button(tl!("Add")).clicked() {
                            self.tag_edit = Some((String::new(), String::new()));
                            self.focus_tag = true;
                        }
                        let sel = self
                            .tag_sel
                            .as_ref()
                            .and_then(|id| list.iter().find(|t| &t.id == id));
                        if ui
                            .add_enabled(sel.is_some(), egui::Button::new(tl!("Edit")))
                            .clicked()
                        {
                            if let Some(t) = sel {
                                self.tag_edit = Some((t.id.clone(), t.name.clone()));
                                self.focus_tag = true;
                            }
                        }
                        if ui
                            .add_enabled(sel.is_some(), egui::Button::new(tl!("Remove")))
                            .clicked()
                        {
                            if let Some(t) = sel {
                                self.backend.send(Command::RemoveTag {
                                    path: self.path.clone(),
                                    id: t.id.clone(),
                                });
                                self.tag_sel = None;
                            }
                        }
                    });
                }
                if ui.button(tl!("Close")).clicked() {
                    close = true;
                }
            });
        if commit {
            if let Some((id, name)) = self.tag_edit.take() {
                if !name.trim().is_empty() {
                    if id.is_empty() {
                        self.backend.send(Command::AddTag {
                            path: self.path.clone(),
                            name,
                            now: now_iso.to_owned(),
                        });
                    } else {
                        self.backend.send(Command::UpdateTag {
                            path: self.path.clone(),
                            id,
                            name,
                            now: now_iso.to_owned(),
                        });
                    }
                }
            }
        } else if cancel_edit {
            self.tag_edit = None;
        }
        if close {
            self.tags_open = false;
        }
    }

    /// The toolbar: tools, colours, widths, history and persistence.
    fn tools(&mut self, ctx: &egui::Context, host: &mut dyn Host, _tokens: &theme::Tokens) {
        egui::TopBottomPanel::top("tools").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                for tool in [
                    Tool::Select,
                    Tool::Pen,
                    Tool::Line,
                    Tool::Arrow,
                    Tool::Rect,
                    Tool::Ellipse,
                    Tool::Text,
                    Tool::Todo,
                    Tool::Items,
                    Tool::Journal,
                    Tool::MindMap,
                    Tool::Clock,
                    Tool::Calendar,
                    Tool::Upcoming,
                    Tool::Timer,
                    Tool::Countdown,
                    Tool::Pomodoro,
                    Tool::Eraser,
                ] {
                    if ui
                        .selectable_label(self.settings.tool == tool, tool_label(tool))
                        .clicked()
                    {
                        self.settings.tool = tool;
                        // Select keeps the pick set; other tools
                        // drop it.
                        if tool != Tool::Select {
                            self.multi_sel.clear();
                        }
                    }
                }
                ui.separator();
                // Toggles the floating align/normalize toolbar.
                if ui
                    .selectable_label(self.settings.align_bar, tl!("Align"))
                    .on_hover_text(tl!("toggle the align toolbar"))
                    .clicked()
                {
                    self.settings.align_bar = !self.settings.align_bar;
                }
                ui.separator();
                for (i, c) in PALETTE.iter().enumerate() {
                    let mark = if self.settings.color == i { "✓" } else { " " };
                    let btn = egui::Button::new(mark)
                        .fill(egui::Color32::from_rgb(c[0], c[1], c[2]))
                        .stroke(egui::Stroke::new(1.0f32, egui::Color32::WHITE));
                    if ui.add_sized([20.0, 20.0], btn).clicked() {
                        self.settings.color = i;
                    }
                }
                ui.separator();
                for &w in WIDTHS {
                    if ui
                        .selectable_label(
                            (self.settings.width - w).abs() < f32::EPSILON,
                            width_label(w),
                        )
                        .clicked()
                    {
                        self.settings.width = w;
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(self.board.can_undo(), egui::Button::new(tl!("Undo")))
                    .clicked()
                {
                    self.board.undo();
                }
                if ui
                    .add_enabled(self.board.can_redo(), egui::Button::new(tl!("Redo")))
                    .clicked()
                {
                    self.board.redo();
                }
                if ui.button(tl!("Clear")).clicked() {
                    self.board.clear();
                }
                // The boards in the current file — the manager window
                // lists, opens, creates and deletes them.
                if ui.button(tl!("Boards")).clicked() {
                    self.boards_picker_only = true;
                    self.backend.send(Command::ListBoards {
                        path: self.path.clone(),
                        must_pick: false,
                    });
                }
                if ui.button(tl!("Tags")).clicked() {
                    self.tags_open = true;
                    self.tag_sel = None;
                    self.tag_edit = None;
                    self.backend.send(Command::ListTags {
                        path: self.path.clone(),
                    });
                }
                ui.separator();
                if widgets::primary_button(ui, _tokens, tl!("Save")).clicked() {
                    // No file yet → ask where it goes first (the web
                    // stub returns None; its backend keeps the board
                    // in memory anyway, so still send there).
                    let path = match self.path.clone() {
                        Some(p) => Some(p),
                        None => host.pick_save_path(SUGGESTED_FILE),
                    };
                    if path.is_some() || !host.can_pick_files() {
                        self.send_save(path);
                    }
                }
                if host.can_pick_files() {
                    if ui.button(tl!("Save As…")).clicked() {
                        if let Some(path) = host.pick_save_path(SUGGESTED_FILE) {
                            self.send_save(Some(path));
                        }
                    }
                    if ui.button(tl!("Open…")).clicked() {
                        if let Some(path) = host.pick_open_path() {
                            self.backend.send(Command::ListBoards {
                                path: Some(path),
                                must_pick: false,
                            });
                        }
                    }
                } else if ui.button(tl!("Load")).clicked() {
                    self.backend.send(Command::Load {
                        path: None,
                        board_id: None,
                    });
                }
            });
        });
    }

    /// A finished stroke: stamps it, adds it, and opens its editor when
    /// the kind has one — a fresh text frame or todo list goes straight
    /// into editing and the tool hands over to select.
    fn commit_new_stroke(&mut self, mut c: Stroke, now_iso: &str) {
        if !now_iso.is_empty() {
            c.created_on = Some(now_iso.to_owned());
            c.modified_on = Some(now_iso.to_owned());
        }
        let kind = c.kind;
        let id = self.board.add(c);
        match kind {
            StrokeKind::Text | StrokeKind::MindMap => {
                self.selected = Some(id.clone());
                self.editing = Some((id, String::new()));
                self.focus_editor = true;
                self.settings.tool = Tool::Select;
            }
            StrokeKind::Todo | StrokeKind::Items => {
                self.selected = Some(id.clone());
                self.todo_editing = Some(id);
                self.focus_new_item = true;
                self.settings.tool = Tool::Select;
                self.backend.send(Command::ListTags {
                    path: self.path.clone(),
                });
            }
            StrokeKind::Journal => {
                self.selected = Some(id.clone());
                self.journal_editing = Some(id.clone());
                self.focus_new_item = true;
                self.settings.tool = Tool::Select;
                self.backend.send(Command::ListNotes {
                    path: self.path.clone(),
                    idfk: id,
                });
            }
            _ => {}
        }
    }

    /// A clipboard image becomes an image stroke at the pointer (or the
    /// canvas centre), sized to its pixels, and selected.
    fn insert_image(&mut self, w: usize, h: usize, rgba: &[u8], now: f64, now_iso: &str) {
        let Some(png) = png_encode(w, h, rgba) else {
            self.status = Some((
                tl!("couldn't encode the image").to_owned(),
                now + STATUS_SECS,
            ));
            return;
        };
        let center = self.hover_canvas.unwrap_or(Point { x: 40.0, y: 40.0 });
        let (hw, hh) = (w as f32 / 2.0, h as f32 / 2.0);
        let mut s = Stroke {
            points: board::shape_points(
                StrokeKind::Image,
                Point {
                    x: center.x - hw,
                    y: center.y - hh,
                },
                Point {
                    x: center.x + hw,
                    y: center.y + hh,
                },
            ),
            color: PALETTE
                .get(self.settings.color)
                .copied()
                .unwrap_or(PALETTE[0]),
            width: 1.0,
            kind: StrokeKind::Image,
            image_png: png,
            ..Stroke::default()
        };
        if !now_iso.is_empty() {
            s.created_on = Some(now_iso.to_owned());
            s.modified_on = Some(now_iso.to_owned());
        }
        let id = self.board.add(s);
        self.selected = Some(id);
    }

    /// The board as a `Save` command sends it: the strokes, with the
    /// camera's zoom stamped in.
    fn board_to_save(&self) -> Board {
        let mut board = self.board.clone();
        board.zoom = self.view.zoom;
        board
    }

    /// Snapshot the board out to `path` — the save button, save-as, the
    /// close flow and the periodic autosave all go through here so the
    /// in-flight revision is always captured the same way.
    fn send_save(&mut self, path: Option<PathBuf>) {
        self.inflight_rev = self.board.revision();
        self.save_in_flight = true;
        self.backend.send(Command::Save {
            board: self.board_to_save(),
            path,
            tags: self.tag_list.clone(),
            items: self.items.clone(),
        });
    }

    /// Zooms by `factor` around the canvas' centre — the GUI buttons' zoom.
    fn zoom_by(&mut self, factor: f32) {
        let Some(rect) = self.canvas_rect else {
            self.view.zoom = sane_zoom(self.view.zoom * factor);
            return;
        };
        let c = rect.center();
        let under = self.view.canvas_pos(rect.min, c);
        self.view.zoom = sane_zoom(self.view.zoom * factor);
        self.view.pan = c - rect.min - egui::vec2(under.x, under.y) * self.view.zoom;
    }

    /// The selected stroke's label editor, shown while the select tool has
    /// a selection. The buffer tracks the stroke's id; losing focus
    /// commits whatever it holds as one undoable `Board::replace`.
    fn label_field(&mut self, ui: &mut egui::Ui, now_iso: &str) {
        let id = if self.settings.tool == Tool::Select {
            self.selected
                .as_deref()
                .filter(|id| self.board.get(id).is_some())
        } else {
            None
        };
        match id {
            Some(id) => {
                ui.separator();
                // Text frames are edited on the canvas, not in the toolbar.
                if self
                    .board
                    .get(id)
                    .is_some_and(|s| s.kind == StrokeKind::Text)
                {
                    self.label_edit = None;
                } else {
                    if self.label_edit.as_ref().map(|(i, _)| i.as_str()) != Some(id) {
                        let text = self
                            .board
                            .get(id)
                            .map(|s| s.text.clone())
                            .unwrap_or_default();
                        self.label_edit = Some((id.to_owned(), text));
                    }
                    ui.label(tl!("Label:"));
                    let commit = match &mut self.label_edit {
                        Some((_, buf)) => ui
                            .add(
                                egui::TextEdit::singleline(buf)
                                    .desired_width(160.0)
                                    .hint_text(tl!("Object label")),
                            )
                            .lost_focus(),
                        None => false,
                    };
                    if commit {
                        self.commit_label(now_iso);
                    }
                }
            }
            None => self.label_edit = None,
        }
    }

    /// The selection's metadata for the status bar: the stroke's
    /// timestamps, shown but never edited.
    fn metadata_label(&self, ui: &mut egui::Ui) {
        if let Some(s) = self.selected.as_ref().and_then(|id| self.board.get(id)) {
            if s.created_on.is_some() || s.modified_on.is_some() {
                ui.separator();
            }
            for (label, value) in [
                (tl!("Created:"), s.created_on.as_deref()),
                (tl!("Modified:"), s.modified_on.as_deref()),
            ] {
                if let Some(v) = value {
                    ui.label(
                        egui::RichText::new(format!("{label} {}", v.replace('T', " "))).weak(),
                    );
                }
            }
        }
    }

    /// Writes the label field's buffer back into its stroke, if it changed.
    fn commit_label(&mut self, now_iso: &str) {
        if let Some((id, text)) = self.label_edit.take() {
            if let Some(mut s) = self.board.get(&id).cloned() {
                if s.text != text {
                    s.text = text;
                    self.replace_touched(s, now_iso);
                }
            }
        }
    }

    /// A text frame's contents — the kind's note type when migrated,
    /// else the stroke's own `text` field.
    fn text_note(&self, id: &str) -> String {
        let ty = match self.board.get(id).map(|s| s.kind) {
            Some(StrokeKind::MindMap) => aswb_core::protocol::NOTE_TYPE_MINDMAP,
            _ => aswb_core::protocol::NOTE_TYPE_TEXT,
        };
        self.notes
            .get(id)
            .and_then(|v| v.iter().find(|n| n.r#type == ty).map(|n| n.content.clone()))
            .unwrap_or_else(|| {
                self.board
                    .get(id)
                    .map(|s| s.text.clone())
                    .unwrap_or_default()
            })
    }

    /// Commits the canvas text-frame editor's buffer, like `commit_label`.
    fn commit_editing(&mut self, now_iso: &str) {
        if let Some((id, text)) = self.editing.take() {
            if let Some(mut s) = self.board.get(&id).cloned() {
                if matches!(s.kind, StrokeKind::Text | StrokeKind::MindMap) {
                    // The contents live in the notes table — each
                    // kind under its own note type.
                    let ty = if s.kind == StrokeKind::MindMap {
                        aswb_core::protocol::NOTE_TYPE_MINDMAP
                    } else {
                        aswb_core::protocol::NOTE_TYPE_TEXT
                    };
                    let existing = self
                        .notes
                        .get(&id)
                        .and_then(|v| v.iter().find(|n| n.r#type == ty).map(|n| n.id.clone()));
                    if let Some(nid) = existing {
                        self.backend.send(Command::UpdateNote {
                            path: self.path.clone(),
                            id: nid,
                            idfk: id.clone(),
                            content: text,
                            now: now_iso.to_owned(),
                        });
                    } else {
                        self.backend.send(Command::AddNote {
                            path: self.path.clone(),
                            idfk: id.clone(),
                            r#type: ty,
                            status: 0,
                            content: text,
                            now: now_iso.to_owned(),
                        });
                    }
                    // Clear the stale stroke copy once migrated.
                    if !s.text.is_empty() {
                        s.text.clear();
                        self.replace_touched(s, now_iso);
                    }
                } else if s.text != text {
                    s.text = text;
                    self.replace_touched(s, now_iso);
                }
            }
        }
    }

    /// Commits a finished stroke edit — a move, resize or relabel — with a
    /// fresh `modified_on` stamp. Strokes that didn't actually change are
    /// skipped, so a zero-length drag leaves no trace.
    fn replace_touched(&mut self, mut stroke: Stroke, now_iso: &str) {
        if self.board.get(&stroke.id) == Some(&stroke) {
            return;
        }
        if !now_iso.is_empty() {
            stroke.modified_on = Some(now_iso.to_owned());
        }
        self.board.replace(stroke);
    }

    /// The drawing surface: existing strokes, the in-progress one, and this
    /// frame's pointer input.
    fn canvas(&mut self, ui: &mut egui::Ui, tokens: &theme::Tokens, now_iso: &str) {
        let (response, painter) =
            ui.allocate_painter(ui.available_size(), egui::Sense::click_and_drag());
        let rect = response.rect;
        self.canvas_rect = Some(rect);
        painter.rect_filled(rect, 0.0, tokens.bg);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(1.0f32, tokens.hairline),
            egui::StrokeKind::Inside,
        );

        // The selected stroke may be gone — erased, undone or replaced by a
        // loaded board — and a stale drag outlives its tool.
        if self
            .selected
            .as_ref()
            .is_some_and(|id| self.board.get(id).is_none())
            || self.settings.tool != Tool::Select
        {
            self.drag = None;
            self.preview = None;
            self.preview_group = None;
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|id| self.board.get(id).is_none())
        {
            self.selected = None;
        }
        // Editing a text frame ends when its stroke is gone or a tool that
        // can't edit takes over.
        if self
            .editing
            .as_ref()
            .is_some_and(|(id, _)| self.board.get(id).is_none())
        {
            self.editing = None;
        } else if self.editing.is_some() && !matches!(self.settings.tool, Tool::Select | Tool::Text)
        {
            self.commit_editing(now_iso);
        }

        // The camera: a canvas point `p` draws at `origin + pan + p * zoom`.
        // Wheel pans, Ctrl+wheel or a pinch zooms onto the cursor, a
        // middle-button drag pans with any tool.
        let origin = rect.min;
        // Display widgets sit on Foreground Areas that shadow the
        // canvas for hover — a pointer over one of their layers still
        // counts as canvas hover, so wheel pan/zoom keeps working.
        let pass_layers: std::collections::HashSet<egui::LayerId> = self
            .board
            .strokes
            .iter()
            .filter_map(|s| {
                let key = match s.kind {
                    StrokeKind::Calendar => "calendar",
                    StrokeKind::Upcoming => "upcoming",
                    StrokeKind::Timer => "timer",
                    StrokeKind::Countdown => "countdown",
                    StrokeKind::Pomodoro => "pomodoro",
                    StrokeKind::Clock => "clock_alarm",
                    StrokeKind::Journal => "journal_in",
                    _ => return None,
                };
                Some(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new((key, &s.id)),
                ))
            })
            .collect();
        let over_widget = ui
            .ctx()
            .pointer_hover_pos()
            .and_then(|p| ui.ctx().layer_id_at(p))
            .is_some_and(|l| pass_layers.contains(&l));
        if response.hovered() || over_widget {
            let (scroll, pinch) = ui.ctx().input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
            self.view.pan += scroll;
            if pinch != 1.0 {
                if let Some(hover) = response.hover_pos() {
                    let under = self.view.canvas_pos(origin, hover);
                    self.view.zoom = sane_zoom(self.view.zoom * pinch);
                    self.view.pan = hover - origin - egui::vec2(under.x, under.y) * self.view.zoom;
                }
            }
        }
        if response.dragged_by(egui::PointerButton::Middle) {
            self.view.pan += response.drag_delta();
        }

        self.draw_strokes(ui, &painter, origin, now_iso);
        if let Some(c) = &self.current {
            draw_stroke(&painter, c, self.view, origin);
        }
        if let Some(p) = &self.preview {
            draw_stroke(&painter, p, self.view, origin);
        }
        if let Some(v) = &self.preview_group {
            for s in v {
                draw_stroke(&painter, s, self.view, origin);
            }
        }
        self.draw_marquee(&painter, origin, tokens);
        // The frame follows the preview while a resize is under way.
        let framed = self
            .preview
            .as_ref()
            .filter(|p| self.selected.as_deref() == Some(p.id.as_str()))
            .or_else(|| self.selected.as_ref().and_then(|id| self.board.get(id)));
        if self.settings.tool == Tool::Select {
            if let Some(s) = framed {
                draw_selection(&painter, s, self.view, origin, tokens);
            }
        }
        self.draw_picks(&painter, origin, tokens);

        let pos = response
            .interact_pointer_pos()
            .map(|p| self.view.canvas_pos(origin, p));
        self.hover_canvas = pos;

        // Arrows re-derive their endpoints from live bounds — also during
        // a move/resize preview or a group move.
        let mut previews: Vec<&Stroke> = self.preview.iter().collect();
        if let Some(v) = &self.preview_group {
            previews.extend(v.iter());
        }
        self.board.fix_links(&previews);

        // A canvas click or drag while a text editor is open lands outside
        // the editor's area — its own clicks don't reach here — so it ends
        // the edit.
        if self.editing.is_some()
            && (response.clicked()
                || response.drag_started_by(egui::PointerButton::Primary)
                || ui.ctx().input(|i| i.key_pressed(egui::Key::Escape)))
        {
            self.commit_editing(now_iso);
        }

        // Alignment tools are actions, not modes — but a persisted
        // settings file can still hold one, so they behave like
        // Select on the canvas rather than drawing Pen strokes.
        if self.settings.tool == Tool::Select || is_align_tool(self.settings.tool) {
            self.select_input(ui, &response, pos, now_iso);
        } else {
            self.draw_input(&response, pos, now_iso);
        }

        if self.settings.tool == Tool::Eraser {
            if let Some(p) = response.hover_pos() {
                painter.circle_stroke(p, ERASER_RADIUS, egui::Stroke::new(1.0f32, tokens.fg));
            }
        }

        self.text_editor(ui, origin, now_iso);
        self.todo_editor(ui, origin, now_iso);
        self.note_editor(ui, origin, now_iso);
        self.card_editor(ui, origin, now_iso);
        self.journal_editor(ui, origin, now_iso);
        self.journal_input(ui, origin, now_iso);
        self.calendar_widgets(ui, origin);
        self.cal_event_window(ui.ctx(), now_iso);
        self.upcoming_widgets(ui, origin);
        self.timer_widgets(ui, origin);
        self.countdown_widgets(ui, origin);
        self.pomodoro_widgets(ui, origin);
        self.clock_widgets(ui, origin, now_iso);
        self.cal_view_window(ui.ctx());
    }

    /// The todo list's in-frame editor: tag picker until tagged, then
    /// checkboxes, a new-item field and remove buttons. A click outside
    /// closes it.
    fn todo_editor(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let Some(id) = self.todo_editing.clone() else {
            return;
        };
        let Some(s) = self.board.get(&id).cloned() else {
            self.todo_editing = None;
            self.note_editing = None;
            self.cal_view = None;
            self.cal_event = None;
            self.cal_editing = None;
            self.card_editing = None;
            self.journal_editing = None;
            self.drag_item = None;
            self.drag_journal = None;
            return;
        };
        let Some((min, max)) = s.bounds() else {
            return;
        };
        self.item_rows.clear();
        let rect = egui::Rect::from_min_max(
            self.view.screen_pos(origin, min),
            self.view.screen_pos(origin, max),
        );
        let vis = self.canvas_rect.map(|c| rect.intersect(c)).unwrap_or(rect);
        if ui.ctx().input(|i| {
            i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !rect.contains(p))
        }) {
            self.todo_editing = None;
            self.note_editing = None;
            self.cal_view = None;
            self.cal_event = None;
            self.cal_editing = None;
            self.card_editing = None;
            self.journal_editing = None;
            self.drag_item = None;
            self.drag_journal = None;
            return;
        }
        egui::Area::new(egui::Id::new(("todo", &id)))
            .order(egui::Order::Foreground)
            .constrain(false)
            .fixed_pos(rect.min)
            .show(ui.ctx(), |ui| {
                ui.set_clip_rect(vis);
                egui::Frame::window(ui.style()).show(ui, |ui| {
                    ui.set_min_size(rect.size());
                    if s.tag.is_none() {
                        // No tag yet — pick one; items will be filed
                        // under it.
                        ui.label(tl!("pick a tag:"));
                        if self.tag_list.is_empty() {
                            ui.weak(tl!("create tags via the Tags button"));
                        }
                        let tags = self.tag_list.clone();
                        for t in &tags {
                            if ui.selectable_label(false, &t.name).clicked() {
                                let mut ns = s.clone();
                                ns.tag = Some(t.id.clone());
                                self.replace_touched(ns, now_iso);
                            }
                        }
                        return;
                    }
                    let tag = s.tag.as_deref();
                    // The editor serves both list kinds — bullets swap
                    // the checkbox for a dot and ignore `status`.
                    let bullets = s.kind == StrokeKind::Items;
                    let ty = if bullets {
                        aswb_core::protocol::ITEM_TYPE_ITEMS
                    } else {
                        aswb_core::protocol::ITEM_TYPE_TODO
                    };
                    let base = if bullets { "Items" } else { "Todo List" };
                    let title = s
                        .tag
                        .as_ref()
                        .and_then(|tid| self.tag_list.iter().find(|t| &t.id == tid))
                        .map(|t| format!("{base} - {}", t.name))
                        .unwrap_or_else(|| base.to_owned());
                    ui.strong(title);
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height((rect.height() - 40.0).max(40.0))
                        .show(ui, |ui| {
                            // Open items first; done items sink to
                            // the bottom (stable — manual order is
                            // kept inside each group).
                            let mut rows: Vec<_> = self
                                .items
                                .iter()
                                .filter(|i| i.tag.as_deref() == tag && i.r#type == ty)
                                .cloned()
                                .collect();
                            if !bullets {
                                rows.sort_by_key(|i| i.status != 0);
                            }
                            for it in rows {
                                let row = ui.horizontal(|ui| {
                                    // The grip drags the item onto
                                    // another todo list.
                                    let grip = ui.add(
                                        egui::Label::new("==")
                                            .sense(egui::Sense::drag())
                                            // Labels are text-selectable by
                                            // default — a drag selects text
                                            // instead of starting the drag.
                                            .selectable(false),
                                    );
                                    if grip.drag_started() || grip.dragged() {
                                        self.drag_item = Some(it.id.clone());
                                    }
                                    if ui.small_button("×").clicked() {
                                        self.backend.send(Command::RemoveItem {
                                            path: self.path.clone(),
                                            board_id: self.board.id.clone(),
                                            id: it.id.clone(),
                                        });
                                    }
                                    if bullets {
                                        ui.add(
                                            egui::Label::new(format!(
                                                "• {}",
                                                item_name(&self.notes, &it)
                                            ))
                                            .selectable(false),
                                        );
                                    } else {
                                        let mut done = it.status != 0;
                                        if ui
                                            .checkbox(&mut done, item_name(&self.notes, &it))
                                            .changed()
                                        {
                                            self.backend.send(Command::UpdateItem {
                                                path: self.path.clone(),
                                                board_id: self.board.id.clone(),
                                                id: it.id.clone(),
                                                status: i64::from(done),
                                                tag: None,
                                                r#type: None,
                                                name: None,
                                                duedate: None,
                                                now: now_iso.to_owned(),
                                            });
                                            if done {
                                                self.journal_done(&it.id, now_iso);
                                            }
                                        }
                                    }
                                });
                                self.item_rows.push((it.id.clone(), row.response.rect));
                            }
                        });
                    ui.horizontal(|ui| {
                        let resp = ui.text_edit_singleline(&mut self.new_item_text);
                        if self.focus_new_item {
                            resp.request_focus();
                            self.focus_new_item = false;
                        }
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if enter || ui.small_button("+").clicked() {
                            let name = self.new_item_text.trim().to_owned();
                            if !name.is_empty() {
                                // The item's name lives in the notes
                                // table — a client id links the two.
                                let id = aswb_core::new_id();
                                self.backend.send(Command::AddItem {
                                    path: self.path.clone(),
                                    board_id: self.board.id.clone(),
                                    id: Some(id.clone()),
                                    name: String::new(),
                                    tag: s.tag.clone().unwrap_or_default(),
                                    r#type: ty,
                                    now: now_iso.to_owned(),
                                });
                                self.backend.send(Command::AddNote {
                                    path: self.path.clone(),
                                    idfk: id,
                                    r#type: if ty == aswb_core::protocol::ITEM_TYPE_ITEMS {
                                        aswb_core::protocol::NOTE_TYPE_ITEM
                                    } else {
                                        aswb_core::protocol::NOTE_TYPE_TODO
                                    },
                                    status: 0,
                                    content: name,
                                    now: now_iso.to_owned(),
                                });
                                self.new_item_text.clear();
                                // Keep focus for the next item.
                                resp.request_focus();
                            }
                        }
                    });
                });
            });
        // While an item is in flight, ghost its name at the pointer.
        if let Some(name) = self
            .drag_item
            .as_ref()
            .and_then(|did| self.items.iter().find(|i| &i.id == did))
            .map(|i| item_name(&self.notes, i))
        {
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                let painter = ui.ctx().debug_painter();
                let galley =
                    painter.layout_no_wrap(name, egui::FontId::default(), egui::Color32::BLACK);
                let r = egui::Rect::from_min_size(p + egui::vec2(14.0, 14.0), galley.size())
                    .expand(4.0);
                painter.rect_filled(r, 4.0, egui::Color32::from_white_alpha(230));
                painter.rect_stroke(
                    r,
                    4.0,
                    egui::Stroke::new(1.0_f32, egui::Color32::GRAY),
                    egui::StrokeKind::Outside,
                );
                painter.galley(r.min + egui::vec2(4.0, 4.0), galley, egui::Color32::BLACK);
            }
        }
        // A dragged item was released — retag it onto the list it
        // landed on (another Todo with a tag; anywhere else keeps it).
        if self.drag_item.is_some() && ui.input(|i| i.pointer.any_released()) {
            if let Some(drag_id) = self.drag_item.take() {
                let now = ui.ctx().input(|i| i.time);
                let p = ui.input(|i| i.pointer.interact_pos()).unwrap_or_default();
                if rect.contains(p) {
                    // Back on this list → reorder: land under the rows
                    // the pointer passed.
                    let at = self
                        .item_rows
                        .iter()
                        .filter(|(rid, r)| *rid != drag_id && r.center().y < p.y)
                        .count();
                    let mut ids: Vec<String> = self
                        .items
                        .iter()
                        .filter(|i| {
                            i.tag.as_deref() == s.tag.as_deref()
                                && i.r#type
                                    == if s.kind == StrokeKind::Items {
                                        aswb_core::protocol::ITEM_TYPE_ITEMS
                                    } else {
                                        aswb_core::protocol::ITEM_TYPE_TODO
                                    }
                        })
                        .map(|i| i.id.clone())
                        .collect();
                    if let Some(old) = ids.iter().position(|x| *x == drag_id) {
                        ids.remove(old);
                        ids.insert(at.min(ids.len()), drag_id);
                        self.backend.send(Command::ReorderItems {
                            path: self.path.clone(),
                            board_id: self.board.id.clone(),
                            ids,
                            now: now_iso.to_owned(),
                        });
                    }
                } else {
                    let p = self.view.canvas_pos(origin, p);
                    let target = self
                        .board
                        .hit_at(p, self.view.scale(SELECT_RADIUS))
                        .filter(|hit| hit != &id)
                        .and_then(|hit| self.board.get(&hit));
                    match target {
                        Some(t) if !matches!(t.kind, StrokeKind::Todo | StrokeKind::Items) => {
                            self.status =
                                Some((tl!("not a todo list").to_owned(), now + STATUS_SECS));
                        }
                        Some(t) if t.tag.is_none() => {
                            self.status = Some((
                                tl!("the target list has no tag").to_owned(),
                                now + STATUS_SECS,
                            ));
                        }
                        Some(t) => {
                            let status = self
                                .items
                                .iter()
                                .find(|i| i.id == drag_id)
                                .map(|i| i.status)
                                .unwrap_or(0);
                            self.backend.send(Command::UpdateItem {
                                path: self.path.clone(),
                                board_id: self.board.id.clone(),
                                id: drag_id,
                                status,
                                tag: t.tag.clone(),
                                // The row takes the target list's kind —
                                // a todo dropped on a bullet list
                                // becomes a bullet.
                                r#type: Some(if t.kind == StrokeKind::Items {
                                    aswb_core::protocol::ITEM_TYPE_ITEMS
                                } else {
                                    aswb_core::protocol::ITEM_TYPE_TODO
                                }),
                                name: None,
                                duedate: None,
                                now: now_iso.to_owned(),
                            });
                            self.status = Some((tl!("moved").to_owned(), now + STATUS_SECS));
                        }
                        None => {
                            // Dropped on empty canvas → place the item
                            // card there (no dialog).
                            let card_id = self.spawn_item_card(p, drag_id.clone(), s.color);
                            self.selected = Some(card_id);
                        }
                    }
                }
            }
        }
    }

    /// Creates the 220×150 item card for `iditem` at `p` and returns
    /// its stroke id.
    fn spawn_item_card(&mut self, p: Point, iditem: String, color: [u8; 3]) -> String {
        self.board.add(Stroke {
            id: aswb_core::new_id(),
            kind: StrokeKind::Item,
            points: board::shape_points(
                StrokeKind::Item,
                p,
                Point {
                    x: p.x + 220.0,
                    y: p.y + 150.0,
                },
            ),
            color,
            iditem: Some(iditem),
            ..Stroke::default()
        })
    }

    /// Opens the transient item dialog for `item_id` — it exists only
    /// while `note_editing` is set; closing it leaves nothing behind.
    fn open_item_dialog(&mut self, item_id: &str, rect: Option<(Point, Point)>, now_iso: &str) {
        // Commit whichever item editor is open before switching.
        self.close_note_editors(now_iso);
        self.note_editing = Some(item_id.to_owned());
        self.note_rect = rect;
        self.focus_desc = true;
        self.desc_buf.clear();
        self.name_buf = self
            .items
            .iter()
            .find(|i| i.id == item_id)
            .map(|i| item_name(&self.notes, i))
            .unwrap_or_default();
        self.due_buf = self
            .items
            .iter()
            .find(|i| i.id == item_id)
            .and_then(|i| i.duedate.clone())
            .unwrap_or_default();
        self.note_input.clear();
        self.backend.send(Command::ListNotes {
            path: self.path.clone(),
            idfk: item_id.to_owned(),
        });
    }

    /// Opens the card's own edit mode — the overlay on the
    /// `StrokeKind::Item` stroke, not the transient dialog.
    fn open_card_editor(&mut self, card_id: &str, now_iso: &str) {
        self.close_note_editors(now_iso);
        let fk = self
            .board
            .get(card_id)
            .and_then(|s| s.iditem.clone())
            .unwrap_or_default();
        self.card_editing = Some(card_id.to_owned());
        self.selected = Some(card_id.to_owned());
        self.focus_desc = true;
        self.desc_buf.clear();
        self.name_buf = self
            .items
            .iter()
            .find(|i| i.id == fk)
            .map(|i| item_name(&self.notes, i))
            .unwrap_or_default();
        self.due_buf = self
            .items
            .iter()
            .find(|i| i.id == fk)
            .and_then(|i| i.duedate.clone())
            .unwrap_or_default();
        self.note_input.clear();
        self.backend.send(Command::ListNotes {
            path: self.path.clone(),
            idfk: fk,
        });
    }

    /// Commits the description of whichever item editor is open and
    /// closes both — the dialog and the card overlay are exclusive.
    fn close_note_editors(&mut self, now_iso: &str) {
        if let Some(item_id) = self.note_editing.take() {
            self.commit_desc(&item_id, now_iso);
        }
        if let Some(card_id) = self.card_editing.take() {
            if let Some(fk) = self.board.get(&card_id).and_then(|s| s.iditem.clone()) {
                self.commit_desc(&fk, now_iso);
            }
        }
        self.journal_editing = None;
    }

    /// Fills the description buffer from the item's type-1 note —
    /// unless the user already typed into it.
    fn fill_desc_buf(&mut self, fk: &str) {
        if self.desc_buf.is_empty() {
            if let Some(d) = self
                .notes
                .get(fk)
                .and_then(|v| {
                    v.iter()
                        .find(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_DESC)
                })
                .cloned()
            {
                self.desc_buf = d.content;
            }
        }
    }

    /// The shared body of both item editors — description field,
    /// notes list, and the new-note input. Returns true when the
    /// description lost focus and should be committed.
    fn item_edit_body(
        &mut self,
        ui: &mut egui::Ui,
        fk: &str,
        notes: &[Note],
        w: f32,
        now_iso: &str,
    ) -> bool {
        // The name is editable — committed on Enter or focus loss.
        ui.weak(tl!("name:"));
        let nresp = ui.add(egui::TextEdit::singleline(&mut self.name_buf).desired_width(w));
        let enter = nresp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if nresp.lost_focus() || enter {
            if let Some(it) = self.items.iter().find(|i| i.id == fk).cloned() {
                let name = self.name_buf.trim().to_owned();
                if !name.is_empty() && name != item_name(&self.notes, &it) {
                    // The item's name lives in the notes table.
                    let ty = item_note_type(&it);
                    let existing = self
                        .notes
                        .get(fk)
                        .and_then(|v| v.iter().find(|n| n.r#type == ty).map(|n| n.id.clone()));
                    if let Some(nid) = existing {
                        self.backend.send(Command::UpdateNote {
                            path: self.path.clone(),
                            id: nid,
                            idfk: it.id,
                            content: name,
                            now: now_iso.to_owned(),
                        });
                    } else {
                        self.backend.send(Command::AddNote {
                            path: self.path.clone(),
                            idfk: it.id,
                            r#type: ty,
                            status: 0,
                            content: name,
                            now: now_iso.to_owned(),
                        });
                    }
                }
            }
        }
        // The due date — a `YYYY-MM-DD` field plus a 📅 picker.
        ui.weak(tl!("due:"));
        ui.horizontal(|ui| {
            let dresp = ui.add(
                egui::TextEdit::singleline(&mut self.due_buf)
                    .desired_width(90.0)
                    .hint_text("YYYY-MM-DD"),
            );
            let commit = dresp.lost_focus()
                || (dresp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if commit {
                let d = self.due_buf.trim().to_owned();
                self.set_due(fk, &d, now_iso);
            }
            if ui.small_button("×").on_hover_text(tl!("clear")).clicked() {
                self.set_due(fk, "", now_iso);
            }
            self.due_picker(ui, fk, now_iso);
        });
        ui.weak(tl!("description:"));
        let resp = ui.add(
            egui::TextEdit::multiline(&mut self.desc_buf)
                .desired_rows(3)
                .desired_width(w),
        );
        if self.focus_desc {
            resp.request_focus();
            self.focus_desc = false;
        }
        let commit = resp.lost_focus();
        ui.separator();
        egui::ScrollArea::vertical()
            .max_height(150.0)
            .show(ui, |ui| {
                for n in notes
                    .iter()
                    .filter(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_NOTE)
                {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::Label::new(format!("• {}", n.content))
                                .selectable(false)
                                .wrap(),
                        );
                        if ui.small_button("×").clicked() {
                            self.backend.send(Command::RemoveNote {
                                path: self.path.clone(),
                                id: n.id.clone(),
                                idfk: n.idfk.clone(),
                            });
                        }
                    });
                }
            });
        let mut add = false;
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::multiline(&mut self.note_input)
                    .desired_rows(2)
                    .desired_width(w - 30.0)
                    .hint_text(tl!("new note…")),
            );
            if ui.small_button("+").clicked() {
                add = true;
            }
        });
        if add && !self.note_input.trim().is_empty() {
            self.backend.send(Command::AddNote {
                path: self.path.clone(),
                idfk: fk.to_owned(),
                r#type: aswb_core::protocol::NOTE_TYPE_NOTE,
                status: 0,
                content: self.note_input.trim().to_owned(),
                now: now_iso.to_owned(),
            });
            self.note_input.clear();
        }
        commit
    }

    /// A canvas click: toggles a checkbox, opens the item card a row
    /// or card belongs to, or selects whatever was hit. `ctrl` turns
    /// a pick into a set toggle; without it the click picks only the
    /// object under the pointer — or nothing, on empty canvas.
    fn canvas_click(&mut self, p: Point, hit_r: f32, ctrl: bool, now_iso: &str) {
        if let Some((item_id, status)) = self.todo_checkbox_at(p) {
            self.backend.send(Command::UpdateItem {
                path: self.path.clone(),
                board_id: self.board.id.clone(),
                id: item_id.clone(),
                status,
                tag: None,
                r#type: None,
                name: None,
                duedate: None,
                now: now_iso.to_owned(),
            });
            if status != 0 {
                self.journal_done(&item_id, now_iso);
            }
        } else if let Some(item_id) = self.todo_row_at(p) {
            // A click on a list row opens that item's dialog beside
            // the list.
            let rect = self
                .board
                .hit_at(p, hit_r)
                .and_then(|id| self.board.get(&id))
                .and_then(|s| s.bounds());
            self.open_item_dialog(&item_id, rect, now_iso);
        } else if let Some(id) = self.board.hit_at(p, hit_r) {
            if ctrl {
                // Ctrl+click toggles the object's membership; the
                // latest pick becomes the primary selection.
                if let Some(i) = self.multi_sel.iter().position(|x| *x == id) {
                    self.multi_sel.remove(i);
                    if self.selected.as_deref() == Some(id.as_str()) {
                        self.selected = self.multi_sel.last().cloned();
                    }
                } else {
                    self.multi_sel.push(id.clone());
                    self.selected = Some(id);
                }
            } else {
                // A plain click picks just that object.
                self.selected = Some(id.clone());
                self.multi_sel = vec![id];
            }
        } else if !ctrl {
            self.selected = None;
            self.multi_sel.clear();
        }
    }

    /// The item row under `p` inside a todo/items list — the whole
    /// row, not just the checkbox. Same layout as `todo_checkbox_at`.
    fn todo_row_at(&self, p: Point) -> Option<String> {
        let id = self.board.hit_at(p, self.view.scale(SELECT_RADIUS))?;
        let s = self.board.get(&id)?;
        if !matches!(s.kind, StrokeKind::Todo | StrokeKind::Items) {
            return None;
        }
        let (min, max) = s.bounds()?;
        if p.x <= min.x + TEXT_PAD || p.x >= max.x - TEXT_PAD {
            return None;
        }
        let ty = if s.kind == StrokeKind::Todo {
            aswb_core::protocol::ITEM_TYPE_TODO
        } else {
            aswb_core::protocol::ITEM_TYPE_ITEMS
        };
        let row_h = FONT_SIZE + 6.0;
        let mut top = min.y + TEXT_PAD + row_h;
        for it in self
            .items
            .iter()
            .filter(|i| i.tag.as_deref() == s.tag.as_deref() && i.r#type == ty)
        {
            if top + row_h > max.y - TEXT_PAD {
                break;
            }
            if p.y >= top && p.y < top + row_h {
                return Some(it.id.clone());
            }
            top += row_h;
        }
        None
    }

    /// Writes the description buffer back as the item's type-1 note —
    /// updating the row if it exists, inserting it if not.
    fn commit_desc(&mut self, idfk: &str, now_iso: &str) {
        let content = self.desc_buf.trim().to_owned();
        if idfk.is_empty() {
            return;
        }
        let existing = self
            .notes
            .get(idfk)
            .and_then(|v| {
                v.iter()
                    .find(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_DESC)
            })
            .cloned();
        match existing {
            Some(d) if d.content != content => {
                self.backend.send(Command::UpdateNote {
                    path: self.path.clone(),
                    id: d.id.clone(),
                    idfk: idfk.to_owned(),
                    content,
                    now: now_iso.to_owned(),
                });
            }
            None if !content.is_empty() => {
                self.backend.send(Command::AddNote {
                    path: self.path.clone(),
                    idfk: idfk.to_owned(),
                    r#type: aswb_core::protocol::NOTE_TYPE_DESC,
                    status: 0,
                    content,
                    now: now_iso.to_owned(),
                });
            }
            _ => {}
        }
    }

    /// The item-card editor over the frame: item name, description,
    /// the note list, and the big new-note input.
    /// The transient item dialog — an egui window keyed to the item
    /// id in `note_editing`. Nothing on the canvas belongs to it.
    fn note_editor(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let Some(item_id) = self.note_editing.clone() else {
            return;
        };
        self.fill_desc_buf(&item_id);
        let notes = self.notes.get(&item_id).cloned().unwrap_or_default();
        let item = self.items.iter().find(|i| i.id == item_id).cloned();
        let mut title = item
            .as_ref()
            .map(|i| item_name(&self.notes, i))
            .unwrap_or_else(|| tl!("item").to_owned());
        // A very long name would widen the window past the screen.
        if title.chars().count() > 40 {
            title = title.chars().take(37).collect::<String>() + "…";
        }
        let mut open = true;
        let mut win = egui::Window::new(title)
            .id(egui::Id::new("item_dialog"))
            .collapsible(false)
            .default_width(300.0)
            .open(&mut open);
        // A fresh open anchors the dialog next to its source; after
        // that the window remembers where the user dragged it.
        if self.focus_desc {
            if let Some((min, max)) = self.note_rect {
                // Beside the source — right if it fits, left otherwise.
                let screen = ui.ctx().screen_rect();
                let w = 300.0f32;
                let right = self.view.screen_pos(origin, max).x + 12.0;
                let left = self.view.screen_pos(origin, min).x - w - 12.0;
                let x = if right + w <= screen.max.x - 4.0 {
                    right
                } else {
                    left.max(screen.min.x + 4.0)
                };
                let top = self.view.screen_pos(origin, min).y;
                let y = top.clamp(
                    screen.min.y + 4.0,
                    (screen.max.y - 360.0).max(screen.min.y + 4.0),
                );
                win = win.current_pos(egui::pos2(x, y));
            }
        }
        win.show(ui.ctx(), |ui| {
            // Todo items keep their checkbox in the dialog.
            if item
                .as_ref()
                .is_some_and(|i| i.r#type == aswb_core::protocol::ITEM_TYPE_TODO)
            {
                let mut done = item.as_ref().is_some_and(|i| i.status != 0);
                if ui.checkbox(&mut done, tl!("done")).changed() {
                    self.backend.send(Command::UpdateItem {
                        path: self.path.clone(),
                        board_id: self.board.id.clone(),
                        id: item_id.clone(),
                        status: i64::from(done),
                        tag: None,
                        r#type: None,
                        name: None,
                        duedate: None,
                        now: now_iso.to_owned(),
                    });
                    if done {
                        self.journal_done(&item_id, now_iso);
                    }
                }
            }
            let commit = self.item_edit_body(ui, &item_id, &notes, 260.0, now_iso);
            if commit {
                self.commit_desc(&item_id, now_iso);
            }
        });
        if !open {
            self.commit_desc(&item_id, now_iso);
            self.note_editing = None;
            self.cal_view = None;
            self.cal_event = None;
            self.cal_editing = None;
        }
    }

    /// The card's own edit mode — an overlay on the card's rect for
    /// the `StrokeKind::Item` in `card_editing`.
    fn card_editor(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let Some(id) = self.card_editing.clone() else {
            return;
        };
        let Some(s) = self.board.get(&id).cloned() else {
            self.card_editing = None;
            self.journal_editing = None;
            return;
        };
        let Some((min, max)) = s.bounds() else {
            return;
        };
        let fk = s.iditem.clone().unwrap_or_default();
        self.fill_desc_buf(&fk);
        let notes = self.notes.get(&fk).cloned().unwrap_or_default();
        let rect = egui::Rect::from_min_max(
            self.view.screen_pos(origin, min),
            self.view.screen_pos(origin, max),
        );
        let vis = self.canvas_rect.map(|c| rect.intersect(c)).unwrap_or(rect);
        // Clicking outside the card commits the description and
        // closes the overlay.
        if ui.ctx().input(|i| {
            i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !rect.contains(p))
        }) {
            self.commit_desc(&fk, now_iso);
            self.card_editing = None;
            self.journal_editing = None;
            return;
        }
        egui::Area::new(egui::Id::new(("card_edit", &id)))
            .order(egui::Order::Foreground)
            .constrain(false)
            .fixed_pos(rect.min)
            .show(ui.ctx(), |ui| {
                ui.set_clip_rect(vis);
                let mut close = false;
                egui::Frame::window(ui.style())
                    .stroke(egui::Stroke::new(
                        1.5f32,
                        ui.visuals().widgets.noninteractive.fg_stroke.color,
                    ))
                    .show(ui, |ui| {
                        ui.set_min_size(rect.size());
                        let item = self
                            .items
                            .iter()
                            .find(|i| Some(&i.id) == s.iditem.as_ref())
                            .cloned();
                        let name = item
                            .as_ref()
                            .map(|i| item_name(&self.notes, i))
                            .unwrap_or_else(|| "item".to_owned());
                        ui.horizontal(|ui| {
                            // Todo items keep their checkbox on the card.
                            if item
                                .as_ref()
                                .is_some_and(|i| i.r#type == aswb_core::protocol::ITEM_TYPE_TODO)
                            {
                                let mut done = item.as_ref().is_some_and(|i| i.status != 0);
                                if ui.checkbox(&mut done, "").changed() {
                                    self.backend.send(Command::UpdateItem {
                                        path: self.path.clone(),
                                        board_id: self.board.id.clone(),
                                        id: fk.clone(),
                                        status: i64::from(done),
                                        tag: None,
                                        r#type: None,
                                        name: None,
                                        duedate: None,
                                        now: now_iso.to_owned(),
                                    });
                                    if done {
                                        self.journal_done(&fk, now_iso);
                                    }
                                }
                            }
                            ui.strong(name);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("✕").clicked() {
                                        close = true;
                                    }
                                },
                            );
                        });
                        let commit =
                            self.item_edit_body(ui, &fk, &notes, rect.width() - 8.0, now_iso);
                        if commit {
                            self.commit_desc(&fk, now_iso);
                        }
                    });
                if close {
                    self.commit_desc(&fk, now_iso);
                    self.card_editing = None;
                    self.journal_editing = None;
                }
            });
    }

    /// The journal's in-place editor — entries and day separators
    /// from `notes` (`type` 2, `idfk` = the stroke id), newest first.
    fn journal_editor(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let Some(id) = self.journal_editing.clone() else {
            return;
        };
        let Some(s) = self.board.get(&id).cloned() else {
            self.journal_editing = None;
            return;
        };
        let Some((min, max)) = s.bounds() else {
            return;
        };
        let notes = journal_entries(self.notes.get(&id).cloned().unwrap_or_default().as_slice());
        let rect = egui::Rect::from_min_max(
            self.view.screen_pos(origin, min),
            self.view.screen_pos(origin, max),
        );
        let vis = self.canvas_rect.map(|c| rect.intersect(c)).unwrap_or(rect);
        if ui.ctx().input(|i| {
            i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !rect.contains(p))
        }) {
            self.journal_editing = None;
            return;
        }
        egui::Area::new(egui::Id::new(("journal", &id)))
            .order(egui::Order::Foreground)
            .constrain(false)
            .fixed_pos(rect.min)
            .show(ui.ctx(), |ui| {
                ui.set_clip_rect(vis);
                let mut close = false;
                egui::Frame::window(ui.style())
                    .stroke(egui::Stroke::new(
                        1.5f32,
                        ui.visuals().widgets.noninteractive.fg_stroke.color,
                    ))
                    .show(ui, |ui| {
                        ui.set_min_size(rect.size());
                        ui.horizontal(|ui| {
                            ui.strong(tl!("journal"));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("✕").clicked() {
                                        close = true;
                                    }
                                },
                            );
                        });
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .max_height((rect.height() - 80.0).max(40.0))
                            .show(ui, |ui| {
                                for n in &notes {
                                    if n.status == 1 {
                                        ui.weak(format!("— {} —", fmt_day(&n.content)));
                                    } else {
                                        ui.horizontal(|ui| {
                                            // The grip drags the entry
                                            // onto a todo/items list —
                                            // its text clones there.
                                            let grip = ui.add(
                                                egui::Label::new("==")
                                                    .sense(egui::Sense::drag())
                                                    .selectable(false),
                                            );
                                            if grip.drag_started() || grip.dragged() {
                                                self.drag_journal =
                                                    Some((n.id.clone(), n.content.clone()));
                                            }
                                            ui.add(
                                                egui::Label::new(format!("• {}", n.content))
                                                    .selectable(false)
                                                    .wrap(),
                                            );
                                            if ui.small_button("×").clicked() {
                                                self.backend.send(Command::RemoveNote {
                                                    path: self.path.clone(),
                                                    id: n.id.clone(),
                                                    idfk: n.idfk.clone(),
                                                });
                                            }
                                        });
                                        if let Some(stamp) = note_stamp(n) {
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Min),
                                                |ui| {
                                                    ui.weak(stamp);
                                                },
                                            );
                                        }
                                    }
                                }
                            });
                    });
                if close {
                    self.journal_editing = None;
                }
            });
        // While an entry is in flight, ghost its text at the pointer.
        if let Some((_, content)) = self.drag_journal.as_ref() {
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                let painter = ui.ctx().debug_painter();
                let galley = painter.layout_no_wrap(
                    content.clone(),
                    egui::FontId::default(),
                    egui::Color32::BLACK,
                );
                let r = egui::Rect::from_min_size(p + egui::vec2(14.0, 14.0), galley.size())
                    .expand(4.0);
                painter.rect_filled(r, 4.0, egui::Color32::from_white_alpha(230));
                painter.rect_stroke(
                    r,
                    4.0,
                    egui::Stroke::new(1.0_f32, egui::Color32::GRAY),
                    egui::StrokeKind::Outside,
                );
                painter.galley(r.min + egui::vec2(4.0, 4.0), galley, egui::Color32::BLACK);
            }
        }
        // A released entry clones its text into the list it lands on.
        if self.drag_journal.is_some() && ui.input(|i| i.pointer.any_released()) {
            if let Some((_, content)) = self.drag_journal.take() {
                let now = ui.ctx().input(|i| i.time);
                let p = ui.input(|i| i.pointer.interact_pos()).unwrap_or_default();
                if !rect.contains(p) {
                    let p = self.view.canvas_pos(origin, p);
                    let target = self
                        .board
                        .hit_at(p, self.view.scale(SELECT_RADIUS))
                        .filter(|hit| hit != &id)
                        .and_then(|hit| self.board.get(&hit));
                    match target {
                        Some(t) if !matches!(t.kind, StrokeKind::Todo | StrokeKind::Items) => {
                            self.status =
                                Some((tl!("not a todo list").to_owned(), now + STATUS_SECS));
                        }
                        Some(t) if t.tag.is_none() => {
                            self.status = Some((
                                tl!("the target list has no tag").to_owned(),
                                now + STATUS_SECS,
                            ));
                        }
                        Some(t) => {
                            // Same split as a new item — the name
                            // text goes into a note.
                            let id = aswb_core::new_id();
                            self.backend.send(Command::AddItem {
                                path: self.path.clone(),
                                board_id: self.board.id.clone(),
                                id: Some(id.clone()),
                                name: String::new(),
                                tag: t.tag.clone().unwrap_or_default(),
                                // The clone takes the target list's kind.
                                r#type: if t.kind == StrokeKind::Items {
                                    aswb_core::protocol::ITEM_TYPE_ITEMS
                                } else {
                                    aswb_core::protocol::ITEM_TYPE_TODO
                                },
                                now: now_iso.to_owned(),
                            });
                            self.backend.send(Command::AddNote {
                                path: self.path.clone(),
                                idfk: id,
                                r#type: if t.kind == StrokeKind::Items {
                                    aswb_core::protocol::NOTE_TYPE_ITEM
                                } else {
                                    aswb_core::protocol::NOTE_TYPE_TODO
                                },
                                status: 0,
                                content,
                                now: now_iso.to_owned(),
                            });
                            self.status = Some((tl!("copied").to_owned(), now + STATUS_SECS));
                        }
                        None => {}
                    }
                }
            }
        }
    }

    /// Selection keys: Escape drops it, Delete removes it, Insert
    /// grows a mind-map node — never while a field owns the keyboard.
    fn selection_keys(&mut self, ctx: &egui::Context, now_iso: &str) {
        if self.settings.tool != Tool::Select || ctx.wants_keyboard_input() {
            return;
        }
        let (escape, delete) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Delete)
                    || i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace),
            )
        });
        // Scan the raw events: Insert → child, Ctrl+Enter → sibling.
        let (mut insert, mut sibling) = (false, false);
        ctx.input(|i| {
            for e in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = e
                {
                    match (key, modifiers.ctrl) {
                        (egui::Key::Insert, false) => insert = true,
                        (egui::Key::Enter, true) => sibling = true,
                        _ => {}
                    }
                }
            }
        });
        if insert || sibling {
            // Insert on a mind-map node spawns a linked child;
            // Ctrl+Enter a sibling under the same parent.
            if let Some(id) = self.selected.clone() {
                if self
                    .board
                    .get(&id)
                    .is_some_and(|s| s.kind == StrokeKind::MindMap)
                {
                    if sibling {
                        self.spawn_mindmap_sibling(&id, ctx.input(|i| i.time), now_iso);
                    } else {
                        self.spawn_mindmap_child(&id, ctx.input(|i| i.time), now_iso);
                    }
                }
            }
        }
        // Cursor keys walk the mind map: ← parent, → first child,
        // ↑/↓ siblings in creation order.
        let nav = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
            )
        });
        if nav != (false, false, false, false) {
            if let Some(id) = self.selected.clone() {
                if self
                    .board
                    .get(&id)
                    .is_some_and(|s| s.kind == StrokeKind::MindMap)
                {
                    self.mindmap_nav(&id, nav);
                }
            }
        }
        if escape {
            self.selected = None;
            self.multi_sel.clear();
            self.todo_editing = None;
            self.note_editing = None;
            self.cal_view = None;
            self.cal_event = None;
            self.cal_editing = None;
            self.card_editing = None;
            self.journal_editing = None;
            self.drag_item = None;
            self.drag_journal = None;
        }
        if delete {
            if let Some(id) = self.selected.take() {
                self.board.remove(&id);
            }
        }
    }

    /// Every stroke drawn kind-aware — the editor stands in for the
    /// frame being edited so its text isn't doubled.
    fn draw_strokes(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        origin: egui::Pos2,
        now_iso: &str,
    ) {
        // Rearranged strokes slide to their spot over ~300ms.
        let now = ui.ctx().input(|i| i.time);
        self.anim.retain(|_, (_, t0)| now - *t0 < 0.35);
        if !self.anim.is_empty() {
            ui.ctx().request_repaint();
        }
        for s in &self.board.strokes {
            if self.preview.as_ref().is_some_and(|p| p.id == s.id) || self.is_editing(&s.id) {
                continue;
            }
            // An animated stroke draws shifted back toward its old
            // spot — its data is already final.
            let s_anim;
            let s = if let Some((dy, t0)) = self.anim.get(&s.id) {
                let k = ((now - t0) / 0.3).clamp(0.0, 1.0) as f32;
                let k = 1.0 - (1.0 - k) * (1.0 - k) * (1.0 - k);
                let mut c = s.clone();
                for pt in &mut c.points {
                    pt.y += -dy * (1.0 - k);
                }
                s_anim = c;
                &s_anim
            } else {
                s
            };
            if s.kind == StrokeKind::Image {
                draw_image(ui.ctx(), painter, s, self.view, origin, &mut self.textures);
            } else if matches!(s.kind, StrokeKind::Todo | StrokeKind::Items) {
                draw_todo(
                    painter,
                    Lookup {
                        notes: &self.notes,
                        items: &self.items,
                        tags: &self.tag_list,
                    },
                    s,
                    self.view,
                    origin,
                    self.todo_editing.as_deref() != Some(s.id.as_str()),
                );
            } else if s.kind == StrokeKind::Item {
                draw_note(painter, &self.items, &self.notes, s, self.view, origin);
            } else if s.kind == StrokeKind::Journal {
                draw_journal(painter, &self.notes, s, self.view, origin);
            } else if s.kind == StrokeKind::MindMap {
                draw_mindmap(painter, &self.board, &self.notes, s, self.view, origin);
            } else if s.kind == StrokeKind::Text {
                draw_text(painter, &self.notes, s, self.view, origin);
            } else if s.kind == StrokeKind::Clock {
                // Tick once a second while a clock is on the board.
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(1));
                draw_clock(painter, s, self.view, origin, now_iso);
            } else {
                draw_stroke(painter, s, self.view, origin);
            }
        }
    }

    /// Pushes every stroke overlapping the `w`×`h` rect at `p` down
    /// past it — mind-map nodes take their `tag`-linked descendants
    /// along. `except` is the anchor that must not move.
    fn make_spot(&mut self, p: Point, w: f32, h: f32, except: &str, t: f64, now_iso: &str) {
        let bottom = p.y + h + 8.0;
        let mut moves: std::collections::HashMap<String, f32> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.id != except)
            .filter_map(|s| {
                let (min, max) = s.bounds()?;
                let hit = p.x < max.x + 8.0
                    && p.x + w > min.x - 8.0
                    && p.y < max.y + 8.0
                    && p.y + h > min.y - 8.0;
                hit.then(|| (s.id.clone(), bottom - min.y))
            })
            .collect();
        // Cascade: a pushed node can land on others — push those too
        // (with their subtrees), downward only, until nothing overlaps.
        for _ in 0..16 {
            let mut added = false;
            // A pushed parent's whole subtree moves with it.
            for s in &self.board.strokes {
                if let Some(pid) = s.tag.as_deref() {
                    if let Some(&dy) = moves.get(pid) {
                        if !moves.contains_key(&s.id) {
                            moves.insert(s.id.clone(), dy);
                            added = true;
                        }
                    }
                }
            }
            // Anything under a moved stroke's new rect joins it.
            for s in &self.board.strokes {
                if s.id == except {
                    continue;
                }
                let Some((smin, smax)) = s.bounds() else {
                    continue;
                };
                let sdy = moves.get(&s.id).copied().unwrap_or(0.0);
                let mut need = sdy;
                for s2 in &self.board.strokes {
                    if s2.id == s.id {
                        continue;
                    }
                    let Some(&mdy) = moves.get(&s2.id) else {
                        continue;
                    };
                    let Some((mmin, mmax)) = s2.bounds() else {
                        continue;
                    };
                    let (my0, my1) = (mmin.y + mdy, mmax.y + mdy);
                    let hit = smin.x < mmax.x + 8.0
                        && smax.x > mmin.x - 8.0
                        && smin.y + sdy >= my0 - 4.0
                        && smin.y + sdy < my1 + 8.0;
                    if hit {
                        need = need.max(my1 + 8.0 - smin.y);
                    }
                }
                if need > sdy {
                    moves.insert(s.id.clone(), need);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        for (id, dy) in moves {
            if let Some(mut s) = self.board.get(&id).cloned() {
                for pt in &mut s.points {
                    pt.y += dy;
                }
                self.replace_touched(s, now_iso);
                // The stroke draws sliding up from its old spot.
                self.anim.insert(id, (dy, t));
            }
        }
    }

    /// Moves the selection through a mind map — `(up, down, left,
    /// right)` → prev/next sibling, parent, first child.
    fn mindmap_nav(&mut self, id: &str, nav: (bool, bool, bool, bool)) {
        let (up, _, left, right) = nav;
        let Some(node) = self.board.get(id).cloned() else {
            return;
        };
        let to = if left {
            node.tag.clone()
        } else if right {
            // The first child by vertical position.
            self.board
                .strokes
                .iter()
                .filter(|s| s.kind == StrokeKind::MindMap && s.tag.as_deref() == Some(id))
                .filter_map(|s| s.bounds().map(|b| (s.id.clone(), b.0.y)))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
        } else {
            // The nearest node above/below — a sibling isn't required.
            let Some((nmin, nmax)) = node.bounds() else {
                return;
            };
            let (cx, cy) = ((nmin.x + nmax.x) / 2.0, (nmin.y + nmax.y) / 2.0);
            self.board
                .strokes
                .iter()
                .filter(|s| s.kind == StrokeKind::MindMap && s.id != id)
                .filter_map(|s| {
                    s.bounds()
                        .map(|b| (s.id.clone(), (b.0.x + b.1.x) / 2.0, (b.0.y + b.1.y) / 2.0))
                })
                .filter(|(_, _, y)| if up { *y < cy - 1.0 } else { *y > cy + 1.0 })
                .min_by(|a, b| {
                    // Nearest vertically, tie-broken by alignment.
                    let da = (a.2 - cy).abs() + (a.1 - cx).abs() * 0.25;
                    let db = (b.2 - cy).abs() + (b.1 - cx).abs() * 0.25;
                    da.total_cmp(&db)
                })
                .map(|(i, _, _)| i)
        };
        if let Some(t) = to {
            self.selected = Some(t);
        }
    }

    /// Creates a mind-map child node to the right of `parent_id`,
    /// linked through `tag`, and starts editing its label.
    fn spawn_mindmap_child(&mut self, parent_id: &str, t: f64, now_iso: &str) {
        let Some(parent) = self.board.get(parent_id).cloned() else {
            return;
        };
        let Some((pmin, pmax)) = parent.bounds() else {
            return;
        };
        let p = Point {
            x: pmax.x + 40.0,
            y: (pmin.y + pmax.y) / 2.0 - 30.0,
        };
        self.make_spot(p, 160.0, 60.0, parent_id, t, now_iso);
        let mut c = Stroke {
            id: aswb_core::new_id(),
            kind: StrokeKind::MindMap,
            points: board::shape_points(
                StrokeKind::MindMap,
                p,
                Point {
                    x: p.x + 160.0,
                    y: p.y + 60.0,
                },
            ),
            color: parent.color,
            tag: Some(parent_id.to_owned()),
            ..Stroke::default()
        };
        if !now_iso.is_empty() {
            c.created_on = Some(now_iso.to_owned());
            c.modified_on = Some(now_iso.to_owned());
        }
        let id = self.board.add(c);
        self.selected = Some(id.clone());
        self.editing = Some((id, String::new()));
        self.focus_editor = true;
        self.settings.tool = Tool::Select;
    }

    /// Creates a sibling node under `node_id`'s parent (the same
    /// `tag`), placed below it, and starts editing its label.
    fn spawn_mindmap_sibling(&mut self, node_id: &str, t: f64, now_iso: &str) {
        let Some(node) = self.board.get(node_id).cloned() else {
            return;
        };
        let Some((min, max)) = node.bounds() else {
            return;
        };
        let p = Point {
            x: min.x,
            y: max.y + 20.0,
        };
        self.make_spot(p, max.x - min.x, max.y - min.y, node_id, t, now_iso);
        let mut c = Stroke {
            id: aswb_core::new_id(),
            kind: StrokeKind::MindMap,
            points: board::shape_points(
                StrokeKind::MindMap,
                p,
                Point {
                    x: p.x + (max.x - min.x),
                    y: p.y + (max.y - min.y),
                },
            ),
            color: node.color,
            tag: node.tag.clone(),
            ..Stroke::default()
        };
        if !now_iso.is_empty() {
            c.created_on = Some(now_iso.to_owned());
            c.modified_on = Some(now_iso.to_owned());
        }
        let id = self.board.add(c);
        self.selected = Some(id.clone());
        self.editing = Some((id, String::new()));
        self.focus_editor = true;
        self.settings.tool = Tool::Select;
    }

    /// The calendar objects: a month grid in the frame, below it the
    /// todo items due on the picked day.
    fn calendar_widgets(&mut self, ui: &mut egui::Ui, origin: egui::Pos2) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Calendar)
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        for (id, rect, vis) in jobs {
            egui::Area::new(egui::Id::new(("calendar", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(rect.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_width(rect.width());
                    ui.set_clip_rect(vis);
                    // Double-click toggles edit mode; a click
                    // outside the frame leaves it.
                    let (dbl, click, press_pos) = ui.ctx().input(|i| {
                        (
                            i.pointer
                                .button_double_clicked(egui::PointerButton::Primary),
                            i.pointer.any_click(),
                            i.pointer.interact_pos(),
                        )
                    });
                    if dbl && press_pos.is_some_and(|p| vis.contains(p)) {
                        if self.cal_editing.as_deref() == Some(id.as_str()) {
                            self.cal_editing = None;
                        } else {
                            self.cal_editing = Some(id.clone());
                            self.selected = Some(id.clone());
                        }
                    } else if self.cal_editing.as_deref() == Some(id.as_str())
                        && click
                        && press_pos.is_some_and(|p| !rect.contains(p))
                    {
                        self.cal_editing = None;
                    }
                    let editing = self.cal_editing.as_deref() == Some(id.as_str());
                    let today = jiff::Zoned::now().date();
                    let (mut y, mut m) = self
                        .cal_months
                        .get(&id)
                        .copied()
                        .unwrap_or((today.year(), today.month()));
                    let sel = self.cal_days.get(&id).copied();
                    ui.horizontal(|ui| {
                        if ui.small_button("‹").clicked() {
                            if m == 1 {
                                m = 12;
                                y -= 1;
                            } else {
                                m -= 1;
                            }
                        }
                        ui.strong(format!("{y:04}-{m:02}"));
                        if ui.small_button("›").clicked() {
                            if m == 12 {
                                m = 1;
                                y += 1;
                            } else {
                                m += 1;
                            }
                        }
                        // `+` — an event on the picked day.
                        if ui
                            .add_enabled(sel.is_some(), egui::Button::new("+").small())
                            .clicked()
                        {
                            if let Some(d) = sel {
                                let iso = format!("{y:04}-{m:02}-{d:02}");
                                self.cal_event = Some((id.clone(), iso));
                                self.event_buf.clear();
                                self.event_time_buf.clear();
                                self.focus_event = true;
                            }
                        }
                    });
                    self.cal_months.insert(id.clone(), (y, m));
                    let Ok(first) = jiff::civil::Date::new(y, m, 1) else {
                        return;
                    };
                    let off = first.weekday().to_monday_zero_offset() as usize;
                    let days = first.days_in_month();
                    ui.horizontal(|ui| {
                        for wd in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"] {
                            ui.weak(wd);
                        }
                    });
                    let mut picked = None;
                    let mut day = 1i8;
                    for w in 0..6 {
                        if day > days {
                            break;
                        }
                        ui.horizontal(|ui| {
                            for wd in 0..7usize {
                                if (w == 0 && wd < off) || day > days {
                                    ui.label("   ");
                                } else {
                                    let iso = format!("{y:04}-{m:02}-{day:02}");
                                    let has = self.items.iter().any(|i| {
                                        i.duedate.as_deref().is_some_and(|d| due_day(d) == iso)
                                    });
                                    let is_today = y == today.year()
                                        && m == today.month()
                                        && day == today.day();
                                    let t = egui::RichText::new(format!("{day:2}"));
                                    let t = if is_today {
                                        t.color(egui::Color32::from_rgb(240, 64, 48)).strong()
                                    } else if has {
                                        t.color(egui::Color32::from_rgb(64, 140, 255))
                                    } else {
                                        t
                                    };
                                    let b = egui::Button::new(t).frame(false);
                                    let r = ui.add(if sel == Some(day) {
                                        b.selected(true)
                                    } else {
                                        b
                                    });
                                    if r.clicked() {
                                        picked = Some(day);
                                    }
                                    day += 1;
                                }
                            }
                        });
                    }
                    if let Some(d) = picked {
                        self.cal_days.insert(id.clone(), d);
                    }
                    // The picked day's todo items, below the grid.
                    ui.separator();
                    if let Some(d) = self.cal_days.get(&id).copied() {
                        let iso = format!("{y:04}-{m:02}-{d:02}");
                        let mut rows: Vec<(String, String, String, bool)> = self
                            .items
                            .iter()
                            .filter(|i| i.duedate.as_deref().is_some_and(|d| due_day(d) == iso))
                            .map(|i| {
                                let due = i.duedate.clone().unwrap_or_default();
                                // Timed events show their `HH:MM`
                                // before the name.
                                let label = match due.get(11..).map(str::trim) {
                                    Some(t) if !t.is_empty() => {
                                        format!("{t} {}", item_name(&self.notes, i))
                                    }
                                    _ => item_name(&self.notes, i),
                                };
                                (
                                    i.id.clone(),
                                    due,
                                    label,
                                    i.r#type == aswb_core::protocol::ITEM_TYPE_EVENT,
                                )
                            })
                            .collect();
                        rows.sort_by(|a, b| a.1.cmp(&b.1).then(a.2.cmp(&b.2)));
                        for (iid, _due, n, is_event) in rows {
                            if editing {
                                ui.horizontal(|ui| {
                                    if is_event {
                                        if ui.small_button("×").clicked() {
                                            self.backend.send(Command::RemoveItem {
                                                path: self.path.clone(),
                                                board_id: self.board.id.clone(),
                                                id: iid.clone(),
                                            });
                                        }
                                    } else {
                                        // Todos and bullets aren't
                                        // removable here — indent
                                        // their names to match.
                                        ui.add_space(18.0);
                                    }
                                    if ui.selectable_label(false, n).clicked() {
                                        self.cal_view = Some(iid);
                                    }
                                });
                            } else if ui.selectable_label(false, n).clicked() {
                                // A click opens the item's readonly view.
                                self.cal_view = Some(iid);
                            }
                        }
                    } else {
                        ui.weak(tl!("pick a day"));
                    }
                });
        }
    }

    /// The upcoming objects: every item due from two days ago
    /// onward — past-due names strikethrough, a row opens its
    /// readonly view.
    fn upcoming_widgets(&mut self, ui: &mut egui::Ui, origin: egui::Pos2) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Upcoming)
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let today = jiff::Zoned::now().date();
        let Ok(cutoff) = today.checked_sub(jiff::Span::new().days(2)) else {
            return;
        };
        let (today_s, cutoff_s) = (today.to_string(), cutoff.to_string());
        for (id, rect, vis) in jobs {
            // Due from `cutoff` through the future — ISO strings
            // order chronologically.
            let mut rows: Vec<(String, String, bool)> = self
                .items
                .iter()
                .filter(|i| i.duedate.as_deref().is_some_and(|d| d >= cutoff_s.as_str()))
                .map(|i| {
                    let list = i
                        .tag
                        .as_deref()
                        .and_then(|tag| self.tag_list.iter().find(|t| t.id == tag))
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    let n = if list.is_empty() {
                        format!(
                            "{} - {}",
                            i.duedate.as_deref().unwrap_or(""),
                            item_name(&self.notes, i)
                        )
                    } else {
                        format!(
                            "{} - {list}:{}",
                            i.duedate.as_deref().unwrap_or(""),
                            item_name(&self.notes, i)
                        )
                    };
                    (
                        i.id.clone(),
                        n,
                        i.duedate.as_deref().unwrap_or("") < today_s.as_str(),
                    )
                })
                .collect();
            rows.sort_by(|a, b| {
                let da = self
                    .items
                    .iter()
                    .find(|i| i.id == a.0)
                    .and_then(|i| i.duedate.clone());
                let db = self
                    .items
                    .iter()
                    .find(|i| i.id == b.0)
                    .and_then(|i| i.duedate.clone());
                da.cmp(&db).then(a.1.cmp(&b.1))
            });
            egui::Area::new(egui::Id::new(("upcoming", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(rect.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_width(rect.width());
                    ui.set_clip_rect(vis);
                    ui.strong(tl!("upcoming"));
                    ui.separator();
                    // The wheel pans the canvas — the list scrolls
                    // via its bar only.
                    egui::ScrollArea::vertical()
                        .scroll_source(egui::containers::scroll_area::ScrollSource {
                            mouse_wheel: false,
                            ..Default::default()
                        })
                        .show(ui, |ui| {
                            for (iid, n, late) in &rows {
                                let t = if *late {
                                    egui::RichText::new(n).strikethrough()
                                } else {
                                    egui::RichText::new(n)
                                };
                                if ui.selectable_label(false, t).clicked() {
                                    self.cal_view = Some(iid.clone());
                                }
                            }
                        });
                });
        }
    }

    /// The timer objects: an elapsed readout and a Start/Stop
    /// button — repaints once a second while any runs.
    fn timer_widgets(&mut self, ui: &mut egui::Ui, origin: egui::Pos2) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Timer)
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let now = ui.ctx().input(|i| i.time);
        for (id, rect, vis) in jobs {
            let running = self.timer_start.get(&id).copied();
            if running.is_some() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(500));
            }
            let elapsed = running.map(|t0| (now - t0).max(0.0)).unwrap_or(0.0);
            let secs = elapsed.floor() as u64;
            let text = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
            egui::Area::new(egui::Id::new(("timer", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(rect.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_width(rect.width());
                    ui.set_clip_rect(vis);
                    // Rough vertical centering — a bounded layout, not
                    // centered_and_justified which eats the window.
                    ui.add_space((rect.height() - 64.0).max(4.0) / 2.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            ui.heading(&text);
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            let label = if running.is_some() {
                                tl!("stop")
                            } else {
                                tl!("start")
                            };
                            if ui.button(label).clicked() {
                                if running.is_some() {
                                    self.timer_start.remove(&id);
                                } else {
                                    self.timer_start.insert(id.clone(), now);
                                }
                            }
                        });
                    });
                });
        }
    }

    /// A Windows toast for the finished countdown — off-thread, and
    /// a no-op on other platforms.
    fn toast_notify() {
        #[cfg(windows)]
        std::thread::spawn(|| {
            let _ = winrt_notification::Toast::new(winrt_notification::Toast::POWERSHELL_APP_ID)
                .title("A Silly Whiteboard")
                .text1("countdown done")
                .show();
        });
    }

    /// The clock objects: the digital face plus an optional alarm —
    /// a `HH:MM` field + set button at the frame's bottom, `AL hh:mm`
    /// while armed, chime + toast when local time reaches it.
    fn clock_widgets(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Clock)
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        // Local seconds-of-day out of `now_iso` ("YYYY-MM-DDThh:mm:ss").
        let now_secs = now_iso
            .get(11..19)
            .and_then(|t| {
                let p: Vec<f64> = t
                    .split(':')
                    .map(|x| x.parse().ok())
                    .collect::<Option<_>>()?;
                match p.as_slice() {
                    [h, m, s] => Some(h * 3600.0 + m * 60.0 + s),
                    _ => None,
                }
            })
            .unwrap_or(0.0);
        for (id, rect, vis) in jobs {
            let armed = self.alarm_arm.get(&id).copied();
            if armed.is_some() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(500));
            }
            if armed.is_some_and(|t| now_secs >= t) {
                self.alarm_arm.remove(&id);
                Self::chime();
                Self::toast_notify();
                self.status = Some((
                    tl!("alarm!").to_owned(),
                    ui.ctx().input(|i| i.time) + STATUS_SECS,
                ));
            }
            let armed = self.alarm_arm.get(&id).copied();
            // The alarm strip along the clock's bottom edge.
            let strip = egui::Rect::from_min_max(
                egui::pos2(rect.min.x + 4.0, rect.max.y - 26.0),
                rect.max - egui::vec2(4.0, 4.0),
            );
            if !strip.is_positive() {
                continue;
            }
            egui::Area::new(egui::Id::new(("clock_alarm", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(strip.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(strip.size());
                    ui.set_clip_rect(vis);
                    ui.horizontal(|ui| {
                        if let Some(t) = armed {
                            let (h, m) = ((t / 3600.0) as u64, (t / 60.0 % 60.0) as u64);
                            ui.weak(format!("AL {h:02}:{m:02}"));
                        } else {
                            let buf = self
                                .alarm_buf
                                .entry(id.clone())
                                .or_insert_with(|| "06:30".to_owned());
                            ui.add(
                                egui::TextEdit::singleline(buf)
                                    .desired_width(48.0)
                                    .hint_text("HH:MM"),
                            );
                        }
                        let label = if armed.is_some() {
                            tl!("off")
                        } else {
                            tl!("set")
                        };
                        if ui.small_button(label).clicked() {
                            if armed.is_some() {
                                self.alarm_arm.remove(&id);
                            } else if let Some(t) = self.alarm_buf.get(&id).and_then(|s| {
                                let p: Vec<f64> = s
                                    .trim()
                                    .split(':')
                                    .map(|x| x.parse().ok())
                                    .collect::<Option<_>>()?;
                                match p.as_slice() {
                                    [h, m] => Some(h * 3600.0 + m * 60.0),
                                    _ => None,
                                }
                            }) {
                                self.alarm_arm.insert(id.clone(), t);
                            }
                        }
                    });
                });
        }
    }

    /// The pomodoro objects: work/break countdowns — start pauses,
    /// a zero chimes + toasts, and `auto` chains the phases. `w`/`b`
    /// are the two durations in minutes.
    fn pomodoro_widgets(&mut self, ui: &mut egui::Ui, origin: egui::Pos2) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Pomodoro)
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let now = ui.ctx().input(|i| i.time);
        for (id, rect, vis) in jobs {
            let run = self.pomo_run.get(&id).copied();
            if run.is_some_and(|(_, _, _, p)| p.is_none()) {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(500));
            }
            // A finished phase: chime + toast, then chain or wait.
            let done = run.filter(|(t0, dur, _, p)| p.is_none() && now - t0 >= *dur);
            if let Some((_, _, work, _)) = done {
                self.pomo_run.remove(&id);
                Self::chime();
                Self::toast_notify();
                self.status = Some((
                    tl!("pomodoro done").to_owned(),
                    ui.ctx().input(|i| i.time) + STATUS_SECS,
                ));
                let next = !work;
                self.pomo_next.insert(id.clone(), next);
                if self.pomo_auto.get(&id).copied().unwrap_or(false) {
                    let dur = self.pomo_secs(&id, next);
                    self.pomo_run.insert(id.clone(), (now, dur, next, None));
                }
            }
            let run = self.pomo_run.get(&id).copied();
            let next_work = self.pomo_next.get(&id).copied().unwrap_or(true);
            let (phase, secs) = match run {
                Some((t0, dur, work, p)) => {
                    let left = p.unwrap_or_else(|| (dur - (now - t0)).max(0.0));
                    (work, left)
                }
                None => (next_work, self.pomo_secs(&id, next_work)),
            };
            let text = format!(
                "{} {:02}:{:02}",
                if phase { "work" } else { "break" },
                secs.floor() as u64 / 60,
                secs.floor() as u64 % 60
            );
            egui::Area::new(egui::Id::new(("pomodoro", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(rect.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_width(rect.width());
                    ui.set_clip_rect(vis);
                    // The top-right row — ⚙ rightmost, reset beside
                    // it; ⚙ toggles the settings strip, reset drops
                    // back to the work phase.
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("⚙").clicked() {
                                let s = self.pomo_set.get(&id).copied().unwrap_or(false);
                                self.pomo_set.insert(id.clone(), !s);
                            }
                            if ui.small_button(tl!("reset")).clicked() {
                                self.pomo_run.remove(&id);
                                self.pomo_next.insert(id.clone(), true);
                            }
                        });
                    });
                    ui.add_space((rect.height() - 120.0).max(4.0) / 2.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            ui.heading(&text);
                        });
                    });
                    // Durations + auto — editable while stopped and
                    // toggled open via ⚙.
                    if run.is_none() && self.pomo_set.get(&id).copied().unwrap_or(false) {
                        ui.horizontal(|ui| {
                            ui.weak(tl!("work"));
                            ui.add(
                                egui::TextEdit::singleline(
                                    self.pomo_w
                                        .entry(id.clone())
                                        .or_insert_with(|| "25".to_owned()),
                                )
                                .desired_width(26.0),
                            );
                            ui.weak(tl!("break"));
                            ui.add(
                                egui::TextEdit::singleline(
                                    self.pomo_b
                                        .entry(id.clone())
                                        .or_insert_with(|| "5".to_owned()),
                                )
                                .desired_width(26.0),
                            );
                            let mut auto = self.pomo_auto.get(&id).copied().unwrap_or(false);
                            if ui.checkbox(&mut auto, tl!("auto")).changed() {
                                self.pomo_auto.insert(id.clone(), auto);
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            let label = match run {
                                Some((_, _, _, Some(_))) => tl!("resume"),
                                Some(_) => tl!("pause"),
                                None => tl!("start"),
                            };
                            if ui.button(label).clicked() {
                                match run {
                                    Some((_, dur, work, Some(left))) => {
                                        self.pomo_run.insert(
                                            id.clone(),
                                            (now - (dur - left), dur, work, None),
                                        );
                                    }
                                    Some((t0, dur, work, None)) => {
                                        self.pomo_run.insert(
                                            id.clone(),
                                            (t0, dur, work, Some(dur - (now - t0))),
                                        );
                                    }
                                    None => {
                                        let dur = self.pomo_secs(&id, next_work);
                                        self.pomo_run
                                            .insert(id.clone(), (now, dur, next_work, None));
                                    }
                                }
                            }
                        });
                    });
                });
        }
    }

    /// A pomodoro duration — work or break minutes → seconds.
    fn pomo_secs(&self, id: &str, work: bool) -> f64 {
        let buf = if work { &self.pomo_w } else { &self.pomo_b };
        buf.get(id)
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(if work { 25.0 } else { 5.0 })
            .max(0.0)
            * 60.0
    }

    /// The countdown's zero chime — two sine tones off-thread so the
    /// UI doesn't stall; silent when no output device is around.
    fn chime() {
        std::thread::spawn(|| {
            use rodio::Source;
            let Ok(stream) = rodio::stream::OutputStreamBuilder::open_default_stream() else {
                return;
            };
            let sink = rodio::Sink::connect_new(stream.mixer());
            sink.append(rodio::source::SineWave::new(880.0).amplify(0.25));
            std::thread::sleep(std::time::Duration::from_millis(450));
            let sink2 = rodio::Sink::connect_new(stream.mixer());
            sink2.append(rodio::source::SineWave::new(1175.0).amplify(0.25));
            std::thread::sleep(std::time::Duration::from_millis(300));
        });
    }

    /// Seconds from a `MM:SS`, `HH:MM:SS` or plain-seconds field.
    fn parse_secs(s: &str) -> Option<f64> {
        let parts: Vec<f64> = s
            .trim()
            .split(':')
            .map(|p| p.trim().parse().ok())
            .collect::<Option<_>>()?;
        match parts.as_slice() {
            [s] => Some(*s),
            [m, s] => Some(m * 60.0 + s),
            [h, m, s] => Some(h * 3600.0 + m * 60.0 + s),
            _ => None,
        }
    }

    /// The countdown objects: a `MM:SS` field to set the duration,
    /// a readout, and a Start/Stop button — zero reports done.
    fn countdown_widgets(&mut self, ui: &mut egui::Ui, origin: egui::Pos2) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| s.kind == StrokeKind::Countdown)
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let now = ui.ctx().input(|i| i.time);
        for (id, rect, vis) in jobs {
            let run = self.count_start.get(&id).copied();
            if run.is_some() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(500));
            }
            let remaining = run.map(|(t0, dur)| (dur - (now - t0)).max(0.0));
            if remaining == Some(0.0) {
                // Zero reached — the countdown stops, chimes, toasts
                // and reports.
                self.count_start.remove(&id);
                Self::chime();
                Self::toast_notify();
                self.status = Some((
                    tl!("countdown done").to_owned(),
                    ui.ctx().input(|i| i.time) + STATUS_SECS,
                ));
            }
            let text = remaining
                .map(|s| {
                    let s = s.floor() as u64;
                    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
                })
                .or_else(|| {
                    Self::parse_secs(self.count_buf.get(&id).map(|s| s.as_str()).unwrap_or("")).map(
                        |s| {
                            let s = s.floor() as u64;
                            format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
                        },
                    )
                })
                .unwrap_or_else(|| "00:00:00".to_owned());
            egui::Area::new(egui::Id::new(("countdown", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(rect.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(rect.size());
                    ui.set_max_width(rect.width());
                    ui.set_clip_rect(vis);
                    ui.add_space((rect.height() - 90.0).max(4.0) / 2.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            // The field takes the readout's spot —
                            // start swaps it for the countdown.
                            if run.is_some() {
                                ui.heading(&text);
                            } else {
                                let buf = self
                                    .count_buf
                                    .entry(id.clone())
                                    .or_insert_with(|| "25:30".to_owned());
                                ui.add(
                                    egui::TextEdit::singleline(buf)
                                        .desired_width(90.0)
                                        .hint_text("MM:SS"),
                                );
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            let label = if run.is_some() {
                                tl!("stop")
                            } else {
                                tl!("start")
                            };
                            if ui.button(label).clicked() {
                                if run.is_some() {
                                    self.count_start.remove(&id);
                                } else if let Some(d) = Self::parse_secs(
                                    self.count_buf.get(&id).map(|s| s.as_str()).unwrap_or(""),
                                ) {
                                    if d > 0.0 {
                                        self.count_start.insert(id.clone(), (now, d));
                                    }
                                }
                            }
                        });
                    });
                });
        }
    }

    /// The calendar `+` dialog — a name field creating an
    /// `ITEM_TYPE_EVENT` item dated on the picked day.
    fn cal_event_window(&mut self, ctx: &egui::Context, now_iso: &str) {
        let Some((_id, iso)) = self.cal_event.clone() else {
            return;
        };
        let mut open = true;
        egui::Window::new(tl!("new event"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.weak(&iso);
                let r = ui.text_edit_singleline(&mut self.event_buf);
                // Focus lands on the name field once — requesting it
                // every frame would steal it back from the time field.
                if self.focus_event {
                    r.request_focus();
                    self.focus_event = false;
                }
                // Optional `HH:MM` — left empty the event is all-day.
                let tr = ui.add(
                    egui::TextEdit::singleline(&mut self.event_time_buf)
                        .desired_width(52.0)
                        .hint_text("HH:MM"),
                );
                let enter = (r.has_focus() || tr.has_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let name = self.event_buf.trim().to_owned();
                let time = parse_hhmm(&self.event_time_buf);
                let bad_time = !self.event_time_buf.trim().is_empty() && time.is_none();
                let ok = !name.is_empty() && !bad_time;
                let go = enter
                    || ui
                        .add_enabled(ok, egui::Button::new(tl!("create")))
                        .clicked();
                if go && ok {
                    let iid = aswb_core::new_id();
                    self.backend.send(Command::AddItem {
                        path: self.path.clone(),
                        board_id: self.board.id.clone(),
                        id: Some(iid.clone()),
                        name: String::new(),
                        tag: aswb_core::protocol::TAG_EVENTS.to_owned(),
                        r#type: aswb_core::protocol::ITEM_TYPE_EVENT,
                        now: now_iso.to_owned(),
                    });
                    self.backend.send(Command::AddNote {
                        path: self.path.clone(),
                        idfk: iid.clone(),
                        r#type: aswb_core::protocol::NOTE_TYPE_EVENT,
                        status: 0,
                        content: name,
                        now: now_iso.to_owned(),
                    });
                    self.backend.send(Command::UpdateItem {
                        path: self.path.clone(),
                        board_id: self.board.id.clone(),
                        id: iid,
                        status: 0,
                        tag: None,
                        r#type: None,
                        name: None,
                        duedate: Some(match &time {
                            Some(t) => format!("{iso} {t}"),
                            None => iso.clone(),
                        }),
                        now: now_iso.to_owned(),
                    });
                    self.cal_event = None;
                    self.event_buf.clear();
                    self.event_time_buf.clear();
                }
            });
        if !open {
            self.cal_event = None;
        }
    }

    /// The readonly item view a calendar row opens — name, due date,
    /// description and notes, nothing editable.
    fn cal_view_window(&mut self, ctx: &egui::Context) {
        let Some(item_id) = self.cal_view.clone() else {
            return;
        };
        let Some(it) = self.items.iter().find(|i| i.id == item_id) else {
            self.cal_view = None;
            self.cal_event = None;
            return;
        };
        let mut open = true;
        egui::Window::new(item_name(&self.notes, it))
            .collapsible(false)
            .resizable(true)
            .default_width(300.0)
            .open(&mut open)
            .show(ctx, |ui| {
                if let Some(d) = &it.duedate {
                    ui.weak(format!("due: {d}"));
                }
                let notes = self.notes.get(&item_id).cloned().unwrap_or_default();
                if let Some(d) = notes
                    .iter()
                    .find(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_DESC)
                {
                    ui.label(egui::RichText::new(d.content.clone()).weak());
                }
                ui.separator();
                let mut any = false;
                for n in notes
                    .iter()
                    .filter(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_NOTE)
                {
                    any = true;
                    ui.label(format!("• {}", n.content));
                }
                if !any {
                    ui.weak(tl!("no notes"));
                }
            });
        if !open {
            self.cal_view = None;
            self.cal_event = None;
        }
    }

    /// Writes `duedate` on the item — `""` clears the column.
    fn set_due(&mut self, fk: &str, d: &str, now_iso: &str) {
        let status = self
            .items
            .iter()
            .find(|i| i.id == fk)
            .map(|i| i.status)
            .unwrap_or(0);
        self.backend.send(Command::UpdateItem {
            path: self.path.clone(),
            board_id: self.board.id.clone(),
            id: fk.to_owned(),
            status,
            tag: None,
            r#type: None,
            name: None,
            duedate: Some(d.to_owned()),
            now: now_iso.to_owned(),
        });
        self.due_buf = d.to_owned();
    }

    /// The 📅 popup: a month grid writing `duedate` on a day click.
    fn due_picker(&mut self, ui: &mut egui::Ui, fk: &str, now_iso: &str) {
        ui.menu_button("📅", |ui| {
            let today = jiff::Zoned::now().date();
            let (mut y, mut m) = self.cal_month.unwrap_or((today.year(), today.month()));
            ui.horizontal(|ui| {
                if ui.small_button("‹").clicked() {
                    if m == 1 {
                        m = 12;
                        y -= 1;
                    } else {
                        m -= 1;
                    }
                }
                ui.label(format!("{y:04}-{m:02}"));
                if ui.small_button("›").clicked() {
                    if m == 12 {
                        m = 1;
                        y += 1;
                    } else {
                        m += 1;
                    }
                }
            });
            self.cal_month = Some((y, m));
            let Ok(first) = jiff::civil::Date::new(y, m, 1) else {
                return;
            };
            let off = first.weekday().to_monday_zero_offset() as usize;
            let days = first.days_in_month();
            ui.horizontal(|ui| {
                for wd in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"] {
                    ui.weak(wd);
                }
            });
            let mut day = 1i8;
            for w in 0..6 {
                if day > days {
                    break;
                }
                ui.horizontal(|ui| {
                    for wd in 0..7usize {
                        if (w == 0 && wd < off) || day > days {
                            ui.label("   ");
                        } else {
                            let iso = format!("{y:04}-{m:02}-{day:02}");
                            let b = egui::Button::new(format!("{day:2}")).frame(false);
                            let r = ui.add(if self.due_buf.get(..10) == Some(iso.as_str()) {
                                b.selected(true)
                            } else {
                                b
                            });
                            if r.clicked() {
                                // Re-dating keeps a ` HH:MM` suffix —
                                // the picker only touches the date.
                                let t = self.due_buf.get(10..).unwrap_or("");
                                self.set_due(fk, &format!("{iso}{t}"), now_iso);
                                ui.close();
                            }
                            day += 1;
                        }
                    }
                });
            }
        });
    }

    /// A todo item marked done gets logged into the first journal on
    /// the board — "done: <list> - <item>".
    fn journal_done(&mut self, item_id: &str, now_iso: &str) {
        let Some(jid) = self
            .board
            .strokes
            .iter()
            .find(|s| s.kind == StrokeKind::Journal)
            .map(|s| s.id.clone())
        else {
            return;
        };
        let item = self.items.iter().find(|i| i.id == item_id).cloned();
        let Some(item) = item else { return };
        let list = item
            .tag
            .as_deref()
            .and_then(|tag| self.tag_list.iter().find(|t| t.id == tag))
            .map(|t| t.name.clone())
            .unwrap_or_default();
        self.add_journal_entry(
            &jid,
            &format!("done: {}: {}", list, item_name(&self.notes, &item)),
            now_iso,
        );
    }

    /// Adds a journal entry to `id` — the day's `yyyymmdd` separator
    /// note first when it's the day's first entry.
    fn add_journal_entry(&mut self, id: &str, content: &str, now_iso: &str) {
        let notes = self
            .notes
            .get(id)
            .map(|v| journal_entries(v))
            .unwrap_or_default();
        let day: String = now_iso
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(8)
            .collect();
        if !day.is_empty() && !notes.iter().any(|n| n.status == 1 && n.content == day) {
            self.backend.send(Command::AddNote {
                path: self.path.clone(),
                idfk: id.to_owned(),
                r#type: aswb_core::protocol::NOTE_TYPE_JOURNAL,
                status: 1,
                content: day,
                now: now_iso.to_owned(),
            });
        }
        self.backend.send(Command::AddNote {
            path: self.path.clone(),
            idfk: id.to_owned(),
            r#type: aswb_core::protocol::NOTE_TYPE_JOURNAL,
            status: 0,
            content: content.to_owned(),
            now: now_iso.to_owned(),
        });
    }

    /// The always-on input strip under every view-mode journal —
    /// type and press Enter for a spontaneous entry.
    fn journal_input(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let jobs: Vec<(String, egui::Rect, egui::Rect)> = self
            .board
            .strokes
            .iter()
            .filter(|s| {
                s.kind == StrokeKind::Journal
                    && self.journal_editing.as_deref() != Some(s.id.as_str())
            })
            .filter_map(|s| {
                s.bounds().and_then(|(min, max)| {
                    let frame = egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    );
                    // Widgets stay anchored at the real frame position
                    // and clip to the canvas — they slide off with the
                    // frame instead of sticking to the edge.
                    let vis = self
                        .canvas_rect
                        .map(|c| frame.intersect(c))
                        .unwrap_or(frame);
                    vis.is_positive().then(|| (s.id.clone(), frame, vis))
                })
            })
            .collect();
        for (id, rect, vis) in jobs {
            // The strip under the title row — matching `draw_journal`.
            // No window frame: the field itself draws the input box.
            let pad = TEXT_PAD * self.view.zoom;
            let top = rect.min.y + pad + (FONT_SIZE + 6.0) * self.view.zoom;
            let strip = egui::Rect::from_min_max(
                egui::pos2(rect.min.x + pad, top),
                egui::pos2(rect.max.x - pad, top + JOURNAL_INPUT_H),
            );
            egui::Area::new(egui::Id::new(("journal_in", &id)))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(strip.min)
                .show(ui.ctx(), |ui| {
                    ui.set_min_size(strip.size());
                    ui.set_clip_rect(vis);
                    ui.horizontal(|ui| {
                        let buf = self.journal_input.entry(id.clone()).or_default();
                        let resp = ui.add(
                            egui::TextEdit::multiline(buf)
                                .desired_rows(2)
                                .desired_width(strip.width() - 34.0)
                                .hint_text(tl!("new entry…")),
                        );
                        // Shift+Enter commits; Enter keeps its newline.
                        let enter = resp.has_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.shift);
                        if enter || ui.small_button("+").clicked() {
                            let content = self
                                .journal_input
                                .get(&id)
                                .map(|s| s.trim().to_owned())
                                .unwrap_or_default();
                            if !content.is_empty() {
                                self.add_journal_entry(&id, &content, now_iso);
                                self.journal_input.insert(id.clone(), String::new());
                            }
                        }
                    });
                });
        }
    }

    /// Whether the canvas text-frame editor is open on `id`.
    fn is_editing(&self, id: &str) -> bool {
        self.editing.as_ref().is_some_and(|(i, _)| i.as_str() == id)
    }

    /// The in-frame editor: a multiline field laid over the stroke's box.
    /// Clicks inside belong to the editor; losing focus commits the buffer.
    fn text_editor(&mut self, ui: &mut egui::Ui, origin: egui::Pos2, now_iso: &str) {
        let mut commit = false;
        // An editor that opened this frame must not see the key that
        // spawned it — that event would create a second node.
        let fresh = self.focus_editor;
        if let Some((id, buf)) = &mut self.editing {
            let rect = self
                .board
                .get(id.as_str())
                .and_then(|s| s.bounds())
                .map(|(min, max)| {
                    egui::Rect::from_min_max(
                        self.view.screen_pos(origin, min),
                        self.view.screen_pos(origin, max),
                    )
                });
            if let Some(rect) = rect {
                let font = egui::FontId::proportional(FONT_SIZE * self.view.zoom);
                let mut want_focus = self.focus_editor;
                let is_mindmap = self
                    .board
                    .get(id.as_str())
                    .is_some_and(|s| s.kind == StrokeKind::MindMap);
                let vis = self.canvas_rect.map(|c| rect.intersect(c)).unwrap_or(rect);
                egui::Area::new(egui::Id::new("text-frame-editor"))
                    .order(egui::Order::Foreground)
                    .constrain(false)
                    .fixed_pos(rect.min)
                    .show(ui.ctx(), |ui| {
                        ui.set_clip_rect(vis);
                        // The editor fills the frame exactly — its border
                        // is the only one drawn while editing.
                        let response = ui.add_sized(
                            rect.size(),
                            egui::TextEdit::multiline(buf)
                                .font(font)
                                .hint_text(tl!("Text…"))
                                .frame(true),
                        );
                        if want_focus {
                            response.request_focus();
                            want_focus = false;
                        }
                        // Mind-map nodes: Enter newline, Shift+Enter submits.
                        commit = response.lost_focus()
                            || (is_mindmap
                                && response.has_focus()
                                && ui.input(|i| {
                                    i.key_pressed(egui::Key::Enter) && i.modifiers.shift
                                }));
                    });
                self.focus_editor = false;
            }
        }
        // Insert while editing a mind-map node commits the label and
        // spawns a linked child — Ctrl+Enter a sibling instead.
        let (mut insert, mut sibling) = (false, false);
        if !fresh {
            ui.ctx().input(|i| {
                for e in &i.events {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = e
                    {
                        match (key, modifiers.ctrl) {
                            (egui::Key::Insert, false) => insert = true,
                            (egui::Key::Enter, true) => sibling = true,
                            _ => {}
                        }
                    }
                }
            });
        }
        if insert || sibling {
            if let Some((id, _)) = self.editing.clone() {
                if self
                    .board
                    .get(&id)
                    .is_some_and(|s| s.kind == StrokeKind::MindMap)
                {
                    self.commit_editing(now_iso);
                    if sibling {
                        self.spawn_mindmap_sibling(&id, ui.ctx().input(|i| i.time), now_iso);
                    } else {
                        self.spawn_mindmap_child(&id, ui.ctx().input(|i| i.time), now_iso);
                    }
                }
            }
        }
        if commit {
            self.commit_editing(now_iso);
        }
    }

    /// The select tool's frame: hover cursors, click picks the topmost
    /// stroke, a drag on it moves it and a drag on a handle resizes it.
    /// The alignment marquee's rubber band, while a pick drag is
    /// out — a tinted rect from start to the current corner.
    fn draw_marquee(&self, painter: &egui::Painter, origin: egui::Pos2, tokens: &theme::Tokens) {
        let Some((a, b)) = self.marquee.zip(self.marquee_to) else {
            return;
        };
        let r = egui::Rect::from_two_pos(
            self.view.screen_pos(origin, a),
            self.view.screen_pos(origin, b),
        );
        painter.rect_filled(r, 0.0, tokens.accent.gamma_multiply(0.08));
        painter.rect_stroke(
            r,
            0.0,
            egui::Stroke::new(1.0f32, tokens.accent),
            egui::StrokeKind::Inside,
        );
    }

    /// The pick set's selection chrome — every member while a
    /// persisted alignment tool is active, or all but the primary
    /// selection in Select mode (that one gets handles via `framed`).
    fn draw_picks(&self, painter: &egui::Painter, origin: egui::Pos2, tokens: &theme::Tokens) {
        for s in self
            .multi_sel
            .iter()
            .filter(|id| {
                is_align_tool(self.settings.tool) || Some(id.as_str()) != self.selected.as_deref()
            })
            .filter_map(|id| self.board.get(id))
        {
            draw_selection(painter, s, self.view, origin, tokens);
        }
    }

    /// The floating align/normalize toolbar — a row of icon actions
    /// that run on the current pick set, toggled from the menubar
    /// and remembered in the settings.
    fn align_bar(&mut self, ctx: &egui::Context, host: &mut dyn Host) {
        let mut open = self.settings.align_bar;
        egui::Window::new(tl!("Align"))
            .id(egui::Id::new("align_bar"))
            .collapsible(false)
            .resizable(false)
            .default_pos([90.0, 140.0])
            .open(&mut open)
            .show(ctx, |ui| {
                // Two columns — each row pairs the opposites of one
                // action (left/right, top/bottom, …).
                egui::Grid::new("align_grid").num_columns(2).show(ui, |ui| {
                    for (a, b) in [
                        (Some(Tool::AlignLeft), Some(Tool::AlignRight)),
                        (Some(Tool::AlignTop), Some(Tool::AlignBottom)),
                        (Some(Tool::ArrangeH), Some(Tool::ArrangeV)),
                        (Some(Tool::ArrangeGrid), Some(Tool::ArrangeCenter)),
                        (Some(Tool::MinWidth), Some(Tool::MaxWidth)),
                        (Some(Tool::MinHeight), Some(Tool::MaxHeight)),
                        (Some(Tool::ShrinkAll), Some(Tool::GrowAll)),
                    ] {
                        for tool in [a, b].into_iter().flatten() {
                            if align_icon_button(ui, tool)
                                .on_hover_text(tool_label(tool))
                                .clicked()
                            {
                                let now = host.now_iso();
                                self.apply_align(tool, &now);
                                self.settings.tool = Tool::Select;
                            }
                        }
                        ui.end_row();
                    }
                });
            });
        self.settings.align_bar = open;
    }

    /// Applies an alignment op to every picked object: a min/max
    /// width or height, an edge to align on, or a gap-spaced run —
    /// each stroke replaced undoably.
    fn apply_align(&mut self, tool: Tool, now_iso: &str) {
        let members: Vec<Stroke> = self
            .multi_sel
            .iter()
            .filter_map(|id| self.board.get(id).cloned())
            .filter(|s| {
                // A ctrl-pick can hold pens/lines/arrows — the ops
                // only apply to framed objects.
                !matches!(
                    s.kind,
                    StrokeKind::Pen | StrokeKind::Line | StrokeKind::Arrow
                ) && s.bounds().is_some()
            })
            .collect();
        // "+/-" works on a single object too — the grid only joins
        // in from two members up.
        if matches!(tool, Tool::GrowAll | Tool::ShrinkAll) {
            self.grow_shrink(members, tool == Tool::GrowAll, now_iso);
            return;
        }
        if members.len() < 2 {
            return;
        }
        if matches!(tool, Tool::ArrangeH | Tool::ArrangeV) {
            self.arrange_picks(members, tool == Tool::ArrangeH, now_iso);
            return;
        }
        if matches!(tool, Tool::ArrangeGrid | Tool::ArrangeCenter) {
            self.arrange_grid(members, tool == Tool::ArrangeGrid, now_iso);
            return;
        }
        let dim = |(min, max): (Point, Point)| match tool {
            Tool::MinWidth | Tool::MaxWidth => max.x - min.x,
            _ => max.y - min.y,
        };
        let edge = |(min, max): (Point, Point)| match tool {
            Tool::AlignLeft => min.x,
            Tool::AlignRight => max.x,
            Tool::AlignTop => min.y,
            _ => max.y,
        };
        let target = match tool {
            Tool::AlignLeft | Tool::AlignTop => members
                .iter()
                .filter_map(|s| s.bounds())
                .map(edge)
                .fold(f32::MAX, f32::min),
            Tool::AlignRight | Tool::AlignBottom => members
                .iter()
                .filter_map(|s| s.bounds())
                .map(edge)
                .fold(f32::MIN, f32::max),
            Tool::MaxWidth | Tool::MaxHeight => members
                .iter()
                .filter_map(|s| s.bounds())
                .map(dim)
                .fold(0.0, f32::max),
            _ => members
                .iter()
                .filter_map(|s| s.bounds())
                .map(dim)
                .fold(f32::MAX, f32::min),
        };
        for mut s in members {
            let Some((min, max)) = s.bounds() else {
                continue;
            };
            match tool {
                Tool::MinWidth | Tool::MaxWidth => {
                    let w = max.x - min.x;
                    if w > f32::EPSILON {
                        s.scale(min, target / w, 1.0);
                    }
                }
                Tool::MinHeight | Tool::MaxHeight => {
                    let h = max.y - min.y;
                    if h > f32::EPSILON {
                        s.scale(min, 1.0, target / h);
                    }
                }
                Tool::AlignLeft => s.translate(target - min.x, 0.0),
                Tool::AlignRight => s.translate(target - max.x, 0.0),
                Tool::AlignTop => s.translate(0.0, target - min.y),
                Tool::AlignBottom => s.translate(0.0, target - max.y),
                _ => {}
            }
            self.replace_touched(s, now_iso);
        }
    }

    /// Lines the picked objects up along one axis — sorted by their
    /// leading edge so the run keeps the current reading order. The
    /// first member anchors the run; each next one lands a gap past
    /// the previous one's trailing edge, keeping its own cross-axis
    /// position.
    fn arrange_picks(&mut self, mut members: Vec<Stroke>, horizontal: bool, now_iso: &str) {
        members.sort_by(|a, b| {
            let key = |s: &Stroke| {
                let (mn, _) = s.bounds().unwrap_or_default();
                if horizontal { mn.x } else { mn.y }
            };
            key(a).total_cmp(&key(b))
        });
        let mut next = None;
        for mut s in members {
            let Some((mn, mx)) = s.bounds() else {
                continue;
            };
            let (lo, span) = if horizontal {
                (mn.x, mx.x - mn.x)
            } else {
                (mn.y, mx.y - mn.y)
            };
            let start = next.unwrap_or(lo);
            if next.is_some() {
                let shift = start - lo;
                if horizontal {
                    s.translate(shift, 0.0);
                } else {
                    s.translate(0.0, shift);
                }
            }
            next = Some(start + span + ARRANGE_GAP);
            self.replace_touched(s, now_iso);
        }
    }

    /// "+/−": scales every pick about its own centre by a fixed
    /// step — one undoable commit per stroke — then re-lays the
    /// set in the keep-size grid (Arrange Center) once two or more
    /// are picked. A single pick just resizes.
    fn grow_shrink(&mut self, mut members: Vec<Stroke>, grow: bool, now_iso: &str) {
        if members.is_empty() {
            return;
        }
        let k = if grow { GROW_STEP } else { 1.0 / GROW_STEP };
        for s in &mut members {
            if let Some((mn, mx)) = s.bounds() {
                let c = Point {
                    x: (mn.x + mx.x) * 0.5,
                    y: (mn.y + mx.y) * 0.5,
                };
                s.scale(c, k, k);
            }
        }
        if members.len() < 2 {
            for s in members {
                self.replace_touched(s, now_iso);
            }
        } else {
            self.arrange_grid(members, false, now_iso);
        }
    }

    /// "Arrange Grid" / "Arrange Center": lays the picks out in a
    /// near-square grid — centred on the set's box, cells a gap
    /// apart, filled in reading order. With `resize` every object is
    /// first stretched to an identical canvas-capped frame; without
    /// it objects keep their size and are centred in their cells.
    fn arrange_grid(&mut self, mut members: Vec<Stroke>, resize: bool, now_iso: &str) {
        let n = members.len();
        if n < 2 {
            return;
        }
        let (cap_w, cap_h) = if resize {
            let Some(rect) = self.canvas_rect else {
                return;
            };
            (
                rect.width() / self.view.zoom / 5.0,
                rect.height() / self.view.zoom / 4.0,
            )
        } else {
            (f32::MAX, f32::MAX)
        };

        // Grid shape: one row for 2–3, else near-square by count.
        let (cols, rows) = if n <= 3 {
            (n, 1)
        } else {
            let c = (n as f32).sqrt().ceil() as usize;
            (c, n.div_ceil(c))
        };

        // With `resize`, stretch every object into an identical cell
        // frame — width and height independently, so all frames
        // match. Without it objects keep their size.
        if resize {
            for s in &mut members {
                let Some((mn, mx)) = s.bounds() else {
                    continue;
                };
                let (w, h) = (mx.x - mn.x, mx.y - mn.y);
                if w > f32::EPSILON && h > f32::EPSILON {
                    s.scale(mn, cap_w / w, cap_h / h);
                }
            }
        }

        // Cell pitch from the largest scaled frame.
        let (mut max_w, mut max_h) = (0.0f32, 0.0f32);
        for s in &members {
            if let Some((mn, mx)) = s.bounds() {
                max_w = max_w.max(mx.x - mn.x);
                max_h = max_h.max(mx.y - mn.y);
            }
        }
        let (px, py) = (max_w + ARRANGE_GAP, max_h + ARRANGE_GAP);
        let (grid_w, grid_h) = (
            cols as f32 * px - ARRANGE_GAP,
            rows as f32 * py - ARRANGE_GAP,
        );

        // The set's current centre anchors the grid.
        let mut acc = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for s in &members {
            if let Some((mn, mx)) = s.bounds() {
                acc.0 = acc.0.min(mn.x);
                acc.1 = acc.1.min(mn.y);
                acc.2 = acc.2.max(mx.x);
                acc.3 = acc.3.max(mx.y);
            }
        }
        let centre = ((acc.0 + acc.2) * 0.5, (acc.1 + acc.3) * 0.5);

        // Reading order: top-to-bottom rows, left-to-right.
        members.sort_by(|a, b| {
            let key = |s: &Stroke| {
                s.bounds()
                    .map(|(mn, mx)| ((mn.y + mx.y) * 0.5, (mn.x + mx.x) * 0.5))
            };
            match (key(a), key(b)) {
                (Some(ka), Some(kb)) => ka.0.total_cmp(&kb.0).then(ka.1.total_cmp(&kb.1)),
                _ => std::cmp::Ordering::Equal,
            }
        });

        for (i, mut s) in members.into_iter().enumerate() {
            let Some((mn, mx)) = s.bounds() else {
                continue;
            };
            let (col, row) = (i % cols, i / cols);
            let cell_x = centre.0 - grid_w * 0.5 + col as f32 * px;
            let cell_y = centre.1 - grid_h * 0.5 + row as f32 * py;
            let dx = cell_x + px * 0.5 - (mn.x + mx.x) * 0.5;
            let dy = cell_y + py * 0.5 - (mn.y + mx.y) * 0.5;
            s.translate(dx, dy);
            self.replace_touched(s, now_iso);
        }
    }

    fn select_input(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        pos: Option<Point>,
        now_iso: &str,
    ) {
        let hit_r = self.view.scale(SELECT_RADIUS);
        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(p) = pos {
                self.drag = self.begin_drag(p);
                // Nothing under the pointer: a left drag rubber-bands
                // a pick set — panning sits on the right button.
                if self.drag.is_none() {
                    self.marquee = Some(p);
                    self.marquee_to = Some(p);
                }
            }
        }
        // The right (or middle) button pans the canvas.
        if response.dragged_by(egui::PointerButton::Secondary)
            || response.dragged_by(egui::PointerButton::Middle)
        {
            self.view.pan += response.drag_delta();
            ui.ctx()
                .output_mut(|o| o.cursor_icon = egui::CursorIcon::Grabbing);
        }
        if response.dragged_by(egui::PointerButton::Primary) {
            if self.marquee.is_some() {
                self.marquee_to = pos;
            }
            if let Some(p) = pos {
                self.drag_preview(p);
            }
        }
        if response.drag_stopped() {
            self.end_drag(now_iso);
        }
        if response.clicked() {
            // A click on a todo checkbox toggles the item — without
            // opening the editor or touching the selection.
            if let Some(p) = pos {
                let ctrl = ui.input(|i| i.modifiers.ctrl);
                self.canvas_click(p, hit_r, ctrl, now_iso);
            }
        }
        // Double-clicking a text frame opens it for editing.
        if response.double_clicked() {
            if let Some(id) = pos.and_then(|p| self.board.hit_at(p, hit_r)) {
                if let Some(s) = self.board.get(&id) {
                    match s.kind {
                        StrokeKind::Text | StrokeKind::MindMap => {
                            self.editing = Some((id.clone(), self.text_note(&id)));
                            self.focus_editor = true;
                            self.selected = Some(id);
                        }
                        StrokeKind::Item => {
                            // Cards get their own in-place edit mode.
                            self.open_card_editor(&id, now_iso);
                        }
                        StrokeKind::Journal => {
                            self.journal_editing = Some(id.clone());
                            self.selected = Some(id.clone());
                            self.note_input.clear();
                            self.backend.send(Command::ListNotes {
                                path: self.path.clone(),
                                idfk: id,
                            });
                        }
                        StrokeKind::Todo | StrokeKind::Items => {
                            if let Some(item_id) = pos.and_then(|p| self.todo_row_at(p)) {
                                // A row opens that item's dialog; the
                                // title bar and padding open the list.
                                let rect = s.bounds();
                                self.open_item_dialog(&item_id, rect, now_iso);
                            } else {
                                self.todo_editing = Some(id.clone());
                                self.focus_new_item = true;
                                self.selected = Some(id);
                                self.backend.send(Command::ListTags {
                                    path: self.path.clone(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if self.drag.is_none() {
            if let Some(cursor) = pos.and_then(|p| self.hover_cursor(p)) {
                ui.ctx().output_mut(|o| o.cursor_icon = cursor);
            }
        }
    }

    /// The live preview a select-tool drag leaves this frame: a
    /// relink's snapped end, a group's translated members, or the
    /// single moved/resized stroke.
    fn drag_preview(&mut self, p: Point) {
        let Some(drag) = &self.drag else {
            return;
        };
        if let DragOp::Relink { original, to } = drag {
            // The dragged end snaps to the object under the
            // pointer, else trails it freely.
            let (mut s, to) = (original.clone(), *to);
            let link = self.link_target_at(p);
            let end = link
                .as_ref()
                .and_then(|l| {
                    self.board.get(&l.id).and_then(|t| {
                        t.bounds()
                            .map(|(mn, mx)| board::anchor_point(l.anchor, mn, mx))
                    })
                })
                .unwrap_or(p);
            let slot = if to {
                s.points.last_mut()
            } else {
                s.points.first_mut()
            };
            if let Some(q) = slot {
                *q = end;
            }
            self.relink_link = link;
            self.preview = Some(s);
        } else if let DragOp::GroupMove { originals, start } = drag {
            self.preview_group = Some(
                originals
                    .iter()
                    .map(|s| {
                        let mut s = s.clone();
                        s.translate(p.x - start.x, p.y - start.y);
                        s
                    })
                    .collect(),
            );
        } else {
            self.preview = drag.apply(p);
        }
    }

    /// A released select-tool drag: commits the preview(s) — the
    /// relink's link lands first — then folds a finished rubber
    /// band into the pick set.
    fn end_drag(&mut self, now_iso: &str) {
        let drag = self.drag.take();
        if let Some(mut p) = self.preview.take() {
            if let Some(DragOp::Relink { to, .. }) = drag {
                // Landed on an object → re-link; on canvas → free end.
                let link = self.relink_link.take();
                if to {
                    p.to = link;
                } else {
                    p.from = link;
                }
            }
            self.replace_touched(p, now_iso);
        }
        // A group move commits every member.
        if let Some(v) = self.preview_group.take() {
            for s in v {
                self.replace_touched(s, now_iso);
            }
        }
        // A rubber band on empty canvas picks every object the
        // box touches — pens and arrows included, the group can
        // drag them all.
        if let (Some(a), Some(b)) = (self.marquee.take(), self.marquee_to.take()) {
            let (lo_x, lo_y) = (a.x.min(b.x), a.y.min(b.y));
            let (hi_x, hi_y) = (a.x.max(b.x), a.y.max(b.y));
            self.multi_sel = self
                .board
                .strokes
                .iter()
                .filter(|s| {
                    s.bounds().is_some_and(|(mn, mx)| {
                        mn.x <= hi_x && mx.x >= lo_x && mn.y <= hi_y && mx.y >= lo_y
                    })
                })
                .map(|s| s.id.clone())
                .collect();
            self.selected = self.multi_sel.first().cloned();
        }
    }

    /// What a press at `p` starts: a resize on a handle of the current
    /// selection, a move of whatever stroke is under the pointer (which the
    /// press also selects), or nothing — which the caller treats as a pan.
    fn begin_drag(&mut self, p: Point) -> Option<DragOp> {
        let tol = self.view.scale(HANDLE_SIZE);
        if let Some(s) = self.selected.as_ref().and_then(|id| self.board.get(id)) {
            // Arrows re-attach by endpoint, not by bounding-box handles.
            if s.kind != StrokeKind::Arrow {
                if let Some(op) = resize_op(s, p, tol) {
                    return Some(op);
                }
            }
        }
        let id = self.board.hit_at(p, self.view.scale(SELECT_RADIUS))?;
        let s = self.board.get(&id)?.clone();
        self.selected = Some(id.clone());
        if self.multi_sel.len() > 1 && self.multi_sel.contains(&id) {
            // A member drag moves the whole pick set.
            let originals: Vec<Stroke> = self
                .multi_sel
                .iter()
                .filter_map(|mid| self.board.get(mid).cloned())
                .collect();
            return Some(DragOp::GroupMove {
                originals,
                start: p,
            });
        }
        // Dragging something outside the set makes it a set of one.
        self.multi_sel = vec![id];
        if s.kind == StrokeKind::Arrow {
            // Dragging an arrow re-lands the nearer endpoint.
            let dist_sq = |a: &Point| (p.x - a.x) * (p.x - a.x) + (p.y - a.y) * (p.y - a.y);
            let near_head = match (s.points.first(), s.points.last()) {
                (Some(f), Some(l)) => dist_sq(l) <= dist_sq(f),
                _ => true,
            };
            return Some(DragOp::Relink {
                original: s,
                to: near_head,
            });
        }
        Some(DragOp::Move {
            original: s,
            start: p,
        })
    }

    /// The pointer's cursor at `p` when nothing is dragged: a handle's
    /// resize direction, or a grab over a selectable stroke.
    fn hover_cursor(&self, p: Point) -> Option<egui::CursorIcon> {
        let tol = self.view.scale(HANDLE_SIZE);
        if let Some(s) = self.selected.as_ref().and_then(|id| self.board.get(id)) {
            if s.kind != StrokeKind::Arrow {
                if let Some(c) = handle_cursor(s, p, tol) {
                    return Some(c);
                }
            }
        }
        self.board
            .hit_at(p, self.view.scale(SELECT_RADIUS))
            .map(|_| egui::CursorIcon::Grab)
    }

    /// The item whose checkbox `p` is inside — the same row layout as
    /// `draw_todo`, in canvas units. Returns `(item id, new status)`.
    fn todo_checkbox_at(&self, p: Point) -> Option<(String, i64)> {
        let id = self.board.hit_at(p, self.view.scale(SELECT_RADIUS))?;
        let s = self.board.get(&id)?;
        // The item card's checkbox sits on its title row.
        if s.kind == StrokeKind::Item {
            let it = self
                .items
                .iter()
                .find(|i| Some(&i.id) == s.iditem.as_ref())?;
            if it.r#type != aswb_core::protocol::ITEM_TYPE_TODO {
                return None;
            }
            let (min, _) = s.bounds()?;
            let row_h = FONT_SIZE + 6.0;
            let box_s = FONT_SIZE * 0.8;
            let cy = min.y + TEXT_PAD + row_h / 2.0;
            if (p.x - (min.x + TEXT_PAD + box_s / 2.0)).abs() <= box_s / 2.0
                && (p.y - cy).abs() <= box_s / 2.0
            {
                return Some((it.id.clone(), i64::from(it.status == 0)));
            }
            return None;
        }
        if s.kind != StrokeKind::Todo {
            return None;
        }
        let (min, max) = s.bounds()?;
        let row_h = FONT_SIZE + 6.0;
        let box_s = FONT_SIZE * 0.8;
        // Rows start under the title row — same layout as `draw_todo`.
        let mut y = min.y + TEXT_PAD + row_h + row_h / 2.0;
        for it in self.items.iter().filter(|i| {
            i.tag.as_deref() == s.tag.as_deref() && i.r#type == aswb_core::protocol::ITEM_TYPE_TODO
        }) {
            if y + row_h / 2.0 > max.y - TEXT_PAD {
                break;
            }
            if (p.x - (min.x + TEXT_PAD + box_s / 2.0)).abs() <= box_s / 2.0
                && (p.y - y).abs() <= box_s / 2.0
            {
                return Some((it.id.clone(), if it.status == 0 { 1 } else { 0 }));
            }
            y += row_h;
        }
        None
    }

    /// The linkable object under `p` (arrows can't anchor on arrows) and
    /// where on its bounding box `p` attaches.
    fn link_target_at(&self, p: Point) -> Option<board::Link> {
        let id = self.board.hit_at(p, self.view.scale(SELECT_RADIUS))?;
        let s = self.board.get(&id)?;
        if s.kind == StrokeKind::Arrow {
            return None;
        }
        let (min, max) = s.bounds()?;
        Some(board::Link {
            id,
            anchor: board::anchor_for(p, min, max),
        })
    }

    /// The drawing tools' frame: the stroke in progress and the eraser.
    fn draw_input(&mut self, response: &egui::Response, pos: Option<Point>, now_iso: &str) {
        let eraser = self.view.scale(ERASER_RADIUS);
        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(p) = pos {
                match self.settings.tool {
                    Tool::Eraser => {
                        self.board.erase_at(p, eraser);
                    }
                    Tool::Arrow => {
                        // An arrow starts on an object; a drag that starts
                        // on empty canvas is ignored.
                        if let Some(link) = self.link_target_at(p) {
                            self.link_from = Some(link);
                            self.link_to = None;
                            self.current = Some(Stroke {
                                points: vec![p],
                                color: PALETTE
                                    .get(self.settings.color)
                                    .copied()
                                    .unwrap_or(PALETTE[0]),
                                width: self.settings.width,
                                kind: StrokeKind::Arrow,
                                ..Stroke::default()
                            });
                        }
                    }
                    tool => {
                        self.current = Some(Stroke {
                            points: vec![p],
                            color: PALETTE
                                .get(self.settings.color)
                                .copied()
                                .unwrap_or(PALETTE[0]),
                            width: self.settings.width,
                            kind: stroke_kind(tool),
                            ..Stroke::default()
                        });
                    }
                }
            }
        }
        if response.dragged_by(egui::PointerButton::Primary) {
            if let Some(p) = pos {
                match self.settings.tool {
                    Tool::Eraser => {
                        self.board.erase_at(p, eraser);
                    }
                    Tool::Pen => {
                        if let Some(c) = &mut self.current {
                            // Constant screen-space spacing between points.
                            let near = self.view.scale(1.5);
                            let far = c
                                .points
                                .last()
                                .map(|l| {
                                    (p.x - l.x) * (p.x - l.x) + (p.y - l.y) * (p.y - l.y)
                                        > near * near
                                })
                                .unwrap_or(true);
                            if far {
                                c.points.push(p);
                            }
                        }
                    }
                    Tool::Arrow => {
                        // The far end snaps to the object under the
                        // pointer, else trails it freely.
                        let link = self.link_target_at(p);
                        if let Some(c) = &mut self.current {
                            if let Some(&a) = c.points.first() {
                                let end = link
                                    .as_ref()
                                    .and_then(|l| {
                                        self.board.get(&l.id).and_then(|s| s.bounds()).map(
                                            |(min, max)| board::anchor_point(l.anchor, min, max),
                                        )
                                    })
                                    .unwrap_or(p);
                                c.points = vec![a, end];
                            }
                        }
                        self.link_to = link;
                    }
                    tool => {
                        if let Some(c) = &mut self.current {
                            if let Some(&a) = c.points.first() {
                                c.points = board::shape_points(stroke_kind(tool), a, p);
                            }
                        }
                    }
                }
            }
        }
        if response.drag_stopped() {
            let from = self.link_from.take();
            let to = self.link_to.take();
            if let Some(mut c) = self.current.take() {
                if c.kind == StrokeKind::Arrow {
                    c.from = from;
                    c.to = to;
                }
                // An arrow needs both ends on different objects.
                let linked = c.kind != StrokeKind::Arrow
                    || matches!((&c.from, &c.to), (Some(f), Some(t)) if f.id != t.id);
                if linked && c.points.len() >= 2 {
                    self.commit_new_stroke(c, now_iso);
                }
            }
        }
        // A click with the text tool places a default-sized frame.
        if response.clicked() && self.settings.tool == Tool::Text {
            if let Some(p) = pos {
                let mut s = Stroke {
                    points: board::shape_points(
                        StrokeKind::Text,
                        p,
                        Point {
                            x: p.x + TEXT_FRAME_DEFAULT.0,
                            y: p.y + TEXT_FRAME_DEFAULT.1,
                        },
                    ),
                    color: PALETTE
                        .get(self.settings.color)
                        .copied()
                        .unwrap_or(PALETTE[0]),
                    width: self.settings.width,
                    kind: StrokeKind::Text,
                    ..Stroke::default()
                };
                if !now_iso.is_empty() {
                    s.created_on = Some(now_iso.to_owned());
                    s.modified_on = Some(now_iso.to_owned());
                }
                let id = self.board.add(s);
                self.selected = Some(id.clone());
                self.editing = Some((id, String::new()));
                self.focus_editor = true;
                self.settings.tool = Tool::Select;
            }
        }
    }
}

/// A stroked line with a small open arrowhead at `to`.
fn icon_arrow(p: &egui::Painter, from: egui::Pos2, to: egui::Pos2, s: egui::Stroke) {
    p.line_segment([from, to], s);
    let d = (to - from).normalized() * 4.0;
    let n = egui::vec2(-d.y, d.x) * 0.6;
    p.line_segment([to, to - d + n], s);
    p.line_segment([to, to - d - n], s);
}

/// One button on the floating align bar — a small square with a
/// painted glyph instead of a text label.
fn align_icon_button(ui: &mut egui::Ui, tool: Tool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let v = ui.style().interact(&response);
        ui.painter()
            .rect(rect, 4.0, v.bg_fill, v.bg_stroke, egui::StrokeKind::Inside);
        paint_align_icon(ui.painter(), rect.shrink(5.0), tool, v.fg_stroke.color);
    }
    response
}

/// The glyph for one align/normalize action inside square `r`:
/// alignments are an edge bar with strokes parked against it,
/// arrange is three evenly spaced bars, and min/max are inward or
/// outward arrows.
fn paint_align_icon(p: &egui::Painter, r: egui::Rect, tool: Tool, color: egui::Color32) {
    let s = egui::Stroke::new(1.6f32, color);
    let seg = |a: egui::Pos2, b: egui::Pos2| p.line_segment([a, b], s);
    let (mn, mx) = (r.min, r.max);
    let (cx, cy) = (r.center().x, r.center().y);
    let (w, h) = (r.width(), r.height());
    match tool {
        Tool::AlignLeft | Tool::AlignRight => {
            // The edge bar plus three stubs docked to it.
            let (bar, base) = if tool == Tool::AlignLeft {
                (mn.x, 1.0)
            } else {
                (mx.x, -1.0)
            };
            seg(egui::pos2(bar, mn.y), egui::pos2(bar, mx.y));
            for i in 0..3 {
                let y = mn.y + h * (0.2 + 0.3 * i as f32);
                let len = w * (0.55 - 0.15 * i as f32);
                let x0 = bar + base * w * 0.2;
                seg(egui::pos2(x0, y), egui::pos2(x0 + base * len, y));
            }
        }
        Tool::AlignTop | Tool::AlignBottom => {
            let (bar, base) = if tool == Tool::AlignTop {
                (mn.y, 1.0)
            } else {
                (mx.y, -1.0)
            };
            seg(egui::pos2(mn.x, bar), egui::pos2(mx.x, bar));
            for i in 0..3 {
                let x = mn.x + w * (0.2 + 0.3 * i as f32);
                let len = h * (0.55 - 0.15 * i as f32);
                let y0 = bar + base * h * 0.2;
                seg(egui::pos2(x, y0), egui::pos2(x, y0 + base * len));
            }
        }
        Tool::ArrangeH => {
            for i in 0..3 {
                let x = mn.x + w * (0.15 + 0.35 * i as f32);
                seg(
                    egui::pos2(x, mn.y + h * 0.15),
                    egui::pos2(x, mx.y - h * 0.15),
                );
            }
        }
        Tool::ArrangeV => {
            for i in 0..3 {
                let y = mn.y + h * (0.15 + 0.35 * i as f32);
                seg(
                    egui::pos2(mn.x + w * 0.15, y),
                    egui::pos2(mx.x - w * 0.15, y),
                );
            }
        }
        Tool::ArrangeGrid | Tool::ArrangeCenter => {
            // A 2×2 cell block — filled squares for the resize
            // variant, outlined cells with a centred dot for the
            // keep-size one.
            let cell = w * 0.3;
            for (dx, dy) in [(0.18, 0.18), (0.52, 0.18), (0.18, 0.52), (0.52, 0.52)] {
                let c = egui::Rect::from_min_size(
                    egui::pos2(mn.x + w * dx, mn.y + h * dy),
                    egui::vec2(cell, cell),
                );
                if tool == Tool::ArrangeGrid {
                    p.rect_filled(c, 1.0, color);
                } else {
                    p.rect_stroke(c, 1.0, s, egui::StrokeKind::Inside);
                    p.circle_filled(c.center(), cell * 0.15, color);
                }
            }
        }
        Tool::GrowAll | Tool::ShrinkAll => {
            // A minus bar; plus adds the upright stroke.
            seg(egui::pos2(cx - w * 0.3, cy), egui::pos2(cx + w * 0.3, cy));
            if tool == Tool::GrowAll {
                seg(egui::pos2(cx, cy - h * 0.3), egui::pos2(cx, cy + h * 0.3));
            }
        }
        Tool::MinWidth | Tool::MaxWidth => {
            seg(egui::pos2(cx, cy - h * 0.2), egui::pos2(cx, cy + h * 0.2));
            let (left, right) = if tool == Tool::MinWidth {
                ((mn.x, cx - 2.0), (mx.x, cx + 2.0))
            } else {
                ((cx - 2.0, mn.x), (cx + 2.0, mx.x))
            };
            icon_arrow(p, egui::pos2(left.0, cy), egui::pos2(left.1, cy), s);
            icon_arrow(p, egui::pos2(right.0, cy), egui::pos2(right.1, cy), s);
        }
        Tool::MinHeight | Tool::MaxHeight => {
            seg(egui::pos2(cx - w * 0.2, cy), egui::pos2(cx + w * 0.2, cy));
            let (top, bottom) = if tool == Tool::MinHeight {
                ((mn.y, cy - 2.0), (mx.y, cy + 2.0))
            } else {
                ((cy - 2.0, mn.y), (cy + 2.0, mx.y))
            };
            icon_arrow(p, egui::pos2(cx, top.0), egui::pos2(cx, top.1), s);
            icon_arrow(p, egui::pos2(cx, bottom.0), egui::pos2(cx, bottom.1), s);
        }
        _ => {}
    }
}

/// The alignment/normalize tools — actions on the pick set rather
/// than modes, so they never draw a stroke and bounce back to
/// Select once applied.
fn is_align_tool(tool: Tool) -> bool {
    matches!(
        tool,
        Tool::MinWidth
            | Tool::MaxWidth
            | Tool::MinHeight
            | Tool::MaxHeight
            | Tool::AlignLeft
            | Tool::AlignTop
            | Tool::AlignRight
            | Tool::AlignBottom
            | Tool::ArrangeH
            | Tool::ArrangeV
            | Tool::ArrangeGrid
            | Tool::ArrangeCenter
            | Tool::GrowAll
            | Tool::ShrinkAll
    )
}

/// The stroke kind a tool produces.
fn stroke_kind(tool: Tool) -> StrokeKind {
    match tool {
        Tool::Line => StrokeKind::Line,
        Tool::Arrow => StrokeKind::Arrow,
        Tool::Rect => StrokeKind::Rect,
        Tool::Ellipse => StrokeKind::Ellipse,
        Tool::Text => StrokeKind::Text,
        Tool::Todo => StrokeKind::Todo,
        Tool::Items => StrokeKind::Items,
        Tool::Journal => StrokeKind::Journal,
        Tool::MindMap => StrokeKind::MindMap,
        Tool::Clock => StrokeKind::Clock,
        Tool::Calendar => StrokeKind::Calendar,
        Tool::Upcoming => StrokeKind::Upcoming,
        Tool::Timer => StrokeKind::Timer,
        Tool::Countdown => StrokeKind::Countdown,
        Tool::Pomodoro => StrokeKind::Pomodoro,
        _ => StrokeKind::Pen,
    }
}

/// A tool's label in the toolbar.
fn tool_label(tool: Tool) -> &'static str {
    match tool {
        Tool::Select => tl!("Select"),
        Tool::Pen => tl!("Pen"),
        Tool::Line => tl!("Line"),
        Tool::Arrow => tl!("Arrow"),
        Tool::Rect => tl!("Rectangle"),
        Tool::Ellipse => tl!("Ellipse"),
        Tool::Text => tl!("Text"),
        Tool::Todo => tl!("Todo"),
        Tool::Items => tl!("Items"),
        Tool::Journal => tl!("Journal"),
        Tool::MindMap => tl!("Mind Map"),
        Tool::Clock => tl!("Clock"),
        Tool::Calendar => tl!("Calendar"),
        Tool::Upcoming => tl!("Upcoming"),
        Tool::Timer => tl!("Timer"),
        Tool::Countdown => tl!("Countdown"),
        Tool::Pomodoro => tl!("Pomodoro"),
        Tool::MinWidth => tl!("Min Width"),
        Tool::MaxWidth => tl!("Max Width"),
        Tool::MinHeight => tl!("Min Height"),
        Tool::MaxHeight => tl!("Max Height"),
        Tool::AlignLeft => tl!("Align Left"),
        Tool::AlignTop => tl!("Align Top"),
        Tool::AlignRight => tl!("Align Right"),
        Tool::AlignBottom => tl!("Align Bottom"),
        Tool::ArrangeH => tl!("Arrange H"),
        Tool::ArrangeV => tl!("Arrange V"),
        Tool::ArrangeGrid => tl!("Arrange Grid"),
        Tool::ArrangeCenter => tl!("Arrange Center"),
        Tool::GrowAll => tl!("Grow All"),
        Tool::ShrinkAll => tl!("Shrink All"),
        Tool::Eraser => tl!("Eraser"),
    }
}

/// A width button's label.
fn width_label(w: f32) -> &'static str {
    if w <= 2.0 {
        tl!("S")
    } else if w <= 4.0 {
        tl!("M")
    } else {
        tl!("L")
    }
}

/// Draws one stroke as a polyline on the painter, mapped by `view` from
/// canvas to screen — plus its label, centred for most kinds, wrapped and
/// clipped inside the box for a text frame.
fn draw_stroke(painter: &egui::Painter, s: &Stroke, view: View, origin: egui::Pos2) {
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    if s.points.len() >= 2 {
        let pts: Vec<egui::Pos2> = s
            .points
            .iter()
            .map(|&p| view.screen_pos(origin, p))
            .collect();
        painter.add(egui::Shape::line(
            pts.clone(),
            egui::Stroke::new(s.width * view.zoom, color),
        ));
        if s.kind == StrokeKind::Arrow {
            let (a, b) = (pts[pts.len() - 2], pts[pts.len() - 1]);
            let d = b - a;
            if d.length() > f32::EPSILON {
                let u = d / d.length();
                // Barb length tracks the stroke width, clamped on screen.
                let l = (s.width * 4.0 * view.zoom).clamp(6.0, 30.0);
                for rot in [150f32.to_radians(), (-150f32).to_radians()] {
                    let dir = egui::vec2(
                        u.x * rot.cos() - u.y * rot.sin(),
                        u.x * rot.sin() + u.y * rot.cos(),
                    );
                    painter.line_segment(
                        [b, b + dir * l],
                        egui::Stroke::new(s.width * view.zoom, color),
                    );
                }
            }
        }
    }
    draw_stroke_label(painter, s, view, origin);
}

/// A stroke's label, centred on its box — `draw_stroke` calls this
/// after the outline; kinds without an outline (images) call it
/// alone.
fn draw_stroke_label(painter: &egui::Painter, s: &Stroke, view: View, origin: egui::Pos2) {
    let Some((min, max)) = s.bounds() else {
        return;
    };
    // Text frames draw through `draw_text` — their contents live in
    // the notes table, not on the stroke.
    if s.text.is_empty() || s.kind == StrokeKind::Text {
        return;
    }
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let font = egui::FontId::proportional(FONT_SIZE * view.zoom);
    let center = view.screen_pos(
        origin,
        Point {
            x: (min.x + max.x) / 2.0,
            y: (min.y + max.y) / 2.0,
        },
    );
    painter.text(center, egui::Align2::CENTER_CENTER, &s.text, font, color);
}

/// A selection's eight resize handles as `(position, scales_x, scales_y)`:
/// corners scale both axes, edge midpoints one.
fn handles(min: Point, max: Point) -> [(Point, bool, bool); 8] {
    let mid = Point {
        x: (min.x + max.x) / 2.0,
        y: (min.y + max.y) / 2.0,
    };
    [
        (Point { x: min.x, y: min.y }, true, true),
        (Point { x: max.x, y: min.y }, true, true),
        (Point { x: max.x, y: max.y }, true, true),
        (Point { x: min.x, y: max.y }, true, true),
        (Point { x: mid.x, y: min.y }, false, true),
        (Point { x: max.x, y: mid.y }, true, false),
        (Point { x: mid.x, y: max.y }, false, true),
        (Point { x: min.x, y: mid.y }, true, false),
    ]
}

/// The handle at `p` on `s`'s frame as `(position, anchor, scales_x,
/// scales_y)`, if any. `tol` is the grab distance in canvas units — the
/// view's zoom turns the constant screen size into it. The anchor is the
/// opposite corner or edge — the point a resize keeps still (for edge
/// handles its unused axis is arbitrary).
fn handle_at(s: &Stroke, p: Point, tol: f32) -> Option<(Point, Point, bool, bool)> {
    let (min, max) = s.bounds()?;
    for (h, x, y) in handles(min, max) {
        if (h.x - p.x).abs() <= tol && (h.y - p.y).abs() <= tol {
            let across = |v: f32, lo: f32, hi: f32| {
                if (v - lo).abs() <= (v - hi).abs() {
                    hi
                } else {
                    lo
                }
            };
            let anchor = Point {
                x: across(h.x, min.x, max.x),
                y: across(h.y, min.y, max.y),
            };
            return Some((h, anchor, x, y));
        }
    }
    None
}

/// The resize `p` grabs on `s`'s frame, if it lands on a handle.
fn resize_op(s: &Stroke, p: Point, tol: f32) -> Option<DragOp> {
    let (h, anchor, x, y) = handle_at(s, p, tol)?;
    Some(DragOp::Resize {
        original: s.clone(),
        anchor,
        moving: h,
        x,
        y,
    })
}

/// The resize cursor for the handle under `p` on `s`'s frame, if any.
fn handle_cursor(s: &Stroke, p: Point, tol: f32) -> Option<egui::CursorIcon> {
    let (h, _, x, y) = handle_at(s, p, tol)?;
    let (min, max) = s.bounds()?;
    Some(match (x, y) {
        (true, true) => {
            // The diagonal the corner drags along: NW–SE for top-left and
            // bottom-right, NE–SW for the other two.
            let lo = |v: f32, a: f32, b: f32| (v - a).abs() <= (v - b).abs();
            if lo(h.x, min.x, max.x) == lo(h.y, min.y, max.y) {
                egui::CursorIcon::ResizeNwSe
            } else {
                egui::CursorIcon::ResizeNeSw
            }
        }
        (true, false) => egui::CursorIcon::ResizeHorizontal,
        (false, true) => egui::CursorIcon::ResizeVertical,
        (false, false) => egui::CursorIcon::Default,
    })
}

/// The selection's frame: a dashed bounding box with a filled square on
/// every handle. Handles keep their screen size at any zoom.
fn draw_selection(
    painter: &egui::Painter,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
    tokens: &theme::Tokens,
) {
    let Some((min, max)) = s.bounds() else {
        return;
    };
    let at = |p: Point| view.screen_pos(origin, p);
    let c = [
        at(Point { x: min.x, y: min.y }),
        at(Point { x: max.x, y: min.y }),
        at(Point { x: max.x, y: max.y }),
        at(Point { x: min.x, y: max.y }),
    ];
    let stroke = egui::Stroke::new(1.0f32, tokens.accent);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        painter.add(egui::Shape::dashed_line(&[c[a], c[b]], stroke, 4.0, 4.0));
    }
    for (h, _, _) in handles(min, max) {
        let r = egui::Rect::from_center_size(at(h), egui::vec2(HANDLE_SIZE, HANDLE_SIZE));
        painter.rect_filled(r, 0.0, tokens.accent);
        painter.rect_stroke(
            r,
            0.0,
            egui::Stroke::new(1.0f32, tokens.accent_fg),
            egui::StrokeKind::Inside,
        );
    }
}

/// An image stroke: its pixels inside the frame's box — no outline,
/// just the label on top. The texture is decoded once per stroke and
/// kept in `textures`.
fn draw_image(
    ctx: &egui::Context,
    painter: &egui::Painter,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
    textures: &mut std::collections::HashMap<String, egui::TextureHandle>,
) {
    if !s.image_png.is_empty() {
        if let Some((min, max)) = s.bounds() {
            let tex = if let Some(t) = textures.get(&s.id) {
                Some(t.clone())
            } else {
                png_decode(&s.image_png).map(|ci| {
                    let t = ctx.load_texture(s.id.clone(), ci, egui::TextureOptions::LINEAR);
                    textures.insert(s.id.clone(), t.clone());
                    t
                })
            };
            if let Some(t) = tex {
                painter.image(
                    t.id(),
                    egui::Rect::from_min_max(
                        view.screen_pos(origin, min),
                        view.screen_pos(origin, max),
                    ),
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }
    }
    draw_stroke_label(painter, s, view, origin);
}

/// RGBA8 pixels to PNG bytes, for a freshly pasted image.
fn png_encode(w: usize, h: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba.to_vec())?;
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .ok()?;
    Some(out.into_inner())
}

/// PNG bytes to pixels for the texture cache.
fn png_decode(png: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(png).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        &img,
    ))
}

/// A todo list stroke: its outline and label via `draw_stroke`, then its
/// items as checkbox rows clipped to the frame. `draw_items` is false
/// while the widget editor is showing the same rows.
/// The tables a list draw needs — borrowed views, not clones.
struct Lookup<'a> {
    notes: &'a std::collections::HashMap<String, Vec<Note>>,
    items: &'a [TodoItem],
    tags: &'a [Tag],
}

fn draw_todo(
    painter: &egui::Painter,
    lookup: Lookup<'_>,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
    draw_items: bool,
) {
    draw_stroke(painter, s, view, origin);
    if !draw_items {
        return;
    }
    let Some((min, max)) = s.bounds() else {
        return;
    };
    // The same frame serves the todo list and the bullet list —
    // bullets swap the checkbox for a dot and ignore `status`.
    let bullets = s.kind == StrokeKind::Items;
    let ty = if bullets {
        aswb_core::protocol::ITEM_TYPE_ITEMS
    } else {
        aswb_core::protocol::ITEM_TYPE_TODO
    };
    let base = if bullets { "Items" } else { "Todo List" };
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let frame =
        egui::Rect::from_min_max(view.screen_pos(origin, min), view.screen_pos(origin, max));
    let pad = TEXT_PAD * view.zoom;
    let box_s = FONT_SIZE * 0.8 * view.zoom;
    let row_h = (FONT_SIZE + 6.0) * view.zoom;
    let font = egui::FontId::proportional(FONT_SIZE * view.zoom);
    let dim = color.gamma_multiply(0.55);
    // The title bar: "<base> - <tag name>".
    let title = s
        .tag
        .as_ref()
        .and_then(|tid| lookup.tags.iter().find(|t| &t.id == tid))
        .map(|t| format!("{base} - {}", t.name))
        .unwrap_or_else(|| base.to_owned());
    painter
        .with_clip_rect(frame.intersect(painter.clip_rect()))
        .text(
            egui::pos2(frame.min.x + pad, frame.min.y + pad + row_h / 2.0),
            egui::Align2::LEFT_CENTER,
            title,
            font.clone(),
            color,
        );
    let sep_y = frame.min.y + pad + row_h;
    painter.line_segment(
        [
            egui::pos2(frame.min.x, sep_y),
            egui::pos2(frame.max.x, sep_y),
        ],
        egui::Stroke::new(1.0f32, dim),
    );
    // Item rows start under the title row — open first, done last
    // (stable, so manual order survives inside each group).
    let mut top = frame.min.y + pad + row_h;
    let mut rows: Vec<_> = lookup
        .items
        .iter()
        .filter(|i| i.tag.as_deref() == s.tag.as_deref() && i.r#type == ty)
        .collect();
    if !bullets {
        rows.sort_by_key(|i| i.status != 0);
    }
    for it in rows {
        let (c, done) = if !bullets && it.status != 0 {
            (dim, true)
        } else {
            (color, false)
        };
        let text = if bullets {
            format!("• {}", item_name(lookup.notes, it))
        } else {
            item_name(lookup.notes, it)
        };
        let g = painter.layout_no_wrap(text, font.clone(), c);
        // Multi-line names get a taller row — the galley hangs from
        // `top` so extra lines push the next row down instead of
        // reaching back into the previous one.
        let rh = g.size().y.max(row_h);
        if top + row_h > frame.max.y - pad {
            break;
        }
        let cy = top + rh / 2.0;
        let cb = (!bullets).then(|| {
            let cb = egui::Rect::from_min_size(
                egui::pos2(frame.min.x + pad, cy - box_s / 2.0),
                egui::vec2(box_s, box_s),
            );
            painter.rect_stroke(
                cb,
                1.0,
                egui::Stroke::new(1.0f32, color),
                egui::StrokeKind::Inside,
            );
            cb
        });
        let tx = cb
            .map(|cb| cb.max.x + 4.0 * view.zoom)
            .unwrap_or(frame.min.x + pad + box_s);
        if done {
            // `done` only happens for checkboxes, so `cb` is Some.
            let cb = cb.unwrap_or(egui::Rect::NOTHING);
            let (a, b, c2) = (
                cb.left_center() + egui::vec2(box_s * 0.15, 0.0),
                cb.left_bottom() + egui::vec2(box_s * 0.25, -box_s * 0.2),
                cb.right_top() + egui::vec2(-box_s * 0.15, box_s * 0.25),
            );
            painter.line_segment([a, b], egui::Stroke::new(1.5f32, dim));
            painter.line_segment([b, c2], egui::Stroke::new(1.5f32, dim));
        }
        painter
            .with_clip_rect(frame.intersect(painter.clip_rect()))
            .galley(egui::pos2(tx, top), g.clone(), c);
        if done {
            // A strike per line so multi-line names are crossed
            // out fully.
            for row in &g.rows {
                let r = row.rect();
                painter.line_segment(
                    [
                        egui::pos2(tx + r.min.x, top + r.center().y),
                        egui::pos2(tx + r.max.x, top + r.center().y),
                    ],
                    egui::Stroke::new(1.0f32, dim),
                );
            }
        }
        top += rh;
    }
}

/// The item card: the item's name, its description note (dimmed), then
/// the regular notes — all clipped to the frame.
fn draw_note(
    painter: &egui::Painter,
    items: &[TodoItem],
    notes: &std::collections::HashMap<String, Vec<Note>>,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
) {
    draw_stroke(painter, s, view, origin);
    let Some((min, max)) = s.bounds() else {
        return;
    };
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let frame =
        egui::Rect::from_min_max(view.screen_pos(origin, min), view.screen_pos(origin, max));
    let pad = TEXT_PAD * view.zoom;
    let row_h = (FONT_SIZE + 6.0) * view.zoom;
    let font = egui::FontId::proportional(FONT_SIZE * view.zoom);
    let dim = color.gamma_multiply(0.55);
    let item = s
        .iditem
        .as_deref()
        .and_then(|iid| items.iter().find(|i| i.id == iid));
    let name = item
        .map(|i| item_name(notes, i))
        .unwrap_or_else(|| "item".to_owned());
    let clip = painter.with_clip_rect(frame.intersect(painter.clip_rect()));
    let done = item.is_some_and(|i| i.status != 0);
    let (name_c, name) = if done { (dim, name) } else { (color, name) };
    // Measure the name first — a multi-line name stretches the
    // header row so the separator and notes stay clear of it.
    let name_g = clip.layout_no_wrap(name, font.clone(), name_c);
    let name_h = name_g.size().y.max(row_h);
    let name_cy = frame.min.y + pad + name_h / 2.0;
    // Todo items show their checkbox next to the name.
    let box_s = FONT_SIZE * 0.8 * view.zoom;
    let mut tx = frame.min.x + pad;
    if item.is_some_and(|i| i.r#type == aswb_core::protocol::ITEM_TYPE_TODO) {
        let cb = egui::Rect::from_min_size(
            egui::pos2(tx, name_cy - box_s / 2.0),
            egui::vec2(box_s, box_s),
        );
        clip.rect_stroke(
            cb,
            1.0,
            egui::Stroke::new(1.0f32, color),
            egui::StrokeKind::Inside,
        );
        if item.is_some_and(|i| i.status != 0) {
            let (a, b, c2) = (
                cb.left_center() + egui::vec2(box_s * 0.15, 0.0),
                cb.left_bottom() + egui::vec2(box_s * 0.25, -box_s * 0.2),
                cb.right_top() + egui::vec2(-box_s * 0.15, box_s * 0.25),
            );
            clip.line_segment([a, b], egui::Stroke::new(1.5f32, dim));
            clip.line_segment([b, c2], egui::Stroke::new(1.5f32, dim));
        }
        tx = cb.max.x + 4.0 * view.zoom;
    }
    let name_top = name_cy - name_g.size().y / 2.0;
    clip.galley(egui::pos2(tx, name_top), name_g.clone(), name_c);
    if done {
        for row in &name_g.rows {
            let r = row.rect();
            clip.line_segment(
                [
                    egui::pos2(tx + r.min.x, name_top + r.center().y),
                    egui::pos2(tx + r.max.x, name_top + r.center().y),
                ],
                egui::Stroke::new(1.0f32, dim),
            );
        }
    }
    let sep_y = frame.min.y + pad + name_h;
    clip.line_segment(
        [
            egui::pos2(frame.min.x, sep_y),
            egui::pos2(frame.max.x, sep_y),
        ],
        egui::Stroke::new(1.0f32, dim),
    );
    let Some(list) = s.iditem.as_deref().and_then(|fk| notes.get(fk)) else {
        return;
    };
    let bullet = clip.layout_no_wrap("• ".to_owned(), font.clone(), color);
    let bullet_w = bullet.size().x;
    let wrap_w = (frame.width() - 2.0 * pad).max(20.0);
    let mut y = sep_y + 2.0 * view.zoom;
    let mut blocks: Vec<(String, egui::Color32, f32)> = Vec::new();
    if let Some(d) = list
        .iter()
        .find(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_DESC)
    {
        if !d.content.is_empty() {
            blocks.push((d.content.clone(), dim, 0.0));
        }
    }
    for n in list
        .iter()
        .filter(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_NOTE)
    {
        blocks.push((n.content.clone(), color, bullet_w));
    }
    for (text, c, indent) in blocks {
        let g = clip.layout(text, font.clone(), c, (wrap_w - indent).max(20.0));
        let h = g.size().y;
        if y + h > frame.max.y - pad {
            break;
        }
        if indent > 0.0 {
            clip.galley(egui::pos2(frame.min.x + pad, y), bullet.clone(), c);
        }
        clip.galley(egui::pos2(frame.min.x + pad + indent, y), g, c);
        y += h + 2.0 * view.zoom;
    }
}

/// "Marcus - 2026-11-09 4:23pm" — a journal entry's signature line,
/// shown in local time (`created_on` may be UTC or offset-stamped).
fn note_stamp(n: &Note) -> Option<String> {
    let iso = n.created_on.as_deref()?;
    let z = iso
        .parse::<jiff::Timestamp>()
        .ok()?
        .to_zoned(jiff::tz::TimeZone::system());
    let h = z.hour() as u32;
    let (h12, ampm) = match h {
        0 => (12, "am"),
        1..=11 => (h, "am"),
        12 => (12, "pm"),
        _ => (h - 12, "pm"),
    };
    let who = n.createdby.as_deref().unwrap_or("");
    Some(format!(
        "{who} - {} {h12}:{:02}{ampm}",
        z.date(),
        z.minute()
    ))
}

/// "20261109" → "2026-11-09" for display; anything else passes through.
fn fmt_day(content: &str) -> String {
    if content.len() == 8 && content.bytes().all(|b| b.is_ascii_digit()) {
        format!("{}-{}-{}", &content[..4], &content[4..6], &content[6..8])
    } else {
        content.to_owned()
    }
}

/// A journal's type-2 notes — newest day first, each day's separator
/// heading its group, entries within a day newest-first.
/// An item's name — the type-ITEM note when migrated, else the
/// `items.name` column.
/// The note type an item's name writes under — todo items and
/// bullet items are kept apart.
fn item_note_type(it: &TodoItem) -> i64 {
    use aswb_core::protocol as p;
    if it.r#type == p::ITEM_TYPE_TODO {
        p::NOTE_TYPE_TODO
    } else if it.r#type == p::ITEM_TYPE_EVENT {
        p::NOTE_TYPE_EVENT
    } else {
        p::NOTE_TYPE_ITEM
    }
}

fn item_name(notes: &std::collections::HashMap<String, Vec<Note>>, it: &TodoItem) -> String {
    let ty = item_note_type(it);
    // The other name note types stay reachable as fallbacks — an
    // item converted between kinds keeps its old note.
    let others = [
        aswb_core::protocol::NOTE_TYPE_ITEM,
        aswb_core::protocol::NOTE_TYPE_TODO,
        aswb_core::protocol::NOTE_TYPE_EVENT,
    ];
    notes
        .get(&it.id)
        .and_then(|v| {
            // An item converted between kinds keeps its old note.
            v.iter()
                .find(|n| n.r#type == ty)
                .or_else(|| v.iter().find(|n| others.contains(&n.r#type)))
                .map(|n| n.content.clone())
        })
        .unwrap_or_else(|| it.name.clone())
}

/// Parses an optional `HH:MM` time on an event — returns the
/// normalized form, `None` when invalid or empty.
fn parse_hhmm(t: &str) -> Option<String> {
    let t = t.trim();
    if t.is_empty() {
        return None;
    }
    let (h, m) = t.split_once(':')?;
    let (h, m): (u32, u32) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then(|| format!("{h:02}:{m:02}"))
}

/// The `YYYY-MM-DD` part of a `duedate` — timed values are
/// `YYYY-MM-DD HH:MM`, date-only values pass through.
fn due_day(d: &str) -> &str {
    d.get(..10).unwrap_or(d)
}

fn journal_entries(notes: &[Note]) -> Vec<Note> {
    let mut v: Vec<Note> = notes
        .iter()
        .filter(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_JOURNAL)
        .cloned()
        .collect();
    // The day an entry belongs to: the separator's own `yyyymmdd`
    // content, or the entry's `created_on` day.
    let day = |n: &Note| -> String {
        if n.status == 1 {
            n.content.clone()
        } else {
            n.created_on
                .as_deref()
                .unwrap_or("")
                .chars()
                .filter(|c| c.is_ascii_digit())
                .take(8)
                .collect()
        }
    };
    v.sort_by(|a, b| {
        day(b)
            .cmp(&day(a))
            .then(b.status.cmp(&a.status))
            .then(b.created_on.cmp(&a.created_on))
    });
    v
}

fn draw_journal(
    painter: &egui::Painter,
    notes: &std::collections::HashMap<String, Vec<Note>>,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
) {
    draw_stroke(painter, s, view, origin);
    let Some((min, max)) = s.bounds() else {
        return;
    };
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let frame =
        egui::Rect::from_min_max(view.screen_pos(origin, min), view.screen_pos(origin, max));
    let pad = TEXT_PAD * view.zoom;
    let row_h = (FONT_SIZE + 6.0) * view.zoom;
    let font = egui::FontId::proportional(FONT_SIZE * view.zoom);
    let dim = color.gamma_multiply(0.55);
    let clip = painter.with_clip_rect(frame.intersect(painter.clip_rect()));
    // Title.
    clip.text(
        egui::pos2(frame.min.x + pad, frame.min.y + pad + row_h / 2.0),
        egui::Align2::LEFT_CENTER,
        tl!("journal"),
        font.clone(),
        color,
    );
    let sep_y = frame.min.y + pad + row_h;
    clip.hline(
        frame.min.x + pad..=frame.max.x - pad,
        sep_y,
        egui::Stroke::new(1.0f32, dim),
    );
    let Some(list) = notes.get(&s.id) else {
        return;
    };
    let bullet = clip.layout_no_wrap("• ".to_owned(), font.clone(), color);
    let bullet_w = bullet.size().x;
    let wrap_w = (frame.width() - 2.0 * pad).max(20.0);
    // Entries start under the view-mode input strip.
    let mut y = sep_y + JOURNAL_INPUT_H + 2.0 * view.zoom;
    for n in journal_entries(list) {
        if n.status == 1 {
            // A day separator centered across the frame.
            let g = clip.layout_no_wrap(fmt_day(&n.content), font.clone(), dim);
            if y + row_h > frame.max.y - pad {
                break;
            }
            let w = g.size().x;
            clip.galley(egui::pos2((frame.min.x + frame.max.x - w) / 2.0, y), g, dim);
            y += row_h;
        } else {
            let g = clip.layout(
                n.content.clone(),
                font.clone(),
                color,
                (wrap_w - bullet_w).max(20.0),
            );
            // The "who - when" stamp sits right-aligned under the entry.
            let stamp = note_stamp(&n).map(|t| {
                clip.layout_no_wrap(
                    t,
                    egui::FontId::proportional(FONT_SIZE * 0.85 * view.zoom),
                    dim,
                )
            });
            let h = g.size().y + stamp.as_ref().map_or(0.0, |sg| sg.size().y);
            if y + h > frame.max.y - pad {
                break;
            }
            clip.galley(egui::pos2(frame.min.x + pad, y), bullet.clone(), color);
            clip.galley(egui::pos2(frame.min.x + pad + bullet_w, y), g, color);
            if let Some(sg) = stamp {
                let sw = sg.size().x;
                let sh = sg.size().y;
                clip.galley(egui::pos2(frame.max.x - pad - sw, y + h - sh), sg, dim);
            }
            y += h + 2.0 * view.zoom;
        }
    }
}

/// A mind-map node: a rounded-rect label, with a connector line to
/// its parent (the stroke id in `tag`) drawn edge-to-edge.
fn draw_mindmap(
    painter: &egui::Painter,
    board: &Board,
    notes: &std::collections::HashMap<String, Vec<Note>>,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
) {
    let Some((min, max)) = s.bounds() else {
        return;
    };
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let frame =
        egui::Rect::from_min_max(view.screen_pos(origin, min), view.screen_pos(origin, max));
    let pad = TEXT_PAD * view.zoom;
    // The connector from the parent's right edge to this node's left.
    if let Some(pid) = s.tag.as_deref() {
        if let Some((pmin, pmax)) = board.get(pid).and_then(|p| p.bounds()) {
            let pf = egui::Rect::from_min_max(
                view.screen_pos(origin, pmin),
                view.screen_pos(origin, pmax),
            );
            painter.line_segment(
                [pf.right_center(), frame.left_center()],
                egui::Stroke::new((1.5 * view.zoom).max(1.0), color.gamma_multiply(0.6)),
            );
        }
    }
    painter.rect_stroke(
        frame,
        (frame.height() / 4.0).min(14.0 * view.zoom),
        egui::Stroke::new((1.5 * view.zoom).max(1.0), color),
        egui::StrokeKind::Inside,
    );
    // The label lives in a type-MINDMAP note — `s.text` is the
    // un-migrated fallback.
    let text = notes
        .get(&s.id)
        .and_then(|v| {
            v.iter()
                .find(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_MINDMAP)
                .map(|n| n.content.clone())
        })
        .unwrap_or_else(|| s.text.clone());
    if !text.is_empty() {
        let font = egui::FontId::proportional(FONT_SIZE * view.zoom);
        let clip = painter.with_clip_rect(frame.shrink(pad).intersect(painter.clip_rect()));
        let g = clip.layout(text, font, color, (frame.width() - 2.0 * pad).max(20.0));
        let sz = g.size();
        clip.galley(
            egui::pos2(frame.center().x - sz.x / 2.0, frame.center().y - sz.y / 2.0),
            g,
            color,
        );
    }
}

/// A text frame: its contents come from the type-TEXT note (the
/// stroke's own `text` is the un-migrated fallback), wrapped and
/// clipped to the padded frame.
fn draw_text(
    painter: &egui::Painter,
    notes: &std::collections::HashMap<String, Vec<Note>>,
    s: &Stroke,
    view: View,
    origin: egui::Pos2,
) {
    draw_stroke(painter, s, view, origin);
    let Some((min, max)) = s.bounds() else {
        return;
    };
    let text = notes
        .get(&s.id)
        .and_then(|v| {
            v.iter()
                .find(|n| n.r#type == aswb_core::protocol::NOTE_TYPE_TEXT)
                .map(|n| n.content.clone())
        })
        .unwrap_or_else(|| s.text.clone());
    if text.is_empty() {
        return;
    }
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let font = egui::FontId::proportional(FONT_SIZE * view.zoom);
    let frame = egui::Rect::from_min_max(
        view.screen_pos(
            origin,
            Point {
                x: min.x + TEXT_PAD,
                y: min.y + TEXT_PAD,
            },
        ),
        view.screen_pos(
            origin,
            Point {
                x: max.x - TEXT_PAD,
                y: max.y - TEXT_PAD,
            },
        ),
    );
    if frame.is_positive() {
        let galley = painter.layout(text, font, color, frame.width());
        painter
            .with_clip_rect(frame.intersect(painter.clip_rect()))
            .galley(frame.min, galley, color);
    }
}

/// A digital clock: `HH:MM:SS` large over the ISO date, centered in
/// the frame — sliced out of `now_iso` (`YYYY-MM-DDThh:mm:ss±ZZ`).
fn draw_clock(painter: &egui::Painter, s: &Stroke, view: View, origin: egui::Pos2, now_iso: &str) {
    draw_stroke(painter, s, view, origin);
    let Some((min, max)) = s.bounds() else {
        return;
    };
    let color = egui::Color32::from_rgb(s.color[0], s.color[1], s.color[2]);
    let frame =
        egui::Rect::from_min_max(view.screen_pos(origin, min), view.screen_pos(origin, max));
    let time = now_iso.get(11..19).unwrap_or("--:--:--");
    let date = now_iso.get(..10).unwrap_or("----------");
    let time_font = egui::FontId::proportional(FONT_SIZE * 1.6 * view.zoom);
    let date_font = egui::FontId::proportional(FONT_SIZE * view.zoom);
    let tg = painter.layout_no_wrap(time.to_owned(), time_font, color);
    let dg = painter.layout_no_wrap(date.to_owned(), date_font, color.gamma_multiply(0.6));
    let (ts, ds) = (tg.size(), dg.size());
    let gap = 4.0 * view.zoom;
    // Nudged up so the alarm strip at the frame's bottom stays clear.
    let ty = frame.center().y - (ts.y + gap + ds.y) / 2.0 - 10.0 * view.zoom;
    let clip = painter.with_clip_rect(frame.intersect(painter.clip_rect()));
    clip.galley(egui::pos2(frame.center().x - ts.x / 2.0, ty), tg, color);
    clip.galley(
        egui::pos2(frame.center().x - ds.x / 2.0, ty + ts.y + gap),
        dg,
        color.gamma_multiply(0.6),
    );
}
