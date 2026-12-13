//! Session-scoped host-owned task checklist behind `lofi.todoSet`,
//! `lofi.todoUpdate`, `lofi.todoAdd`, and `lofi.todoList`.
//!
//! The registry lives on [`crate::ToolSession`], broadcasts changes through
//! [`crate::ToolEvent::TodoUpdated`], and snapshots into the session
//! transcript via `SessionEventKind::TodoState`.
//!
//! Item ids come from the session [`IdSpace`], the same counter that mints
//! job, subagent, and timer handles, and reach the tools as base-36 strings.
//! A handle names one item and nothing else: list order is the checklist
//! order, never the id order.

use std::sync::{Arc, Mutex};

use lofi_error::{Error, Result};
use lofi_types::{parse_short_id, short_id, IdSpace, TodoItem, TodoStatus};
use serde_json::{json, Value};

use crate::tools::BuiltinTools;
use crate::ToolEvent;

const MAX_TODO_ITEMS: usize = 50;
const MAX_TITLE_CHARS: usize = 200;
const MAX_NOTE_CHARS: usize = 500;

#[derive(Debug, Default)]
struct TodoInner {
    items: Vec<TodoItem>,
    generation: u64,
}

/// How a [`TodoPatch`] updates an item's optional note.
#[derive(Debug, Clone, Default)]
pub enum NoteUpdate {
    #[default]
    Unchanged,
    Clear,
    Set(String),
}

/// One targeted mutation applied by [`TodoRegistry::update`].
#[derive(Debug, Clone)]
pub struct TodoPatch {
    pub id: u64,
    pub title: Option<String>,
    pub status: Option<TodoStatus>,
    pub note: NoteUpdate,
}

/// Per-session registry of checklist items. Cheap to clone; every clone shares
/// the same state across the sandbox, agent lifecycle, compaction hook, and UI.
#[derive(Clone, Debug)]
pub struct TodoRegistry {
    inner: Arc<Mutex<TodoInner>>,
    ids: IdSpace,
}

