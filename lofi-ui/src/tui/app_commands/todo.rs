use super::*;

impl App {
    /// `/todo`: open the task checklist dialog. Passive state, never blocking.
    pub(in crate::tui) fn open_todo_modal(&mut self) {
        let items = self.todos_snapshot();
        self.open_modal(ActiveModal::Todo(PickerList::new(items, 0)));
    }

    pub(in crate::tui) fn refresh_todo_modal(&mut self, items: Vec<lofi_types::TodoItem>) {
        let Some(ActiveModal::Todo(picker)) = self.modal.as_mut() else {
            return;
        };
        let selected_id = picker.current().map(|item| item.id);
        let selected = selected_id
            .and_then(|id| items.iter().position(|item| item.id == id))
            .unwrap_or_else(|| picker.selected.min(items.len().saturating_sub(1)));
        picker.items = items;
        picker.selected = selected;
        picker.clamp();
    }

    /// Persist `items` to the open session transcript if one exists.
    pub(in crate::tui) fn record_todo_state(&mut self, items: &[lofi_types::TodoItem]) {
        if let Some(cursor) = &self.session.cursor {
            if let Err(error) = cursor.record_todo_state(items) {
                self.notify(NotifyKind::Warn, format!("record task checklist: {error}"));
            }
        }
    }

    /// `/new` drops the checklist, so the previous transcript records an empty
    /// snapshot if it held any items.
    pub(in crate::tui) fn record_dropped_todos(&self) -> lofi_error::Result<()> {
        if self.todos_snapshot().is_empty() {
            return Ok(());
        }
        match &self.session.cursor {
            Some(cursor) => cursor.record_todo_state(&[]),
            None => Ok(()),
        }
    }

    fn todo_reminder_host_clear(&self) -> bool {
        !self.busy()
            && self.prompt_queue.is_empty()
            && self.startup_notices.is_empty()
            && self.running_jobs().is_empty()
            && !self.has_running_subagents()
            && self.mailbox_wake.is_none()
            && !self.has_unclaimed_mailbox_wake()
            && !self.modal_open()
    }

    pub(in crate::tui) fn todo_reminder_run_settled(&mut self, outcome: RunOutcome) {
        let items = self.todos_snapshot();
        self.todo_reminder.on_run_settled(outcome, &items);
    }

    pub(in crate::tui) fn take_todo_reminder_notice(&mut self) -> Option<String> {
        let items = self.todos_snapshot();
        let host_clear = self.todo_reminder_host_clear();
        self.todo_reminder.take_notice(&items, host_clear)
    }

    pub(in crate::tui) fn handle_todo_key(&mut self, k: &KeyEvent) -> bool {
        if matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
            self.close_modal();
            return true;
        }
        if let Some(ActiveModal::Todo(picker)) = self.modal.as_mut() {
            if picker.handle_nav_key(k, true) {
                return true;
            }
        }
        match k.code {
            KeyCode::Char('c') => {
                self.todo_compact = !self.todo_compact;
                let mode = if self.todo_compact {
                    "compact"
                } else {
                    "expanded"
                };
                self.notify(NotifyKind::Info, format!("task checklist: {mode}"));
                return true;
            }
            KeyCode::Char('x' | 'X') => {
                if let Some(reg) = self.todos() {
                    reg.clear();
                }
                self.resumed_todos.clear();
                self.record_todo_state(&[]);
                self.refresh_todo_modal(Vec::new());
                return true;
            }
            _ => {}
        }
        let target_status = match k.code {
            KeyCode::Char('s') => Some(lofi_types::TodoStatus::InProgress),
            KeyCode::Char('d') => Some(lofi_types::TodoStatus::Done),
            KeyCode::Char('f') => Some(lofi_types::TodoStatus::Failed),
            KeyCode::Char('p') => Some(lofi_types::TodoStatus::Pending),
            _ => None,
        };
        let Some(status) = target_status else {
            return true;
        };
        let selected_id = match self.modal.as_ref() {
            Some(ActiveModal::Todo(picker)) => picker.current().map(|item| item.id),
            _ => None,
        };
        let Some(id) = selected_id else {
            return true;
        };
        if let Some(reg) = self.todos() {
            match reg.set_status(id, status) {
                Ok(items) => {
                    self.record_todo_state(&items);
                    self.refresh_todo_modal(items);
                }
                Err(error) => self.notify(NotifyKind::Error, error.to_string()),
            }
        } else {
            if let Some(item) = self.resumed_todos.iter_mut().find(|i| i.id == id) {
                item.status = status;
            }
            let items = self.resumed_todos.clone();
            self.record_todo_state(&items);
            self.refresh_todo_modal(items);
        }
        true
    }
}
