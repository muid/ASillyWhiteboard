//! How the UI talks to a backend: the desktop backend saves and loads the
//! board on disk on a worker thread; the web backend keeps it in memory.
//!
//! The UI sends [`Command`]s and drains [`Event`]s once per frame, so backends
//! do their work on threads (desktop) or inline (web) and never block a frame.

use std::path::PathBuf;

use crate::board::Board;

/// A whiteboard row in a database, as the picker shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct BoardRef {
    pub id: String,
    pub name: String,
}

/// A tag row — global, not tied to a board.
#[derive(Clone, Debug, PartialEq)]
pub struct Tag {
    pub id: String,
    pub name: String,
    pub created_on: Option<String>,
    pub modified_on: Option<String>,
}

/// `items.type` for a todo entry — the todo-list object's item kind.
pub const ITEM_TYPE_TODO: i64 = 1;
/// `items.type` for a bullet-list entry — the items object's kind.
pub const ITEM_TYPE_ITEMS: i64 = 2;
/// Dated entries from the calendar — name and due date like todos.
pub const ITEM_TYPE_EVENT: i64 = 3;
/// Well-known tag ids — ensured by the backend on every open.
pub const TAG_TODO: &str = "00000000-0000-4000-8000-000000000001";
pub const TAG_BULLET: &str = "00000000-0000-4000-8000-000000000002";
pub const TAG_EVENTS: &str = "00000000-0000-4000-8000-000000000003";

/// `notes.type` for a regular note hanging off an item.
pub const NOTE_TYPE_NOTE: i64 = 0;
/// `notes.type` for the one description note an item card shows.
pub const NOTE_TYPE_DESC: i64 = 1;
/// `notes.type` for a journal entry on a `StrokeKind::Journal`
/// object; `status` 1 marks a day separator (`content` is `yyyymmdd`).
pub const NOTE_TYPE_JOURNAL: i64 = 2;
/// `notes.type` for a text frame's contents — `idfk` is the
/// frame's stroke id.
pub const NOTE_TYPE_TEXT: i64 = 3;
/// `notes.type` for a mind-map node's label — `idfk` is the
/// node's stroke id.
pub const NOTE_TYPE_MINDMAP: i64 = 4;
/// `notes.type` for a bullet-list item's name — `idfk` is the
/// `items.id`.
pub const NOTE_TYPE_ITEM: i64 = 5;
/// `notes.type` for a todo-list item's name — `idfk` is the
/// `items.id`.
pub const NOTE_TYPE_TODO: i64 = 6;
/// An event item's name lives here, `idfk` = the item's `id`.
pub const NOTE_TYPE_EVENT: i64 = 7;

/// A `notes` row — a free text entry hanging off an object (`idfk`).
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub id: String,
    /// The object the note belongs to — an `items.id` today.
    pub idfk: String,
    /// [`NOTE_TYPE_NOTE`] or [`NOTE_TYPE_DESC`].
    pub r#type: i64,
    pub status: i64,
    pub content: String,
    pub created_on: Option<String>,
    pub modified_on: Option<String>,
    pub createdby: Option<String>,
    pub modifiedby: Option<String>,
}

/// A todo item row, as the canvas' todo lists show it.
#[derive(Clone, Debug, PartialEq)]
pub struct TodoItem {
    pub id: String,
    /// [`ITEM_TYPE_TODO`] — the kind of object the item belongs to.
    pub r#type: i64,
    /// The checkbox: `0` open, anything else done.
    pub status: i64,
    pub name: String,
    /// The tag grouping it into a list (`items.idtag`).
    pub tag: Option<String>,
    /// Bigger = more important; lists sort descending.
    pub priority: i64,
    /// `YYYY-MM-DD` — the item's deadline, if any.
    pub duedate: Option<String>,
    pub created_on: Option<String>,
    pub modified_on: Option<String>,
}

