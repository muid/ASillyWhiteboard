//! The desktop backend: board persistence on a worker thread behind a
//! channel pair.
//!
//! [`NativeBackend`] is the UI-side handle: `send` queues a [`Command`],
//! `poll` drains whatever the worker has answered. The worker itself does
//! the file I/O, so a frame never pays for the disk. Each answer ends in the
//! `wake` callback the shell supplied, which asks egui for a repaint.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use aswb_core::board::{Board, Stroke, StrokeKind};
use aswb_core::protocol::{Backend, BoardRef, Capabilities, Command, Event, Note, Tag, TodoItem};

/// The database file the board is saved to and loaded from.
const BOARD_FILE: &str = "a-silly-whiteboard.aswb";
/// The pre-rename default file — kept in use when it's what the data
/// folder already holds.
const LEGACY_BOARD_FILE: &str = "whiteboard.awb";
/// The pre-rename data folder — migrated across on first run.
const LEGACY_DATA_DIR: &str = "Whiteboard";
/// The app's data folder under the OS data directory.
const DATA_DIR: &str = "ASillyWhiteboard";

/// One board per database file: its strokes in `seq` order, the pasted
/// images as BLOBs keyed by their stroke's id, and free-form metadata.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS strokes (
    id          TEXT PRIMARY KEY,
    seq         INTEGER NOT NULL,
    kind        TEXT NOT NULL,
    points      TEXT NOT NULL,
    color       TEXT NOT NULL,
    width       REAL NOT NULL,
    text        TEXT NOT NULL DEFAULT '',
    created_on  TEXT,
    modified_on TEXT,
    link_from   TEXT,
    link_to     TEXT,
    idwhiteboard TEXT,
    idtag        TEXT,
    iditem       TEXT REFERENCES items(id),
    createdby   TEXT REFERENCES users(id),
    modifiedby  TEXT REFERENCES users(id)
);
CREATE TABLE IF NOT EXISTS images (
    id  TEXT PRIMARY KEY REFERENCES strokes(id),
    png BLOB NOT NULL,
    idwhiteboard TEXT
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
    id    TEXT PRIMARY KEY,
    name  TEXT NOT NULL,
    email TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS whiteboards (
    id     TEXT PRIMARY KEY,
    name   TEXT NOT NULL,
    iduser TEXT NOT NULL REFERENCES users(id),
    zoom   REAL
);
CREATE TABLE IF NOT EXISTS items (
    id           TEXT PRIMARY KEY,
    type         INTEGER NOT NULL DEFAULT 0,
    status       INTEGER NOT NULL DEFAULT 0,
    name         TEXT NOT NULL DEFAULT '',
    duedate      TEXT,
    idwhiteboard TEXT REFERENCES whiteboards(id),
    idtag        TEXT REFERENCES tag(id),
    priority     INTEGER NOT NULL DEFAULT 0,
    created_on   TEXT,
    modified_on  TEXT,
    createdby    TEXT REFERENCES users(id),
    modifiedby   TEXT REFERENCES users(id)
);
-- Notes hang off any row: `type` says which table `idfk` points
-- into, so it can't be a declared FOREIGN KEY.
CREATE TABLE IF NOT EXISTS notes (
    id         TEXT PRIMARY KEY,
    idfk       TEXT,
    type       INTEGER NOT NULL DEFAULT 0,
    status     INTEGER NOT NULL DEFAULT 0,
    content    TEXT NOT NULL DEFAULT '',
    created_on TEXT,
    createdby  TEXT REFERENCES users(id),
    modified_on TEXT,
    modifiedby TEXT REFERENCES users(id)
);
CREATE INDEX IF NOT EXISTS idx_notes_content ON notes(content);
-- Tags are global: they name-categorize across boards, so no
-- idwhiteboard.
CREATE TABLE IF NOT EXISTS tag (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL DEFAULT '',
    created_on  TEXT,
    modified_on TEXT
);";

/// Newer schemas add columns older database files lack — add them in
/// place (`CREATE TABLE` alone won't patch an existing file).
fn migrate(conn: &rusqlite::Connection) -> DbResult<()> {
    for (table, col, def) in [
        ("strokes", "idwhiteboard", "TEXT"),
        ("images", "idwhiteboard", "TEXT"),
        ("whiteboards", "zoom", "REAL"),
        ("items", "idtag", "TEXT REFERENCES tag(id)"),
        ("items", "duedate", "TEXT"),
        ("items", "priority", "INTEGER NOT NULL DEFAULT 0"),
        ("items", "createdby", "TEXT REFERENCES users(id)"),
        ("items", "modifiedby", "TEXT REFERENCES users(id)"),
        ("strokes", "createdby", "TEXT REFERENCES users(id)"),
        ("strokes", "modifiedby", "TEXT REFERENCES users(id)"),
        ("strokes", "iditem", "TEXT REFERENCES items(id)"),
        ("strokes", "idtag", "TEXT"),
    ] {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        if !cols.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])?;
        }
    }
    // Well-known tags — events and friends anchor on them.
    for (id, name) in [
        (aswb_core::protocol::TAG_TODO, "Todo"),
        (aswb_core::protocol::TAG_BULLET, "Bulletlist"),
        (aswb_core::protocol::TAG_EVENTS, "Events"),
    ] {
        ensure_tag(conn, id, name)?;
    }
    Ok(())
}

