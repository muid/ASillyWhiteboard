//! The web shell: the same [`BoardUi`] on a canvas, with a backend that keeps
//! the board in memory instead of the desktop's disk.
//!
//! This is the point of the architecture: `BoardUi`, the `Command`/`Event`
//! protocol and `aswb_core`'s board are unchanged — only the backend and the
//! `Host` differ.

use wasm_bindgen::JsCast;

use aswb_core::Board;
use aswb_core::protocol::{Backend, BoardRef, Capabilities, Command, Event, Note, Tag, TodoItem};
use aswb_ui_egui::{BoardUi, Host, Settings};

/// The web backend: keeps the board in this tab's memory — there is no disk
/// to persist to here.
#[derive(Default)]
struct WebBackend {
    pending: Vec<Event>,
    saved: Option<Board>,
    /// Session tags — nothing durable on the web.
    tags: Vec<Tag>,
    /// Session todo items.
    items: Vec<TodoItem>,
    /// Session notes, keyed by `idfk`.
    notes: Vec<Note>,
}

impl Backend for WebBackend {
    fn send(&mut self, command: Command) {
        match command {
            Command::Save {
                board, tags, items, ..
            } => {
                self.saved = Some(board);
                self.tags = tags;
                self.items = items;
                self.pending.push(Event::Saved { path: None, rev: 0 });
            }
            Command::Load { .. } => match &self.saved {
                Some(board) => self.pending.push(Event::Loaded {
                    board: board.clone(),
                    path: None,
                    rev: 0,
                }),
                None => self.pending.push(Event::Failed {
                    message: "nothing saved yet".into(),
                }),
            },
            // The tab's memory holds at most the one board being edited.
            Command::ListBoards { path, must_pick } => {
                let boards = self
                    .saved
                    .iter()
                    .map(|b| BoardRef {
                        id: b.id.clone(),
                        name: b.name.clone(),
                    })
                    .collect();
                self.pending.push(Event::Boards {
                    path,
                    boards,
                    must_pick,
                    rev: 0,
                });
            }
            Command::CheckRev { .. } => self.pending.push(Event::Rev { rev: 0 }),
            Command::DeleteBoard { board_id, path } => {
                if self.saved.as_ref().is_some_and(|b| b.id == board_id) {
                    self.saved = None;
                }
                let boards = self
                    .saved
                    .iter()
                    .map(|b| BoardRef {
                        id: b.id.clone(),
                        name: b.name.clone(),
                    })
                    .collect();
                self.pending.push(Event::Boards {
                    path,
                    boards,
                    must_pick: false,
                    rev: 0,
                });
            }
            Command::ListTags { .. } => {
                let tags = self.tags.clone();
                self.pending.push(Event::Tags { tags, rev: 0 });
            }
            Command::AddTag { name, .. } => {
                self.tags.push(Tag {
                    id: aswb_core::new_id(),
                    name,
                    created_on: None,
                    modified_on: None,
                });
                let tags = self.tags.clone();
                self.pending.push(Event::Tags { tags, rev: 0 });
            }
            Command::UpdateTag { id, name, .. } => {
                if let Some(t) = self.tags.iter_mut().find(|t| t.id == id) {
                    t.name = name;
                }
                let tags = self.tags.clone();
                self.pending.push(Event::Tags { tags, rev: 0 });
            }
            Command::RemoveTag { id, .. } => {
                self.tags.retain(|t| t.id != id);
                let tags = self.tags.clone();
                self.pending.push(Event::Tags { tags, rev: 0 });
            }
            Command::ListItems { .. } => {
                let items = self.items.clone();
                self.pending.push(Event::Items { items, rev: 0 });
            }
            Command::AddItem { id, name, tag, .. } => {
                // New items land at the bottom of their list.
                let min = self
                    .items
                    .iter()
                    .filter(|i| i.tag.as_deref() == Some(tag.as_str()))
                    .map(|i| i.priority)
                    .min()
                    .unwrap_or(1);
                self.items.push(TodoItem {
                    id: id.unwrap_or_else(aswb_core::new_id),
                    r#type: aswb_core::protocol::ITEM_TYPE_TODO,
                    status: 0,
                    name,
                    tag: Some(tag),
                    priority: min - 1,
                    duedate: None,
                    created_on: None,
                    modified_on: None,
                });
                let items = self.items.clone();
                self.pending.push(Event::Items { items, rev: 0 });
            }
            Command::UpdateItem {
                id,
                status,
                tag,
                r#type,
                name,
                duedate,
                ..
            } => {
                if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                    i.status = status;
                    if tag.is_some() {
                        i.tag = tag.clone();
                    }
                    if let Some(ty) = r#type {
                        i.r#type = ty;
                    }
                    if let Some(n) = name {
                        i.name = n;
                    }
                    if let Some(d) = duedate {
                        i.duedate = if d.is_empty() { None } else { Some(d) };
                    }
                }
                let items = self.items.clone();
                self.pending.push(Event::Items { items, rev: 0 });
            }
            Command::RemoveItem { id, .. } => {
                self.items.retain(|i| i.id != id);
                let items = self.items.clone();
                self.pending.push(Event::Items { items, rev: 0 });
            }
            Command::ListNotes { idfk, .. } => {
                let notes = self
                    .notes
                    .iter()
                    .filter(|n| n.idfk == idfk)
                    .cloned()
                    .collect();
                self.pending.push(Event::Notes {
                    idfk,
                    notes,
                    rev: 0,
                });
            }
            Command::AddNote {
                idfk,
                r#type,
                status,
                content,
                ..
            } => {
                self.notes.push(Note {
                    id: aswb_core::new_id(),
                    idfk: idfk.clone(),
                    r#type,
                    status,
                    content,
                    created_on: None,
                    modified_on: None,
                    createdby: None,
                    modifiedby: None,
                });
                let notes = self
                    .notes
                    .iter()
                    .filter(|n| n.idfk == idfk)
                    .cloned()
                    .collect();
                self.pending.push(Event::Notes {
                    idfk,
                    notes,
                    rev: 0,
                });
            }
            Command::UpdateNote {
                id, idfk, content, ..
            } => {
                if let Some(n) = self.notes.iter_mut().find(|n| n.id == id) {
                    n.content = content;
                }
                let notes = self
                    .notes
                    .iter()
                    .filter(|n| n.idfk == idfk)
                    .cloned()
                    .collect();
                self.pending.push(Event::Notes {
                    idfk,
                    notes,
                    rev: 0,
                });
            }
            Command::RemoveNote { id, idfk, .. } => {
                self.notes.retain(|n| n.id != id);
                let notes = self
                    .notes
                    .iter()
                    .filter(|n| n.idfk == idfk)
                    .cloned()
                    .collect();
                self.pending.push(Event::Notes {
                    idfk,
                    notes,
                    rev: 0,
                });
            }
            Command::ReorderItems { ids, .. } => {
                let count = ids.len() as i64;
                for (idx, id) in ids.iter().enumerate() {
                    if let Some(i) = self.items.iter_mut().find(|i| &i.id == id) {
                        i.priority = count - idx as i64;
                    }
                }
                let items = self.items.clone();
                self.pending.push(Event::Items { items, rev: 0 });
            }
        }
    }

    fn poll(&mut self) -> Vec<Event> {
        // Biggest priority first — most important on top.
        self.items.sort_by_key(|a| std::cmp::Reverse(a.priority));
        std::mem::take(&mut self.pending)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { durable: false }
    }
}