/// Asks the backend to do something. Results arrive later as [`Event`]s.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Persist the board — to `path`, or to the backend's default board
    /// file when `None`. `tags`/`items` go with it so a Save As into a
    /// fresh file carries the whole state, not just the drawing.
    Save {
        board: Board,
        path: Option<PathBuf>,
        tags: Vec<Tag>,
        items: Vec<TodoItem>,
    },
    /// Load a board — from `path`, or the last-saved default when `None`.
    /// `board_id` picks a whiteboard inside a multi-board file; `None`
    /// loads the first one (and every legacy file format).
    Load {
        path: Option<PathBuf>,
        board_id: Option<String>,
    },
    /// The file's change counter — every write bumps `meta.rev`, so
    /// polling this notices edits made by another app instance.
    CheckRev { path: Option<PathBuf> },
    /// The whiteboards stored in the file at `path` — empty for legacy
    /// or unreadable files.
    ListBoards {
        path: Option<PathBuf>,
        /// The launch file was given on the command line: the picker
        /// can't be dismissed without picking a board.
        must_pick: bool,
    },
    /// Delete a whiteboard and everything it owns: strokes, images,
    /// items.
    DeleteBoard {
        path: Option<PathBuf>,
        board_id: String,
    },
    /// The file's global tag list.
    ListTags { path: Option<PathBuf> },
    /// Create a tag. `now` stamps its created/modified dates.
    AddTag {
        path: Option<PathBuf>,
        name: String,
        now: String,
    },
    /// Rename a tag; `now` stamps `modified_on`.
    UpdateTag {
        path: Option<PathBuf>,
        id: String,
        name: String,
        now: String,
    },
    /// Delete a tag.
    RemoveTag { path: Option<PathBuf>, id: String },
    /// A board's todo items.
    ListItems {
        path: Option<PathBuf>,
        board_id: String,
    },
    /// Add a todo item under a tag; `type` is [`ITEM_TYPE_TODO`], `now`
    /// stamps its dates.
    AddItem {
        path: Option<PathBuf>,
        board_id: String,
        /// Client-generated id, so the caller can already attach
        /// notes; `None` lets the backend mint one.
        id: Option<String>,
        name: String,
        tag: String,
        r#type: i64,
        now: String,
    },
    /// Flip an item's checkbox; `now` stamps `modified_on`. `board_id`
    /// only scopes the refreshed [`Event::Items`].
    UpdateItem {
        path: Option<PathBuf>,
        board_id: String,
        id: String,
        status: i64,
        /// Some: the item also moves to this tag (drag between lists).
        tag: Option<String>,
        /// Some: the item's kind changes with the target list
        /// ([`ITEM_TYPE_TODO`]/[`ITEM_TYPE_ITEMS`]).
        r#type: Option<i64>,
        /// Some: rename the item.
        name: Option<String>,
        /// Some: set the due date — `""` clears it.
        duedate: Option<String>,
        now: String,
    },
    /// Reorder a list's items — `ids` is the full list in its new
    /// order; priorities are renumbered highest-first.
    ReorderItems {
        path: Option<PathBuf>,
        board_id: String,
        ids: Vec<String>,
        now: String,
    },
    /// The notes hanging off `idfk` — both the description and the
    /// regular notes of an item card.
    ListNotes { path: Option<PathBuf>, idfk: String },
    /// Attach a note to `idfk`; `type` is [`NOTE_TYPE_NOTE`] or
    /// [`NOTE_TYPE_DESC`].
    AddNote {
        path: Option<PathBuf>,
        idfk: String,
        r#type: i64,
        /// Journal day separators carry `1`, everything else `0`.
        status: i64,
        content: String,
        now: String,
    },
    /// Rewrite a note's content. `idfk` scopes the refreshed list.
    UpdateNote {
        path: Option<PathBuf>,
        id: String,
        idfk: String,
        content: String,
        now: String,
    },
    /// Delete a note. `idfk` scopes the refreshed list.
    RemoveNote {
        path: Option<PathBuf>,
        id: String,
        idfk: String,
    },
    /// Delete a todo item. `board_id` only scopes the refreshed list.
    RemoveItem {
        path: Option<PathBuf>,
        board_id: String,
        id: String,
    },
}

/// Something the backend wants the UI to know.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A board was loaded; it replaces the current one. `path` is where it
    /// came from, `rev` the file's change counter after the load.
    Loaded {
        board: Board,
        path: Option<PathBuf>,
        rev: i64,
    },
    /// The board was persisted; `path` is where it went, `rev` the
    /// new change counter.
    Saved { path: Option<PathBuf>, rev: i64 },
    /// Answer to `CheckRev` — the file's current change counter.
    Rev { rev: i64 },
    /// Answer to `ListBoards`: every whiteboard in that file. `rev`
    /// is the file's change counter at read time.
    Boards {
        path: Option<PathBuf>,
        boards: Vec<BoardRef>,
        /// The request asked for a forced pick — the picker stays
        /// open until a board is chosen or made.
        must_pick: bool,
        rev: i64,
    },
    /// Answer to `ListTags` — also sent after every tag change.
    Tags { tags: Vec<Tag>, rev: i64 },
    /// Answer to `ListItems` — also sent after every item change.
    Items { items: Vec<TodoItem>, rev: i64 },
    /// Answer to `ListNotes` — also sent after every note change.
    Notes {
        idfk: String,
        notes: Vec<Note>,
        rev: i64,
    },
    /// A job ended badly: what went wrong.
    Failed { message: String },
}

/// What a backend can do on this platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Saved boards survive the process (desktop disk). Without it a save
    /// lasts only until the tab or app closes.
    pub durable: bool,
}

/// The UI's view of a backend.
pub trait Backend {
    fn send(&mut self, command: Command);
    /// Events since the last call, oldest first.
    fn poll(&mut self) -> Vec<Event>;
    fn capabilities(&self) -> Capabilities;
}