/// A tag that must exist — created with `id`/`name` when missing.
fn ensure_tag(conn: &rusqlite::Connection, id: &str, name: &str) -> DbResult<()> {
    conn.execute(
        "INSERT OR IGNORE INTO tag (id, name, created_on, modified_on) \
         VALUES (?1, ?2, NULL, NULL)",
        rusqlite::params![id, name],
    )?;
    Ok(())
}

fn kind_str(k: StrokeKind) -> &'static str {
    match k {
        StrokeKind::Pen => "pen",
        StrokeKind::Line => "line",
        StrokeKind::Rect => "rect",
        StrokeKind::Ellipse => "ellipse",
        StrokeKind::Text => "text",
        StrokeKind::Image => "image",
        StrokeKind::Arrow => "arrow",
        StrokeKind::Todo => "todo",
        StrokeKind::Items => "items",
        StrokeKind::Item => "item",
        StrokeKind::Journal => "journal",
        StrokeKind::MindMap => "mindmap",
        StrokeKind::Clock => "clock",
        StrokeKind::Calendar => "calendar",
        StrokeKind::Upcoming => "upcoming",
        StrokeKind::Timer => "timer",
        StrokeKind::Countdown => "countdown",
        StrokeKind::Pomodoro => "pomodoro",
    }
}

fn kind_from(s: &str) -> StrokeKind {
    match s {
        "line" => StrokeKind::Line,
        "rect" => StrokeKind::Rect,
        "ellipse" => StrokeKind::Ellipse,
        "text" => StrokeKind::Text,
        "image" => StrokeKind::Image,
        "arrow" => StrokeKind::Arrow,
        "todo" => StrokeKind::Todo,
        "items" => StrokeKind::Items,
        "item" => StrokeKind::Item,
        "journal" => StrokeKind::Journal,
        "mindmap" => StrokeKind::MindMap,
        "clock" => StrokeKind::Clock,
        "calendar" => StrokeKind::Calendar,
        "upcoming" => StrokeKind::Upcoming,
        "timer" => StrokeKind::Timer,
        "countdown" => StrokeKind::Countdown,
        "pomodoro" => StrokeKind::Pomodoro,
        _ => StrokeKind::Pen,
    }
}

/// The UI-side half of the backend.
pub struct NativeBackend {
    to_worker: Sender<Command>,
    from_worker: Receiver<Event>,
    /// Kept so the handle's lifetime is owned here; the worker exits when
    /// `to_worker` drops.
    _worker: Option<JoinHandle<()>>,
}

impl NativeBackend {
    /// Starts the worker thread. `wake` runs after every event the worker
    /// posts — on the desktop that asks egui to repaint.
    pub fn new(wake: impl Fn() + Send + 'static) -> Self {
        let (to_worker, inbox) = channel::<Command>();
        let (outbox, from_worker) = channel::<Event>();
        let path = crate::paths::Paths::new(DATA_DIR, Some(LEGACY_DATA_DIR))
            .ok()
            .map(|p| {
                // A migrated data folder still holds the old file name —
                // keep using it rather than strand the board.
                let new = p.root().join(BOARD_FILE);
                let legacy = p.root().join(LEGACY_BOARD_FILE);
                if !new.exists() && legacy.exists() {
                    legacy
                } else {
                    new
                }
            });
        let worker = std::thread::Builder::new()
            .name("aswb-backend".into())
            .spawn(move || run(&inbox, &outbox, &wake, path));
        if let Err(e) = &worker {
            log::error!("could not start the backend thread: {e}");
        }
        Self {
            to_worker,
            from_worker,
            _worker: worker.ok(),
        }
    }
}

