use serde::{Deserialize, Serialize};

/// Lifecycle state of one host-tracked checklist item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Done,
    Skipped,
    Failed,
}

impl TodoStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::InProgress)
    }

    #[must_use]
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Done)
    }

    /// Whether the item asks no more of the user: done or skipped. A failed
    /// item keeps asking, so its row stays on screen.
    #[must_use]
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Done | Self::Skipped)
    }
}

/// One item in the session's host-owned task checklist (`lofi.todo*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: u64,
    pub title: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl TodoItem {
    /// The item as tools and event streams report it. `id` is the base-36
    /// handle, so a consumer in JavaScript reads the same value the model
    /// does; the stored transcript keeps the raw integer for exact replay.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "id": crate::short_id(self.id),
            "title": self.title,
            "status": self.status,
        });
        if let (Some(note), Some(object)) = (&self.note, value.as_object_mut()) {
            object.insert("note".to_string(), serde_json::Value::String(note.clone()));
        }
        value
    }
}

/// Whether the checklist has nothing left for the live surfaces to show:
/// it holds at least one item and every item is done or skipped. The empty
/// checklist is unsettled so that callers can separate "no tasks" from
/// "tasks finished" and only hide for the latter.
#[must_use]
pub fn checklist_settled(items: &[TodoItem]) -> bool {
    !items.is_empty() && items.iter().all(|item| item.status.is_settled())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{checklist_settled, TodoItem, TodoStatus};

    fn item(title: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: 1,
            title: title.to_string(),
            status,
            note: None,
        }
    }

    #[test]
    fn checklist_settles_only_when_every_item_is_done_or_skipped() {
        assert!(!checklist_settled(&[]));
        assert!(checklist_settled(&[item("a", TodoStatus::Done)]));
        assert!(!checklist_settled(&[
            item("a", TodoStatus::Done),
            item("b", TodoStatus::Pending),
        ]));
        assert!(!checklist_settled(&[
            item("a", TodoStatus::Done),
            item("b", TodoStatus::InProgress),
        ]));
        assert!(checklist_settled(&[
            item("a", TodoStatus::Done),
            item("b", TodoStatus::Skipped),
        ]));
    }

    #[test]
    fn failed_item_keeps_the_checklist_unsettled() {
        assert!(!checklist_settled(&[
            item("a", TodoStatus::Done),
            item("b", TodoStatus::Failed),
        ]));
    }
}