impl Default for TodoRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TodoRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::with_ids(IdSpace::new())
    }

    /// Build a registry that mints handles from `ids`, the space the rest of
    /// the session shares.
    #[must_use]
    pub fn with_ids(ids: IdSpace) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TodoInner::default())),
            ids,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TodoInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<TodoItem> {
        self.lock().items.clone()
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Replace the checklist with `entries` (empty clears it), keeping the
    /// id of every existing item whose title comes back. A title that did not
    /// appear before gets a fresh handle.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] when the item count, any title, or any note
    /// violates the checklist limits.
    pub fn set(&self, entries: Vec<(String, TodoStatus, Option<String>)>) -> Result<Vec<TodoItem>> {
        if entries.len() > MAX_TODO_ITEMS {
            return Err(Error::Tool(format!(
                "todoSet: at most {MAX_TODO_ITEMS} items allowed"
            )));
        }
        let mut validated = Vec::with_capacity(entries.len());
        for (title, status, note) in entries {
            let title = validate_title("todoSet", &title)?;
            let note = validate_note("todoSet", note.as_deref())?;
            validated.push((title, status, note));
        }

        let mut inner = self.lock();
        // Titles are what survive a re-declared list: the model re-sends the
        // whole checklist to change one status, so an item that keeps its
        // title keeps its handle and todoUpdate callers stay valid.
        let mut reusable: Vec<(String, u64)> = inner
            .items
            .iter()
            .map(|item| (item.title.clone(), item.id))
            .collect();
        let mut items = Vec::with_capacity(validated.len());
        for (title, status, note) in validated {
            let id = match reusable.iter().position(|(kept, _)| *kept == title) {
                Some(pos) => reusable.remove(pos).1,
                None => self.ids.next(),
            };
            items.push(TodoItem {
                id,
                title,
                status,
                note,
            });
        }
        inner.items.clone_from(&items);
        inner.generation = inner.generation.saturating_add(1);
        Ok(items)
    }

    /// Append one item, or insert it immediately after `after`.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] on invalid title/note, cap overflow, or unknown
    /// `after` id.
    pub fn add(
        &self,
        title: &str,
        status: TodoStatus,
        after: Option<u64>,
        note: Option<&str>,
    ) -> Result<(u64, Vec<TodoItem>)> {
        let title = validate_title("todoAdd", title)?;
        let note = validate_note("todoAdd", note)?;

        let mut inner = self.lock();
        if inner.items.len() >= MAX_TODO_ITEMS {
            return Err(Error::Tool(format!(
                "todoAdd: at most {MAX_TODO_ITEMS} items allowed"
            )));
        }
        let insert_at = match after {
            Some(after_id) => {
                let pos = inner
                    .items
                    .iter()
                    .position(|item| item.id == after_id)
                    .ok_or_else(|| {
                        Error::Tool(format!(
                            "todoAdd: unknown 'after' id {}",
                            short_id(after_id)
                        ))
                    })?;
                pos + 1
            }
            None => inner.items.len(),
        };
        let id = self.ids.next();
        inner.items.insert(
            insert_at,
            TodoItem {
                id,
                title,
                status,
                note,
            },
        );
        inner.generation = inner.generation.saturating_add(1);
        Ok((id, inner.items.clone()))
    }

    /// Atomically apply one or more patches by id. All ids and field values
    /// are validated before any mutation is committed.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] when `patches` is empty, any id is unknown, or
    /// any title/note is invalid.
    pub fn update(&self, patches: &[TodoPatch]) -> Result<Vec<TodoItem>> {
        if patches.is_empty() {
            return Err(Error::Tool("todoUpdate: updates must not be empty".into()));
        }
        let mut validated = Vec::with_capacity(patches.len());
        for patch in patches {
            let title = patch
                .title
                .as_deref()
                .map(|t| validate_title("todoUpdate", t))
                .transpose()?;
            let note = match &patch.note {
                NoteUpdate::Unchanged => NoteUpdate::Unchanged,
                NoteUpdate::Clear => NoteUpdate::Clear,
                NoteUpdate::Set(text) => match validate_note("todoUpdate", Some(text))? {
                    Some(cleaned) => NoteUpdate::Set(cleaned),
                    None => NoteUpdate::Clear,
                },
            };
            validated.push((patch.id, title, patch.status, note));
        }

        let mut inner = self.lock();
        let mut indices = Vec::with_capacity(validated.len());
        for (id, _, _, _) in &validated {
            let pos = inner
                .items
                .iter()
                .position(|item| item.id == *id)
                .ok_or_else(|| Error::Tool(format!("todoUpdate: unknown id {}", short_id(*id))))?;
            indices.push(pos);
        }

        for (pos, (_, title, status, note)) in indices.into_iter().zip(validated) {
            let item = &mut inner.items[pos];
            if let Some(title) = title {
                item.title = title;
            }
            if let Some(status) = status {
                item.status = status;
            }
            match note {
                NoteUpdate::Unchanged => {}
                NoteUpdate::Clear => item.note = None,
                NoteUpdate::Set(text) => item.note = Some(text),
            }
        }
        inner.generation = inner.generation.saturating_add(1);
        Ok(inner.items.clone())
    }

    /// Convenience for manual TUI status changes on one item.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] when `id` is unknown.
    pub fn set_status(&self, id: u64, status: TodoStatus) -> Result<Vec<TodoItem>> {
        self.update(&[TodoPatch {
            id,
            title: None,
            status: Some(status),
            note: NoteUpdate::Unchanged,
        }])
    }

    /// Replace the list from a persisted transcript snapshot. A restored
    /// handle is either older than this space's seed or one the space already
    /// handed out, and the counter only climbs, so minting cannot repeat one.
    pub fn restore(&self, items: Vec<TodoItem>) {
        let mut inner = self.lock();
        inner.items = items;
        inner.generation = inner.generation.saturating_add(1);
    }

    /// Drop every item from the checklist.
    pub fn clear(&self) {
        let mut inner = self.lock();
        if !inner.items.is_empty() {
            inner.items.clear();
            inner.generation = inner.generation.saturating_add(1);
        }
    }
}