/// The web host: a browser can do most of the desktop `Host` things —
/// file dialogs excluded — so it gets the trait's defaults except the
/// clock, which `Date` provides.
struct WebHost;

impl Host for WebHost {
    fn now_iso(&self) -> String {
        js_sys::Date::new_0().to_iso_string().into()
    }
}

/// The eframe app on the canvas.
struct WebShell {
    ui: BoardUi,
}

impl eframe::App for WebShell {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ui.ui(ctx, &mut WebHost);
    }
}

/// Starts the app on the `#aswb-canvas` element in `index.html`.
pub fn start() {
    wasm_logger::init(wasm_logger::Config::default());
    let canvas = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("aswb-canvas"))
        .and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok());
    let Some(canvas) = canvas else {
        log::error!("index.html has no #aswb-canvas");
        return;
    };
    wasm_bindgen_futures::spawn_local(async move {
        let result = eframe::WebRunner::new()
            .start(
                canvas,
                eframe::WebOptions::default(),
                Box::new(|cc| {
                    Ok(Box::new(WebShell {
                        ui: BoardUi::new(
                            &cc.egui_ctx,
                            Box::new(WebBackend::default()),
                            Settings::default(),
                        ),
                    }))
                }),
            )
            .await;
        if let Err(e) = result {
            log::error!("{e:?}");
        }
    });
}