impl Backend for NativeBackend {
    fn send(&mut self, command: Command) {
        if let Err(e) = self.to_worker.send(command) {
            log::error!("the backend thread is gone: {e}");
        }
    }

    fn poll(&mut self) -> Vec<Event> {
        self.from_worker.try_iter().collect()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { durable: true }
    }
}

/// The worker's whole job: read commands, do the file I/O, wake the UI. Ends
/// when the UI side of the channel is dropped.
fn run(
    inbox: &Receiver<Command>,
    outbox: &Sender<Event>,
    wake: &dyn Fn(),
    default_path: Option<PathBuf>,
) {
    for command in inbox {
        let event = match command {
            Command::Save {
                board,
                path,
                tags,
                items,
            } => save(
                path.as_deref().or(default_path.as_deref()),
                &board,
                &tags,
                &items,
            ),
            Command::Load { path, board_id } => load(
                path.as_deref().or(default_path.as_deref()),
                board_id.as_deref(),
            ),
            Command::ListBoards { path, must_pick } => {
                list_boards(path.as_deref().or(default_path.as_deref()), must_pick)
            }
            Command::DeleteBoard { path, board_id } => {
                delete_board(path.as_deref().or(default_path.as_deref()), &board_id)
            }
            Command::CheckRev { path } => check_rev(path.as_deref().or(default_path.as_deref())),
            Command::ListTags { path } => {
                tag_op(path.as_deref().or(default_path.as_deref()), false, |_| {
                    Ok(())
                })
            }
            Command::AddTag { path, name, now } => {
                tag_op(path.as_deref().or(default_path.as_deref()), true, |conn| {
                    conn.execute(
                        "INSERT INTO tag (id, name, created_on, modified_on)
                         VALUES (?1, ?2, ?3, ?3)",
                        rusqlite::params![uuid::Uuid::new_v4().to_string(), name, now],
                    )?;
                    Ok(())
                })
            }
            Command::UpdateTag {
                path,
                id,
                name,
                now,
            } => tag_op(path.as_deref().or(default_path.as_deref()), true, |conn| {
                conn.execute(
                    "UPDATE tag SET name = ?2, modified_on = ?3 WHERE id = ?1",
                    rusqlite::params![id, name, now],
                )?;
                Ok(())
            }),
            Command::RemoveTag { path, id } => {
                tag_op(path.as_deref().or(default_path.as_deref()), true, |conn| {
                    // items.idtag is a foreign key — untag before the
                    // tag goes.
                    conn.execute(
                        "UPDATE items SET idtag = NULL WHERE idtag = ?1",
                        rusqlite::params![id],
                    )?;
                    conn.execute("DELETE FROM tag WHERE id = ?1", rusqlite::params![id])?;
                    Ok(())
                })
            }
            Command::ListItems { path, board_id } => item_op(
                path.as_deref().or(default_path.as_deref()),
                &board_id,
                false,
                |_| Ok(()),
            ),
            Command::AddItem {
                path,
                board_id,
                id,
                name,
                tag,
                r#type,
                now,
            } => item_op(
                path.as_deref().or(default_path.as_deref()),
                &board_id,
                true,
                |conn| {
                    let uid = ensure_user(conn)?;
                    // New items land at the bottom of their list.
                    let min: i64 = conn.query_row(
                        "SELECT COALESCE(MIN(priority), 1) FROM items
                         WHERE idtag = ?1 AND idwhiteboard = ?2",
                        rusqlite::params![tag, board_id],
                        |r| r.get(0),
                    )?;
                    conn.execute(
                        "INSERT INTO items
                         (id, type, status, name, idwhiteboard, idtag,
                          priority, created_on, modified_on,
                          createdby, modifiedby)
                         VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?8)",
                        rusqlite::params![
                            id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                            r#type,
                            name,
                            board_id,
                            // An empty tag is a NULL idtag — `""` isn't
                            // a row in `tag` and trips the FK.
                            Some(tag).filter(|t| !t.is_empty()),
                            min - 1,
                            now,
                            uid
                        ],
                    )?;
                    Ok(())
                },
            ),
            Command::ReorderItems {
                path,
                board_id,
                ids,
                now,
            } => item_op(
                path.as_deref().or(default_path.as_deref()),
                &board_id,
                true,
                |conn| {
                    let uid = ensure_user(conn)?;
                    let count = ids.len() as i64;
                    for (idx, id) in ids.iter().enumerate() {
                        conn.execute(
                            "UPDATE items SET priority = ?2, modified_on = ?3,
                             modifiedby = ?4 WHERE id = ?1",
                            rusqlite::params![id, count - idx as i64, now, uid],
                        )?;
                    }
                    Ok(())
                },
            ),
            Command::UpdateItem {
                path,
                board_id,
                id,
                status,
                tag,
                r#type,
                name,
                duedate,
                now,
            } => item_op(
                path.as_deref().or(default_path.as_deref()),
                &board_id,
                true,
                |conn| {
                    let uid = ensure_user(conn)?;
                    conn.execute(
                        "UPDATE items SET status = ?2, idtag = COALESCE(?3, idtag), \
                         modified_on = ?4, modifiedby = ?5, type = COALESCE(?6, type), \
                         name = COALESCE(?7, name), \
                         duedate = CASE WHEN ?8 IS NULL THEN duedate \
                                        ELSE NULLIF(?8, '') END \
                         WHERE id = ?1",
                        rusqlite::params![id, status, tag, now, uid, r#type, name, duedate],
                    )?;
                    Ok(())
                },
            ),
            Command::RemoveItem { path, board_id, id } => item_op(
                path.as_deref().or(default_path.as_deref()),
                &board_id,
                true,
                |conn| {
                    // strokes.iditem is a foreign key — detach cards
                    // before their item goes.
                    conn.execute(
                        "UPDATE strokes SET iditem = NULL WHERE iditem = ?1",
                        rusqlite::params![id],
                    )?;
                    conn.execute("DELETE FROM items WHERE id = ?1", rusqlite::params![id])?;
                    Ok(())
                },
            ),
            Command::ListNotes { path, idfk } => note_op(
                path.as_deref().or(default_path.as_deref()),
                &idfk,
                false,
                |_| Ok(()),
            ),
            Command::AddNote {
                path,
                idfk,
                r#type,
                status,
                content,
                now,
            } => note_op(
                path.as_deref().or(default_path.as_deref()),
                &idfk,
                true,
                |conn| {
                    let uid = ensure_user(conn)?;
                    conn.execute(
                        "INSERT INTO notes
                         (id, idfk, type, status, content,
                          created_on, createdby, modified_on, modifiedby)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?6, ?7)",
                        rusqlite::params![
                            uuid::Uuid::new_v4().to_string(),
                            idfk,
                            r#type,
                            status,
                            content,
                            now,
                            uid
                        ],
                    )?;
                    Ok(())
                },
            ),
            Command::UpdateNote {
                path,
                id,
                idfk,
                content,
                now,
            } => note_op(
                path.as_deref().or(default_path.as_deref()),
                &idfk,
                true,
                |conn| {
                    let uid = ensure_user(conn)?;
                    conn.execute(
                        "UPDATE notes SET content = ?2, modified_on = ?3,
                         modifiedby = ?4 WHERE id = ?1",
                        rusqlite::params![id, content, now, uid],
                    )?;
                    Ok(())
                },
            ),
            Command::RemoveNote { path, id, idfk } => note_op(
                path.as_deref().or(default_path.as_deref()),
                &idfk,
                true,
                |conn| {
                    conn.execute("DELETE FROM notes WHERE id = ?1", rusqlite::params![id])?;
                    Ok(())
                },
            ),
        };
        if outbox.send(event).is_err() {
            return;
        }
        wake();
    }
}

