//! Decides when the host nudges the model about open checklist items.

use std::fmt::Write as _;

use lofi_core::AgentEvent;
use lofi_types::{short_id, TodoItem, TodoStatus};

pub(in crate::tui) const MAX_TODO_REMINDERS_PER_PROMPT: usize = 8;
const MAX_NOTICE_ITEMS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum RunOutcome {
    Finished,
    Cancelled,
    Failed,
}

impl RunOutcome {
    pub(super) fn from_event(event: &AgentEvent) -> Option<Self> {
        match event {
            AgentEvent::TurnEnd {
                safety_stop: false, ..
            } => Some(Self::Finished),
            AgentEvent::TurnCancelled { .. } => Some(Self::Cancelled),
            // A resumable context pressure stop continues by itself, so only
            // the non-resumable one ends the run here.
            AgentEvent::TurnEnd {
                safety_stop: true, ..
            }
            | AgentEvent::TurnFailed { .. }
            | AgentEvent::Error(_)
            | AgentEvent::ContextPressure { resume: false, .. } => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ReminderPhase {
    #[default]
    Idle,
    Due,
    Muted,
}

#[derive(Default)]
pub(in crate::tui) struct TodoReminder {
    phase: ReminderPhase,
    sent: usize,
    last_sent: Option<Vec<TodoItem>>,
}

impl TodoReminder {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn on_user_prompt(&mut self) {
        self.reset();
    }

    pub(super) fn on_run_settled(&mut self, outcome: RunOutcome, items: &[TodoItem]) {
        if outcome != RunOutcome::Finished {
            self.phase = ReminderPhase::Muted;
            return;
        }
        if self.phase == ReminderPhase::Muted {
            return;
        }
        self.phase = if !has_open(items) {
            ReminderPhase::Idle
        } else if self.sent >= MAX_TODO_REMINDERS_PER_PROMPT {
            ReminderPhase::Muted
        } else if self.last_sent.as_deref() == Some(items) {
            ReminderPhase::Idle
        } else {
            ReminderPhase::Due
        };
    }

    pub(super) fn take_notice(&mut self, items: &[TodoItem], host_clear: bool) -> Option<String> {
        if self.phase != ReminderPhase::Due || !host_clear {
            return None;
        }
        if !has_open(items) {
            self.phase = ReminderPhase::Idle;
            return None;
        }
        let text = notice_text(items);
        self.last_sent = Some(items.to_vec());
        self.sent += 1;
        self.phase = if self.sent >= MAX_TODO_REMINDERS_PER_PROMPT {
            ReminderPhase::Muted
        } else {
            ReminderPhase::Idle
        };
        Some(text)
    }
}

fn has_open(items: &[TodoItem]) -> bool {
    items.iter().any(|item| !item.status.is_settled())
}

fn notice_text(items: &[TodoItem]) -> String {
    let open: Vec<&TodoItem> = items
        .iter()
        .filter(|item| !item.status.is_settled())
        .collect();
    let count = |status| open.iter().filter(|item| item.status == status).count();
    let mut text = format!(
        "Todo reminder: {} open items remain ({} pending, {} in progress, {} failed).\n",
        open.len(),
        count(TodoStatus::Pending),
        count(TodoStatus::InProgress),
        count(TodoStatus::Failed),
    );
    for item in open.iter().take(MAX_NOTICE_ITEMS) {
        let _ = writeln!(
            text,
            "- [{}] {} ({})",
            short_id(item.id),
            item.title,
            item.status.as_str()
        );
    }
    if open.len() > MAX_NOTICE_ITEMS {
        let _ = writeln!(
            text,
            "- ... and {} more. Call lofi.todoList for the full list.",
            open.len() - MAX_NOTICE_ITEMS
        );
    }
    text.push_str(
        "Continue the open work, or mark items done or skipped with lofi.todoUpdate before ending the turn.",
    );
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use lofi_types::Usage;

    use super::*;

    fn item(id: u64, title: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id,
            title: title.to_string(),
            status,
            note: None,
        }
    }

    fn open_items(title: &str) -> Vec<TodoItem> {
        vec![item(1, title, TodoStatus::Pending)]
    }

    fn settle_and_take(reminder: &mut TodoReminder, items: &[TodoItem]) -> Option<String> {
        reminder.on_run_settled(RunOutcome::Finished, items);
        reminder.take_notice(items, true)
    }

    #[test]
    fn unchanged_snapshot_is_sent_once() {
        let mut reminder = TodoReminder::default();
        let items = open_items("a");
        assert!(settle_and_take(&mut reminder, &items).is_some());
        assert_eq!(settle_and_take(&mut reminder, &items), None);
        assert_eq!(reminder.sent, 1);
    }

    #[test]
    fn changed_snapshot_is_sent_again() {
        let mut reminder = TodoReminder::default();
        let mut items = open_items("a");
        assert!(settle_and_take(&mut reminder, &items).is_some());
        items[0].note = Some("progress".to_string());
        assert!(settle_and_take(&mut reminder, &items).is_some());
        assert_eq!(reminder.sent, 2);
    }

    #[test]
    fn settled_or_empty_list_is_not_sent() {
        let mut reminder = TodoReminder::default();
        let settled = vec![
            item(1, "a", TodoStatus::Done),
            item(2, "b", TodoStatus::Skipped),
        ];
        assert_eq!(settle_and_take(&mut reminder, &settled), None);
        assert_eq!(settle_and_take(&mut reminder, &[]), None);

        assert!(settle_and_take(&mut reminder, &open_items("a")).is_some());
        reminder.on_run_settled(RunOutcome::Finished, &open_items("b"));
        assert_eq!(reminder.take_notice(&[], true), None);
        assert_eq!(reminder.phase, ReminderPhase::Idle);
        assert_eq!(reminder.sent, 1);
    }

    #[test]
    fn failed_item_counts_as_open() {
        let mut reminder = TodoReminder::default();
        let items = vec![item(1, "a", TodoStatus::Failed)];
        let text = settle_and_take(&mut reminder, &items).unwrap();
        assert!(text.contains("- [1] a (failed)"), "{text}");
    }

    #[test]
    fn cancel_and_failure_mute_until_the_next_user_prompt() {
        for outcome in [RunOutcome::Cancelled, RunOutcome::Failed] {
            let mut reminder = TodoReminder::default();
            assert!(settle_and_take(&mut reminder, &open_items("a")).is_some());
            reminder.on_run_settled(outcome, &[]);
            assert_eq!(settle_and_take(&mut reminder, &open_items("b")), None);
            assert_eq!(reminder.phase, ReminderPhase::Muted);
            assert_eq!(reminder.sent, 1);
            reminder.on_user_prompt();
            assert!(settle_and_take(&mut reminder, &open_items("b")).is_some());
        }
    }

    #[test]
    fn user_prompt_and_reset_clear_all_state() {
        for clear in [TodoReminder::on_user_prompt, TodoReminder::reset] {
            let mut reminder = TodoReminder::default();
            let items = open_items("a");
            assert!(settle_and_take(&mut reminder, &items).is_some());
            clear(&mut reminder);
            assert_eq!(reminder.phase, ReminderPhase::Idle);
            assert_eq!(reminder.sent, 0);
            assert_eq!(reminder.last_sent, None);
            assert!(settle_and_take(&mut reminder, &items).is_some());
        }
    }

    #[test]
    fn busy_host_holds_the_due_reminder() {
        let mut reminder = TodoReminder::default();
        let items = open_items("a");
        reminder.on_run_settled(RunOutcome::Finished, &items);
        assert_eq!(reminder.take_notice(&items, false), None);
        assert_eq!(reminder.take_notice(&[], false), None);
        assert_eq!(reminder.phase, ReminderPhase::Due);
        assert_eq!(reminder.sent, 0);
        assert!(reminder.take_notice(&items, true).is_some());
    }

    #[test]
    fn snapshot_that_reverts_while_due_goes_idle() {
        let mut reminder = TodoReminder::default();
        assert!(settle_and_take(&mut reminder, &open_items("a")).is_some());
        reminder.on_run_settled(RunOutcome::Finished, &open_items("b"));
        assert_eq!(reminder.phase, ReminderPhase::Due);
        reminder.on_run_settled(RunOutcome::Finished, &open_items("a"));
        assert_eq!(reminder.phase, ReminderPhase::Idle);
        assert_eq!(reminder.take_notice(&open_items("a"), true), None);
    }

    #[test]
    fn caps_reminders_per_user_prompt() {
        let mut reminder = TodoReminder::default();
        for round in 0..MAX_TODO_REMINDERS_PER_PROMPT {
            let items = open_items(&round.to_string());
            assert!(settle_and_take(&mut reminder, &items).is_some());
            // Clearing the checklist must not refill the budget.
            reminder.on_run_settled(RunOutcome::Finished, &[]);
        }
        assert_eq!(MAX_TODO_REMINDERS_PER_PROMPT, 8);
        assert_eq!(settle_and_take(&mut reminder, &open_items("ninth")), None);
        assert_eq!(reminder.phase, ReminderPhase::Muted);
        reminder.on_user_prompt();
        assert!(settle_and_take(&mut reminder, &open_items("ninth")).is_some());
    }

    #[test]
    fn lists_at_most_ten_open_items() {
        let items: Vec<TodoItem> = (1..=12)
            .map(|id| item(id, &format!("task {id}"), TodoStatus::Pending))
            .collect();
        let exact = notice_text(&items[..10]);
        assert!(!exact.contains("more."), "{exact}");

        let text = notice_text(&items);
        assert_eq!(
            text.lines().filter(|line| line.starts_with("- [")).count(),
            10
        );
        assert!(text.contains("- [a] task 10 (pending)\n"), "{text}");
        assert!(!text.contains("task 11"), "{text}");
        assert!(
            text.contains("- ... and 2 more. Call lofi.todoList for the full list.\n"),
            "{text}"
        );
    }

    #[test]
    fn notice_text_has_exact_header_counts_and_footer() {
        let items = vec![
            item(1, "a", TodoStatus::Pending),
            item(2, "b", TodoStatus::Pending),
            item(3, "c", TodoStatus::Pending),
            item(36, "d", TodoStatus::InProgress),
            item(37, "e", TodoStatus::InProgress),
            item(38, "f", TodoStatus::Failed),
            item(39, "g", TodoStatus::Done),
            item(40, "h", TodoStatus::Skipped),
        ];
        assert_eq!(
            notice_text(&items),
            "Todo reminder: 6 open items remain (3 pending, 2 in progress, 1 failed).\n\
             - [1] a (pending)\n\
             - [2] b (pending)\n\
             - [3] c (pending)\n\
             - [10] d (in_progress)\n\
             - [11] e (in_progress)\n\
             - [12] f (failed)\n\
             Continue the open work, or mark items done or skipped with lofi.todoUpdate before ending the turn."
        );
    }

    #[test]
    fn outcome_from_event() {
        let turn_end = |safety_stop| AgentEvent::TurnEnd {
            model: "p/m".into(),
            elapsed_ms: 1,
            cost: 0.0,
            usage: Usage::default(),
            stop_reason: None,
            safety_stop,
        };
        let pressure = |resume| AgentEvent::ContextPressure {
            resume,
            elapsed_ms: 1,
            cost: 0.0,
            usage: Usage::default(),
        };
        let cancelled = AgentEvent::TurnCancelled {
            model: "p/m".into(),
            elapsed_ms: 1,
            cost: 0.0,
            usage: Usage::default(),
        };
        let failed = AgentEvent::TurnFailed {
            model: "p/m".into(),
            elapsed_ms: 1,
            error: "boom".to_string(),
            cost: 0.0,
            usage: Usage::default(),
        };
        for (event, expected) in [
            (turn_end(false), Some(RunOutcome::Finished)),
            (turn_end(true), Some(RunOutcome::Failed)),
            (cancelled, Some(RunOutcome::Cancelled)),
            (failed, Some(RunOutcome::Failed)),
            (
                AgentEvent::Error("boom".to_string()),
                Some(RunOutcome::Failed),
            ),
            (pressure(false), Some(RunOutcome::Failed)),
            (pressure(true), None),
            (AgentEvent::RunStart, None),
            (AgentEvent::TodoUpdated { items: Vec::new() }, None),
        ] {
            assert_eq!(RunOutcome::from_event(&event), expected, "{event:?}");
        }
    }
}