fn validate_title(tool: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Tool(format!("{tool}: 'title' must not be empty")));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(Error::Tool(format!(
            "{tool}: 'title' exceeds {MAX_TITLE_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_note(tool: &str, raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_NOTE_CHARS {
        return Err(Error::Tool(format!(
            "{tool}: 'note' exceeds {MAX_NOTE_CHARS} characters"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_status(tool: &str, value: &Value) -> Result<TodoStatus> {
    let raw = value
        .as_str()
        .ok_or_else(|| Error::Tool(format!("{tool}: 'status' must be a string")))?;
    match raw {
        "pending" => Ok(TodoStatus::Pending),
        "in_progress" => Ok(TodoStatus::InProgress),
        "done" => Ok(TodoStatus::Done),
        "skipped" => Ok(TodoStatus::Skipped),
        "failed" => Ok(TodoStatus::Failed),
        other => Err(Error::Tool(format!(
            "{tool}: invalid status '{other}' (expected pending, in_progress, done, skipped, or failed)"
        ))),
    }
}

fn parse_optional_note(tool: &str, obj: &serde_json::Map<String, Value>) -> Result<NoteUpdate> {
    let Some(val) = obj.get("note") else {
        return Ok(NoteUpdate::Unchanged);
    };
    if val.is_null() {
        return Ok(NoteUpdate::Clear);
    }
    let text = val
        .as_str()
        .ok_or_else(|| Error::Tool(format!("{tool}: 'note' must be a string or null")))?;
    Ok(NoteUpdate::Set(text.to_string()))
}

/// Read an item handle. A string is base 36, the shape the tools report. A
/// number is the id itself, not its digits read as base 36: the stored
/// transcript still holds integers from before handles existed, and reading
/// `12` as base 36 would silently name item 38.
fn parse_item_id(tool: &str, field: &str, value: &Value) -> Result<u64> {
    let id = match value {
        Value::String(text) => parse_short_id(text),
        Value::Number(number) => number.as_u64(),
        _ => None,
    };
    id.filter(|id| *id > 0)
        .ok_or_else(|| Error::Tool(format!("{tool}: '{field}' must be a checklist id")))
}

/// One item as the tools report it: the handle is a base-36 string, the same
/// shape a job or subagent id has.
fn items_json(items: &[TodoItem]) -> Value {
    Value::Array(items.iter().map(TodoItem::to_json).collect())
}

fn parse_patch(value: &Value) -> Result<TodoPatch> {
    let obj = value
        .as_object()
        .ok_or_else(|| Error::Tool("todoUpdate: update entry must be an object".into()))?;
    let id = obj
        .get("id")
        .ok_or_else(|| Error::Tool("todoUpdate: missing required 'id'".into()))
        .and_then(|v| parse_item_id("todoUpdate", "id", v))?;
    let title = obj
        .get("title")
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| Error::Tool("todoUpdate: 'title' must be a string".into()))
        })
        .transpose()?;
    let status = obj
        .get("status")
        .map(|v| parse_status("todoUpdate", v))
        .transpose()?;
    let note = parse_optional_note("todoUpdate", obj)?;
    Ok(TodoPatch {
        id,
        title,
        status,
        note,
    })
}

fn unavailable_in_subagent() -> Value {
    json!({
        "ok": false,
        "status": "unavailable",
        "error": "todo tools are only available to the parent session",
    })
}

impl BuiltinTools {
    /// `lofi.todoSet({ items })`: declare, replace, or clear (`[]`) the
    /// session task checklist.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] when arguments are malformed or exceed limits.
    pub fn todo_set(&self, args: &Value) -> Result<Value> {
        if self.session.job_owner.is_some() {
            return Ok(unavailable_in_subagent());
        }
        let arr = args
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Tool("todoSet: 'items' must be an array".into()))?;
        let mut entries = Vec::with_capacity(arr.len());
        for entry in arr {
            if let Some(title) = entry.as_str() {
                entries.push((title.to_string(), TodoStatus::Pending, None));
                continue;
            }
            let obj = entry.as_object().ok_or_else(|| {
                Error::Tool(
                    "todoSet: each item must be a string or { title, status?, note? }".into(),
                )
            })?;
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Tool("todoSet: item missing string 'title'".into()))?;
            let status = obj
                .get("status")
                .map(|v| parse_status("todoSet", v))
                .transpose()?
                .unwrap_or(TodoStatus::Pending);
            let note = match parse_optional_note("todoSet", obj)? {
                NoteUpdate::Set(text) => Some(text),
                NoteUpdate::Unchanged | NoteUpdate::Clear => None,
            };
            entries.push((title.to_string(), status, note));
        }
        let items = self.session.todos.set(entries)?;
        self.emit(ToolEvent::TodoUpdated(items.clone()));
        Ok(json!({ "ok": true, "items": items_json(&items) }))
    }

    /// `lofi.todoUpdate({ id, status?, title?, note? } | { updates })`:
    /// atomically patch one or more checklist items by id.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] on malformed arguments or unknown ids.
    pub fn todo_update(&self, args: &Value) -> Result<Value> {
        if self.session.job_owner.is_some() {
            return Ok(unavailable_in_subagent());
        }
        let patches = if let Some(updates) = args.get("updates") {
            let arr = updates
                .as_array()
                .ok_or_else(|| Error::Tool("todoUpdate: 'updates' must be an array".into()))?;
            arr.iter().map(parse_patch).collect::<Result<Vec<_>>>()?
        } else {
            vec![parse_patch(args)?]
        };
        let items = self.session.todos.update(&patches)?;
        self.emit(ToolEvent::TodoUpdated(items.clone()));
        Ok(json!({ "ok": true, "items": items_json(&items) }))
    }

    /// `lofi.todoAdd({ title, status?, after?, note? })`: append or insert one
    /// checklist item.
    ///
    /// # Errors
    /// Returns [`Error::Tool`] on malformed arguments, unknown `after` id, or
    /// cap overflow.
    pub fn todo_add(&self, args: &Value) -> Result<Value> {
        if self.session.job_owner.is_some() {
            return Ok(unavailable_in_subagent());
        }
        let obj = args
            .as_object()
            .ok_or_else(|| Error::Tool("todoAdd: arguments must be an object".into()))?;
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Tool("todoAdd: missing required 'title'".into()))?;
        let status = obj
            .get("status")
            .map(|v| parse_status("todoAdd", v))
            .transpose()?
            .unwrap_or(TodoStatus::Pending);
        let after = obj
            .get("after")
            .filter(|v| !v.is_null())
            .map(|v| parse_item_id("todoAdd", "after", v))
            .transpose()?;
        let note = match parse_optional_note("todoAdd", obj)? {
            NoteUpdate::Set(text) => Some(text),
            NoteUpdate::Unchanged | NoteUpdate::Clear => None,
        };
        let (id, items) = self
            .session
            .todos
            .add(title, status, after, note.as_deref())?;
        self.emit(ToolEvent::TodoUpdated(items.clone()));
        Ok(json!({ "ok": true, "id": short_id(id), "items": items_json(&items) }))
    }

    /// `lofi.todoList()`: return the current session task checklist.
    #[must_use]
    pub fn todo_list(&self) -> Value {
        if self.session.job_owner.is_some() {
            return unavailable_in_subagent();
        }
        json!({ "ok": true, "items": items_json(&self.session.todos.snapshot()) })
    }
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::tools::BashEnv;
    use tempfile::tempdir;

    fn tools(job_owner: Option<&str>) -> BuiltinTools {
        let dir = tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let mut session = crate::ToolSession::new(
            dir.path().to_path_buf(),
            tmp,
            BashEnv::default(),
            crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig::default()),
        );
        session.job_owner = job_owner.map(str::to_string);
        // Keep tempdir alive only for the test setup; todo ops never touch disk.
        BuiltinTools::from_session(Arc::new(session))
    }

    /// The handle of item `index` in a tool reply.
    fn handle(reply: &Value, index: usize) -> String {
        reply["items"][index]["id"].as_str().unwrap().to_string()
    }

    fn handles(reply: &Value) -> Vec<String> {
        let items = reply["items"].as_array().unwrap();
        (0..items.len()).map(|i| handle(reply, i)).collect()
    }

    #[test]
    fn todo_set_update_add_list_and_clear_round_trip() {
        let t = tools(None);

        let set = t
            .todo_set(&json!({
                "items": [
                    "Read config",
                    { "title": "Implement API", "status": "in_progress", "note": "bind.rs" },
                    { "title": "Run tests", "status": "pending" }
                ]
            }))
            .unwrap();
        assert_eq!(set["ok"], json!(true));
        let items = set["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        let (read, api, tests) = (handle(&set, 0), handle(&set, 1), handle(&set, 2));
        assert_ne!(read, api, "each item gets its own handle");
        assert_ne!(api, tests);
        assert_eq!(items[0]["status"], json!("pending"));
        assert_eq!(items[1]["status"], json!("in_progress"));
        assert_eq!(items[1]["note"], json!("bind.rs"));

        // Multiple items can be in_progress concurrently (parallel fan-out).
        let updated = t
            .todo_update(&json!({
                "updates": [
                    { "id": &read, "status": "done" },
                    { "id": &tests, "status": "in_progress", "note": "cargo test" }
                ]
            }))
            .unwrap();
        assert_eq!(
            handles(&updated),
            vec![read.clone(), api.clone(), tests.clone()]
        );
        let items = updated["items"].as_array().unwrap();
        assert_eq!(items[0]["status"], json!("done"));
        assert_eq!(items[1]["status"], json!("in_progress"));
        assert_eq!(items[2]["status"], json!("in_progress"));
        assert_eq!(items[2]["note"], json!("cargo test"));

        // Clear the note with null and reword the title.
        let cleared_note = t
            .todo_update(&json!({ "id": &api, "title": "Implement bindings", "note": null }))
            .unwrap();
        assert_eq!(
            cleared_note["items"][1]["title"],
            json!("Implement bindings")
        );
        assert!(cleared_note["items"][1].get("note").is_none());

        // Insert after the first item.
        let added = t
            .todo_add(&json!({ "title": "Write docs", "after": &read }))
            .unwrap();
        let docs = added["id"].as_str().unwrap().to_string();
        assert_eq!(
            handles(&added),
            vec![read.clone(), docs.clone(), api.clone(), tests.clone()]
        );
        let seen = vec![read, docs, api, tests];

        // List matches the snapshot.
        let listed = t.todo_list();
        assert_eq!(handles(&listed), seen);

        // Clear with an empty todoSet, then a fresh title mints a new handle.
        let empty = t.todo_set(&json!({ "items": [] })).unwrap();
        assert_eq!(empty["items"], json!([]));
        let next = t.todo_set(&json!({ "items": ["Next task"] })).unwrap();
        assert!(
            !seen.contains(&handle(&next, 0)),
            "a new item does not reuse a dropped handle"
        );
    }

    #[test]
    fn todo_set_keeps_the_id_of_a_title_that_comes_back() {
        let t = tools(None);
        let first = t
            .todo_set(&json!({ "items": ["Read config", "Run tests"] }))
            .unwrap();
        let ids = handles(&first);

        // Re-declaring the same list with new statuses is a status edit, not a
        // renumbering: every title that comes back keeps its handle.
        let again = t
            .todo_set(&json!({
                "items": [
                    { "title": "Read config", "status": "done" },
                    { "title": "Run tests", "status": "in_progress" }
                ]
            }))
            .unwrap();
        assert_eq!(handles(&again), ids);
        assert_eq!(again["items"][0]["status"], json!("done"));

        let renamed = t
            .todo_set(&json!({ "items": ["Read config", "Run the tests"] }))
            .unwrap();
        assert_eq!(handle(&renamed, 0), ids[0]);
        assert_ne!(handle(&renamed, 1), ids[1], "a new title gets a new handle");
    }

    #[test]
    fn list_order_comes_from_the_checklist_not_the_ids() {
        let t = tools(None);
        let first = t.todo_set(&json!({ "items": ["one", "two"] })).unwrap();
        let (one, two) = (handle(&first, 0), handle(&first, 1));

        let flipped = t.todo_set(&json!({ "items": ["two", "one"] })).unwrap();
        assert_eq!(
            handles(&flipped),
            vec![two, one],
            "each id follows its title"
        );
    }

    #[test]
    fn todo_update_is_atomic_on_unknown_id() {
        let t = tools(None);
        let set = t.todo_set(&json!({ "items": ["Step 1"] })).unwrap();
        let err = t
            .todo_update(&json!({
                "updates": [
                    { "id": handle(&set, 0), "status": "done" },
                    { "id": "zzzz", "status": "done" }
                ]
            }))
            .unwrap_err();
        assert!(err.to_string().contains("unknown id zzzz"), "{err}");
        assert_eq!(t.todo_list()["items"][0]["status"], json!("pending"));
    }

    #[test]
    fn todo_restore_keeps_the_snapshot_ids() {
        let reg = TodoRegistry::new();
        reg.restore(vec![TodoItem {
            id: 12,
            title: "Restored".into(),
            status: TodoStatus::InProgress,
            note: None,
        }]);
        let (id, items) = reg
            .add("Follow-up", TodoStatus::Pending, None, None)
            .unwrap();
        assert_eq!(items[0].id, 12, "restore keeps stored ids");
        assert_ne!(id, 12, "a fresh handle never reuses a restored one");
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn a_json_number_names_the_stored_id_not_its_digits_in_base_36() {
        let t = tools(None);
        // A transcript written before handles existed stores integer ids, and
        // a caller echoing one back must reach that item: reading 12 as base
        // 36 would name item 38 instead.
        t.session.todos.restore(vec![TodoItem {
            id: 12,
            title: "Restored".into(),
            status: TodoStatus::InProgress,
            note: None,
        }]);
        let out = t
            .todo_update(&json!({ "id": 12, "status": "done" }))
            .unwrap();
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["items"][0]["title"], json!("Restored"));
        assert_eq!(out["items"][0]["status"], json!("done"));
    }

    #[test]
    fn subagents_get_unavailable_for_todo_tools() {
        let t = tools(Some("sub-1"));
        assert_eq!(
            t.todo_set(&json!({ "items": ["x"] })).unwrap()["status"],
            json!("unavailable")
        );
        assert_eq!(
            t.todo_update(&json!({ "id": "1", "status": "done" }))
                .unwrap()["status"],
            json!("unavailable")
        );
        assert_eq!(
            t.todo_add(&json!({ "title": "x" })).unwrap()["status"],
            json!("unavailable")
        );
        assert_eq!(t.todo_list()["status"], json!("unavailable"));
    }
}