fn save(path: Option<&Path>, board: &Board, tags: &[Tag], items: &[TodoItem]) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return Event::Failed {
                message: format!("couldn't create {}: {e}", dir.display()),
            };
        }
    }
    match save_db(path, board, tags, items) {
        Ok(rev) => Event::Saved {
            path: Some(path.to_path_buf()),
            rev,
        },
        Err(e) => Event::Failed {
            message: format!("couldn't save {}: {e}", path.display()),
        },
    }
}

type DbResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Every writable open: fresh connection, a busy timeout so a second
/// instance writing at the same moment waits instead of erroring,
/// then the schema and column migrations.
fn connect(path: &Path) -> DbResult<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch(SCHEMA)?;
    migrate(&conn)?;
    Ok(conn)
}

/// The file's change counter — every write bumps it, so an instance
/// polling `meta.rev` can notice another instance's edits.
fn bump_rev(conn: &rusqlite::Connection) -> DbResult<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('rev', '1')
         ON CONFLICT(key) DO UPDATE
         SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        [],
    )?;
    Ok(())
}

/// The current change counter — `0` when nothing ever wrote it.
fn get_rev(conn: &rusqlite::Connection) -> DbResult<i64> {
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'rev'",
        [],
        |r| r.get(0),
    )
    .or(Ok(0))
}

/// The whole board in one transaction: strokes in order, image BLOBs,
/// metadata. Returns the new change counter.
fn save_db(path: &Path, board: &Board, tags: &[Tag], items: &[TodoItem]) -> DbResult<i64> {
    let mut conn = connect(path)?;
    let tx = conn.transaction()?;
    let user_id = ensure_user(&tx)?;
    // One database holds many boards — this save only touches the rows
    // of `board.id`'s own whiteboard. A new board gets a row named after
    // the file.
    let name = if board.name.is_empty() {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("whiteboard")
            .to_owned()
    } else {
        board.name.clone()
    };
    tx.execute(
        "INSERT INTO whiteboards (id, name, iduser, zoom)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET zoom = excluded.zoom, name = excluded.name",
        rusqlite::params![board.id, name, user_id, f64::from(board.zoom)],
    )?;
    // images.id references strokes.id — images go first or the stroke
    // delete trips the foreign key.
    tx.execute(
        "DELETE FROM images WHERE idwhiteboard = ?1",
        rusqlite::params![board.id],
    )?;
    tx.execute(
        "DELETE FROM strokes WHERE idwhiteboard = ?1",
        rusqlite::params![board.id],
    )?;
    // Tags and items ride along so a Save As into a fresh file carries
    // them — upserts, never wipes, so absent rows stay untouched. They
    // land before the strokes: `strokes.iditem` and `items.idtag` are
    // foreign keys and must find their rows already here.
    {
        // A real upsert, not REPLACE — REPLACE deletes and re-inserts,
        // and the momentary delete trips items.idtag's foreign key.
        let mut ins = tx.prepare(
            "INSERT INTO tag (id, name, created_on, modified_on)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name,
                 created_on = excluded.created_on,
                 modified_on = excluded.modified_on",
        )?;
        for t in tags {
            ins.execute(rusqlite::params![t.id, t.name, t.created_on, t.modified_on])?;
        }
    }
    {
        let mut ins = tx.prepare(
            "INSERT INTO items
             (id, type, status, name, idwhiteboard, idtag, priority,
              created_on, modified_on, createdby, modifiedby, duedate)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET type = excluded.type,
                 status = excluded.status, name = excluded.name,
                 idwhiteboard = excluded.idwhiteboard,
                 idtag = excluded.idtag, priority = excluded.priority,
                 created_on = excluded.created_on,
                 modified_on = excluded.modified_on,
                 createdby = excluded.createdby,
                 modifiedby = excluded.modifiedby,
                 duedate = excluded.duedate",
        )?;
        for i in items {
            ins.execute(rusqlite::params![
                i.id,
                i.r#type,
                i.status,
                i.name,
                board.id,
                i.tag,
                i.priority,
                i.created_on,
                i.modified_on,
                user_id,
                user_id,
                i.duedate,
            ])?;
        }
    }
    {
        let mut ins = tx.prepare(
            "INSERT INTO strokes
             (id, seq, kind, points, color, width, text,
              created_on, modified_on, link_from, link_to, idwhiteboard, idtag,
              createdby, modifiedby, iditem)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        )?;
        for (seq, s) in board.strokes.iter().enumerate() {
            ins.execute(rusqlite::params![
                s.id,
                seq as i64,
                kind_str(s.kind),
                serde_json::to_string(&s.points)?,
                serde_json::to_string(&s.color)?,
                f64::from(s.width),
                s.text,
                s.created_on,
                s.modified_on,
                s.from.as_ref().map(serde_json::to_string).transpose()?,
                s.to.as_ref().map(serde_json::to_string).transpose()?,
                board.id,
                s.tag,
                user_id,
                user_id,
                s.iditem,
            ])?;
        }
    }
    {
        let mut ins = tx.prepare("INSERT INTO images (id, png, idwhiteboard) VALUES (?1,?2,?3)")?;
        for s in &board.strokes {
            if s.kind == StrokeKind::Image && !s.image_png.is_empty() {
                ins.execute(rusqlite::params![s.id, s.image_png, board.id])?;
            }
        }
    }
    // Which app wrote the file — useful context when another instance's
    // version disagrees with what the file contains.
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('app', 'aswb')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [],
    )?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('app_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [env!("CARGO_PKG_VERSION")],
    )?;
    bump_rev(&tx)?;
    tx.commit()?;
    get_rev(&conn)
}

/// Deletes a whiteboard and everything it owns, then answers with the
/// remaining boards.
fn delete_board(path: Option<&Path>, board_id: &str) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    let result = (|| -> DbResult<(Vec<BoardRef>, i64)> {
        let mut conn = connect(path)?;
        let tx = conn.transaction()?;
        // Dependants first: images → strokes, then strokes → items,
        // then items → whiteboards — the foreign keys demand the order.
        tx.execute(
            "DELETE FROM images WHERE idwhiteboard = ?1",
            rusqlite::params![board_id],
        )?;
        tx.execute(
            "DELETE FROM strokes WHERE idwhiteboard = ?1",
            rusqlite::params![board_id],
        )?;
        tx.execute(
            "DELETE FROM items WHERE idwhiteboard = ?1",
            rusqlite::params![board_id],
        )?;
        tx.execute(
            "DELETE FROM whiteboards WHERE id = ?1",
            rusqlite::params![board_id],
        )?;
        bump_rev(&tx)?;
        tx.commit()?;
        let boards = conn
            .prepare("SELECT id, name FROM whiteboards ORDER BY rowid")?
            .query_map([], |r| {
                Ok(BoardRef {
                    id: r.get(0)?,
                    name: r.get(1)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok((boards, get_rev(&conn)?))
    })();
    match result {
        Ok((boards, rev)) => Event::Boards {
            path: Some(path.to_path_buf()),
            boards,
            must_pick: false,
            rev,
        },
        Err(e) => Event::Failed {
            message: format!("couldn't delete in {}: {e}", path.display()),
        },
    }
}

/// Runs a tag-table operation against the file, then answers with the
/// fresh tag list.
/// The default user — the OS login — created on first use. Works on a
/// `Transaction` too (it derefs to `Connection`).
fn ensure_user(conn: &rusqlite::Connection) -> DbResult<String> {
    let users: i64 = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
    if users == 0 {
        let name = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "user".to_owned());
        conn.execute(
            "INSERT INTO users (id, name, email) VALUES (?1, ?2, '')",
            rusqlite::params![uuid::Uuid::new_v4().to_string(), name],
        )?;
    }
    Ok(conn.query_row("SELECT id FROM users LIMIT 1", [], |r| r.get(0))?)
}

/// An item's board row must exist for the FK — items can be added
/// before the board itself is ever saved.
fn ensure_whiteboard(conn: &rusqlite::Connection, board_id: &str, path: &Path) -> DbResult<()> {
    if board_id.is_empty() {
        return Ok(());
    }
    let user_id = ensure_user(conn)?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("whiteboard");
    conn.execute(
        "INSERT OR IGNORE INTO whiteboards (id, name, iduser) VALUES (?1, ?2, ?3)",
        rusqlite::params![board_id, name, user_id],
    )?;
    Ok(())
}

fn tag_op(
    path: Option<&Path>,
    write: bool,
    op: impl FnOnce(&rusqlite::Connection) -> DbResult<()>,
) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    let result = (|| -> DbResult<(Vec<Tag>, i64)> {
        let conn = connect(path)?;
        op(&conn)?;
        if write {
            bump_rev(&conn)?;
        }
        let tags = conn
            .prepare("SELECT id, name, created_on, modified_on FROM tag ORDER BY name")?
            .query_map([], |r| {
                Ok(Tag {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    created_on: r.get(2)?,
                    modified_on: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok((tags, get_rev(&conn)?))
    })();
    match result {
        Ok((tags, rev)) => Event::Tags { tags, rev },
        Err(e) => Event::Failed {
            message: format!("tag operation on {} failed: {e}", path.display()),
        },
    }
}

/// Runs an item-table operation against the file, then answers with the
/// board's fresh item list.
fn item_op(
    path: Option<&Path>,
    board_id: &str,
    write: bool,
    op: impl FnOnce(&rusqlite::Connection) -> DbResult<()>,
) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    let result = (|| -> DbResult<(Vec<TodoItem>, i64)> {
        let conn = connect(path)?;
        ensure_whiteboard(&conn, board_id, path)?;
        op(&conn)?;
        if write {
            bump_rev(&conn)?;
        }
        let items = conn
            .prepare(
                "SELECT id, type, status, name, idtag, created_on, modified_on,
                        priority, duedate
                 FROM items WHERE idwhiteboard = ?1
                 ORDER BY priority DESC, rowid",
            )?
            .query_map(rusqlite::params![board_id], |r| {
                Ok(TodoItem {
                    id: r.get(0)?,
                    r#type: r.get(1)?,
                    status: r.get(2)?,
                    name: r.get(3)?,
                    tag: r.get(4)?,
                    created_on: r.get(5)?,
                    modified_on: r.get(6)?,
                    priority: r.get(7)?,
                    duedate: r.get(8)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok((items, get_rev(&conn)?))
    })();
    match result {
        Ok((items, rev)) => Event::Items { items, rev },
        Err(e) => Event::Failed {
            message: format!("item operation on {} failed: {e}", path.display()),
        },
    }
}

/// Runs a notes-table operation, then answers with the object's fresh
/// note list (`Event::Notes` scoped to `idfk`).
fn note_op(
    path: Option<&Path>,
    idfk: &str,
    write: bool,
    op: impl FnOnce(&rusqlite::Connection) -> DbResult<()>,
) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    let result = (|| -> DbResult<(Vec<Note>, i64)> {
        let conn = connect(path)?;
        op(&conn)?;
        if write {
            bump_rev(&conn)?;
        }
        let notes = conn
            .prepare(
                "SELECT id, idfk, type, status, content, created_on,
                        modified_on,
                        (SELECT name FROM users WHERE users.id = notes.createdby),
                        modifiedby
                 FROM notes WHERE idfk = ?1 ORDER BY created_on, rowid",
            )?
            .query_map(rusqlite::params![idfk], |r| {
                Ok(Note {
                    id: r.get(0)?,
                    idfk: r.get(1)?,
                    r#type: r.get(2)?,
                    status: r.get(3)?,
                    content: r.get(4)?,
                    created_on: r.get(5)?,
                    modified_on: r.get(6)?,
                    createdby: r.get(7)?,
                    modifiedby: r.get(8)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok((notes, get_rev(&conn)?))
    })();
    match result {
        Ok((notes, rev)) => Event::Notes {
            idfk: idfk.to_owned(),
            notes,
            rev,
        },
        Err(e) => Event::Failed {
            message: format!("note operation on {} failed: {e}", path.display()),
        },
    }
}

/// The file's change counter, read-only — the UI's poll for edits
/// made by another instance. A missing or legacy file counts `0`.
fn check_rev(path: Option<&Path>) -> Event {
    let rev = path
        .filter(|p| p.exists())
        .and_then(|p| rusqlite::Connection::open(p).ok())
        .and_then(|conn| get_rev(&conn).ok())
        .unwrap_or(0);
    Event::Rev { rev }
}

/// Every whiteboard in the file — the picker's list. Anything that
/// isn't a readable database answers empty; the `Load` fallback deals
/// with it.
fn list_boards(path: Option<&Path>, must_pick: bool) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    let (boards, rev) = if path.exists() {
        rusqlite::Connection::open(path)
            .and_then(|conn| {
                let boards = conn
                    .prepare("SELECT id, name FROM whiteboards ORDER BY rowid")?
                    .query_map([], |r| {
                        Ok(BoardRef {
                            id: r.get(0)?,
                            name: r.get(1)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((boards, get_rev(&conn).unwrap_or_default()))
            })
            .unwrap_or_default()
    } else {
        Default::default()
    };
    Event::Boards {
        path: Some(path.to_path_buf()),
        boards,
        must_pick,
        rev,
    }
}

fn load(path: Option<&Path>, board_id: Option<&str>) -> Event {
    let Some(path) = path else {
        return Event::Failed {
            message: "no data folder on this system".into(),
        };
    };
    if !path.exists() {
        return Event::Failed {
            message: "nothing saved yet".into(),
        };
    }
    // Older boards were single JSON files — try the database first.
    let result: DbResult<(Board, i64)> = load_db(path, board_id).or_else(|_| {
        let bytes = std::fs::read(path)?;
        Ok((serde_json::from_slice::<Board>(&bytes)?, 0))
    });
    match result {
        Ok((board, rev)) => Event::Loaded {
            board,
            path: Some(path.to_path_buf()),
            rev,
        },
        Err(e) => Event::Failed {
            message: format!("bad board file {}: {e}", path.display()),
        },
    }
}

type Row = (
    String,
    String,
    String,
    String,
    f64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn load_db(path: &Path, board_id: Option<&str>) -> DbResult<(Board, i64)> {
    let conn = connect(path)?;
    // The requested whiteboard — or the file's first. A legacy
    // single-board file has none: its strokes are unscoped and zoom
    // lived in `meta`.
    let wb = match board_id {
        Some(id) => conn
            .query_row(
                "SELECT id, name, zoom FROM whiteboards WHERE id = ?1",
                rusqlite::params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<f64>>(2)?.unwrap_or(1.0),
                    ))
                },
            )
            .ok(),
        None => conn
            .query_row(
                "SELECT id, name, zoom FROM whiteboards ORDER BY rowid LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<f64>>(2)?.unwrap_or(1.0),
                    ))
                },
            )
            .ok(),
    };
    let (wb_id, wb_name, zoom) = match wb {
        Some((id, name, z)) => (id, name, z),
        None => {
            let z = conn
                .query_row("SELECT value FROM meta WHERE key = 'zoom'", [], |r| {
                    r.get::<_, String>(0)
                })
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1.0);
            (String::new(), String::new(), z)
        }
    };
    // Pull the rows as text first so JSON errors surface cleanly.
    let row_map = |r: &rusqlite::Row| -> rusqlite::Result<Row> {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
            r.get(8)?,
            r.get(9)?,
            r.get(10)?,
            r.get(11)?,
        ))
    };
    const COLUMNS: &str = "id, kind, points, color, width, text,
                           created_on, modified_on, link_from, link_to, idtag, iditem";
    let rows: Vec<Row> = if wb_id.is_empty() {
        conn.prepare(&format!("SELECT {COLUMNS} FROM strokes ORDER BY seq"))?
            .query_map([], row_map)?
            .collect::<Result<_, _>>()?
    } else {
        conn.prepare(&format!(
            "SELECT {COLUMNS} FROM strokes WHERE idwhiteboard = ?1 ORDER BY seq"
        ))?
        .query_map(rusqlite::params![wb_id], row_map)?
        .collect::<Result<_, _>>()?
    };
    let mut board = Board::default();
    if !wb_id.is_empty() {
        board.id = wb_id;
    }
    board.name = wb_name;
    board.zoom = zoom as f32;
    for (id, kind, points, color, width, text, created_on, modified_on, from, to, tag, iditem) in
        rows
    {
        let mut s = Stroke {
            id,
            kind: kind_from(&kind),
            points: serde_json::from_str(&points)?,
            color: serde_json::from_str(&color)?,
            width: width as f32,
            text,
            created_on,
            modified_on,
            from: match from {
                Some(j) => Some(serde_json::from_str(&j)?),
                None => None,
            },
            to: match to {
                Some(j) => Some(serde_json::from_str(&j)?),
                None => None,
            },
            tag,
            iditem,
            ..Stroke::default()
        };
        // Early cards were stored as a 2-point rect — closed shapes
        // need the polygon for inside-hit tests.
        if s.kind == StrokeKind::Item && s.points.len() == 2 {
            s.points = aswb_core::board::shape_points(s.kind, s.points[0], s.points[1]);
        }
        if s.kind == StrokeKind::Image {
            if let Ok(png) = conn.query_row(
                "SELECT png FROM images WHERE id = ?1",
                rusqlite::params![s.id],
                |r| r.get::<_, Vec<u8>>(0),
            ) {
                s.image_png = png;
            }
        }
        board.strokes.push(s);
    }
    Ok((board, get_rev(&conn)?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use aswb_core::protocol::{Tag, TodoItem};
    use aswb_core::{Board, Stroke, StrokeKind};

    /// The foreign keys bite on order alone: images must go before the
    /// strokes they point at, items before the cards that name them —
    /// and upserts must not delete a row another table references.
    #[test]
    fn a_board_with_an_image_and_a_card_saves_twice() {
        let dir = std::env::temp_dir().join(format!("aswb-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.aswb");
        let mut board = Board::default();
        // A card stroke — `strokes.iditem` must resolve against `items`.
        board.add(Stroke {
            kind: StrokeKind::Item,
            iditem: Some("item-1".into()),
            ..Stroke::default()
        });
        // An image — `images.id` references the stroke's id.
        board.add(Stroke {
            kind: StrokeKind::Image,
            image_png: vec![137, 80, 78, 71],
            ..Stroke::default()
        });
        let tags = vec![Tag {
            id: "tag-1".into(),
            name: "one".into(),
            created_on: None,
            modified_on: None,
        }];
        let items = vec![TodoItem {
            id: "item-1".into(),
            r#type: 1,
            status: 0,
            name: "a todo".into(),
            tag: Some("tag-1".into()),
            priority: 0,
            duedate: None,
            created_on: None,
            modified_on: None,
        }];
        // The second save exercises the upsert paths on rows other
        // tables reference.
        assert!(save_db(&path, &board, &tags, &items).is_ok());
        assert!(save_db(&path, &board, &tags, &items).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
