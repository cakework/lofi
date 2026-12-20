use super::*;
use crate::tui::run::{drain_run_batch, RUN_BATCH};

fn stale_job(id: u64, cmd: Option<&str>) -> lofi_core::session::replay::OutstandingJob {
    lofi_core::session::replay::OutstandingJob {
        id,
        cmd: cmd.map(str::to_owned),
    }
}

fn app_with_timers() -> App {
    let mut a = app();
    a.executor = Some(
        lofi_core::agent::ToolExecutor::in_memory("/ws")
            .with_timers(lofi_core::TimerRegistry::new()),
    );
    a
}

/// A one-shot timer due `due_in_ms` from now, owned by `owner`.
fn pending_timer(
    id: u64,
    due_in_ms: u64,
    owner: Option<&str>,
    message: &str,
) -> lofi_types::TimerRecord {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    lofi_types::TimerRecord {
        id,
        due_ms: now + due_in_ms,
        every_ms: None,
        message: Some(message.to_string()),
        owner: owner.map(str::to_owned),
    }
}

/// Draw one frame and return its text, one line per row.
fn screen(a: &mut App) -> String {
    use ratatui::Terminal;
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::tui::view::render(f, a)).unwrap();
    let buf = term.backend().buffer();
    let area = buf.area;
    (area.top()..area.bottom())
        .map(|y| {
            (area.left()..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_pending_timer_shows_a_row_above_the_input() {
    let mut a = app_with_timers();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    a.timers().unwrap().restore(&[lofi_types::TimerRecord {
        id: 3,
        due_ms: now + 7 * 3_600_000,
        every_ms: Some(12 * 3_600_000),
        message: Some("stand up".to_string()),
        owner: None,
    }]);
    let screen = screen(&mut a);
    let rows: Vec<&str> = screen.lines().collect();
    let row = rows
        .iter()
        .position(|r| r.contains("notify every 12h"))
        .unwrap_or_else(|| panic!("timer row missing: {screen}"));
    assert!(rows[row].contains("remaining"), "{}", rows[row]);
    // The row sits above the input panel, whose gutter opens with the bar.
    let panel = rows
        .iter()
        .position(|r| r.starts_with('▌'))
        .unwrap_or_else(|| panic!("panel missing: {screen}"));
    assert!(row < panel, "timer at {row}, panel at {panel}");
}

#[test]
fn the_dialog_opens_on_the_tab_its_command_names() {
    let mut a = app_with_timers();
    assert!(a.slash_command("/job"));
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Jobs)
    );
    assert!(a.slash_command("/subagent"));
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Subagents)
    );
    assert!(a.slash_command("/timer"));
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Timers)
    );
}

#[test]
fn tab_keys_cycle_and_numbers_jump() {
    let mut a = app_with_timers();
    a.open_background_modal(BackgroundTab::Subagents);
    let mut run = None;
    handle_event(&plain_key(KeyCode::Tab), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Jobs)
    );
    handle_event(&plain_key(KeyCode::Tab), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Timers)
    );
    // Wrapping past the last tab returns to the first.
    handle_event(&plain_key(KeyCode::Tab), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Subagents)
    );
    handle_event(&plain_key(KeyCode::Char('3')), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Timers)
    );
}

#[test]
fn j_and_k_move_the_row_and_leave_the_tab_alone() {
    let mut a = app_with_timers();
    let timers = a.timers().unwrap();
    for _ in 0..3 {
        timers.schedule_every(None, std::time::Duration::from_mins(1), None);
    }
    a.open_background_modal(BackgroundTab::Timers);
    a.refresh_background_modal();
    let mut run = None;
    handle_event(&plain_key(KeyCode::Char('j')), &mut a, None, &mut run);
    handle_event(&plain_key(KeyCode::Char('j')), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.timers.selected),
        Some(2),
        "j walks down the rows"
    );
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Timers),
        "j must not jump to the jobs tab"
    );
    handle_event(&plain_key(KeyCode::Char('k')), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.timers.selected),
        Some(1),
        "k walks back up"
    );
}

#[test]
fn switching_tabs_keeps_each_tabs_selection() {
    let mut a = app_with_timers();
    a.open_background_modal(BackgroundTab::Timers);
    let timers = a.timers().unwrap();
    for _ in 0..3 {
        timers.schedule_every(None, std::time::Duration::from_mins(1), None);
    }
    a.refresh_background_modal();
    let mut run = None;
    handle_event(&plain_key(KeyCode::Down), &mut a, None, &mut run);
    handle_event(&plain_key(KeyCode::Down), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.timers.selected),
        Some(2)
    );
    // A digit jumps to its tab, and the row list keeps its own selection.
    handle_event(&plain_key(KeyCode::Char('2')), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.tab),
        Some(BackgroundTab::Jobs)
    );
    assert_eq!(
        a.background_modal().map(|modal| modal.jobs.selected),
        Some(0)
    );
    handle_event(&plain_key(KeyCode::Char('3')), &mut a, None, &mut run);
    assert_eq!(
        a.background_modal().map(|modal| modal.timers.selected),
        Some(2)
    );
}

#[test]
fn x_stops_the_selected_timer_after_a_confirm() {
    let mut a = app_with_timers();
    let timers = a.timers().unwrap();
    timers.schedule_every(None, std::time::Duration::from_mins(1), None);
    a.open_background_modal(BackgroundTab::Timers);
    a.refresh_background_modal();
    let mut run = None;
    handle_event(&plain_key(KeyCode::Char('x')), &mut a, None, &mut run);
    assert!(
        a.background_modal()
            .is_some_and(|modal| modal.confirm.is_some()),
        "x arms a confirm"
    );
    // Anything but y cancels the armed kill.
    handle_event(&plain_key(KeyCode::Char('n')), &mut a, None, &mut run);
    assert_eq!(timers.listing().len(), 1, "n must not stop the timer");
    handle_event(&plain_key(KeyCode::Char('x')), &mut a, None, &mut run);
    handle_event(&plain_key(KeyCode::Char('y')), &mut a, None, &mut run);
    assert!(timers.listing().is_empty(), "y stops the timer");
}

#[test]
fn shift_x_asks_before_stopping_every_row_of_the_tab() {
    let mut a = app_with_timers();
    let timers = a.timers().unwrap();
    timers.schedule_every(None, std::time::Duration::from_mins(1), None);
    timers.schedule_every(None, std::time::Duration::from_secs(90), None);
    a.open_background_modal(BackgroundTab::Timers);
    a.refresh_background_modal();
    let mut run = None;
    handle_event(&plain_key(KeyCode::Char('X')), &mut a, None, &mut run);
    assert_eq!(timers.listing().len(), 2, "X must ask first");
    handle_event(&plain_key(KeyCode::Char('y')), &mut a, None, &mut run);
    assert_eq!(timers.listing().len(), 0);
}

#[test]
fn a_timer_row_names_the_run_that_owns_it() {
    let mut a = app_with_timers();
    a.timers().unwrap().restore(&[
        pending_timer(3, 60_000, Some("sub0abc"), "poll the build"),
        pending_timer(4, 120_000, None, "stretch"),
    ]);
    assert!(a.slash_command("/timer"));
    let screen = screen(&mut a);
    let rows: Vec<&str> = screen.lines().collect();
    let owned = rows
        .iter()
        .find(|row| row.contains("poll the build"))
        .unwrap_or_else(|| panic!("timer row missing: {screen}"));
    assert!(owned.contains("sub0abc"), "the row names its run: {owned}");
    let unowned = rows
        .iter()
        .find(|row| row.contains("stretch"))
        .unwrap_or_else(|| panic!("timer row missing: {screen}"));
    assert!(
        unowned.contains("session"),
        "a timer no run owns names the session: {unowned}"
    );
}

#[test]
fn x_stops_the_selected_timer_and_leaves_the_other_pending() {
    let mut a = app_with_timers();
    let timers = a.timers().unwrap();
    timers.restore(&[
        pending_timer(3, 60_000, None, "keep me"),
        pending_timer(4, 120_000, None, "stop me"),
    ]);
    a.open_background_modal(BackgroundTab::Timers);
    a.refresh_background_modal();
    let mut run = None;
    // Rows are soonest first, so the second row is the later timer.
    handle_event(&plain_key(KeyCode::Down), &mut a, None, &mut run);
    handle_event(&plain_key(KeyCode::Char('x')), &mut a, None, &mut run);
    handle_event(&plain_key(KeyCode::Char('y')), &mut a, None, &mut run);
    let left: Vec<u64> = timers.listing().iter().map(|timer| timer.id).collect();
    assert_eq!(left, vec![3], "only the selected timer stops");
    a.refresh_background_modal();
    assert_eq!(
        a.background_modal().map(|modal| modal.timers.rows.len()),
        Some(1),
        "the tab drops the row it stopped"
    );
}

#[test]
fn shift_x_clears_every_timer_of_the_tab() {
    let mut a = app_with_timers();
    let timers = a.timers().unwrap();
    timers.restore(&[
        pending_timer(3, 60_000, None, "keep me"),
        pending_timer(4, 120_000, Some("sub0abc"), "stop me"),
    ]);
    a.open_background_modal(BackgroundTab::Timers);
    a.refresh_background_modal();
    let mut run = None;
    handle_event(&plain_key(KeyCode::Char('X')), &mut a, None, &mut run);
    handle_event(&plain_key(KeyCode::Char('y')), &mut a, None, &mut run);
    assert!(timers.listing().is_empty(), "every timer stops");
    a.refresh_background_modal();
    assert_eq!(
        a.background_modal().map(|modal| modal.timers.rows.len()),
        Some(0),
        "the tab keeps no row"
    );
    let screen = screen(&mut a);
    assert!(screen.contains("no timers"), "{screen}");
}

#[test]
fn ctrl_b_opens_the_dialog_only_on_an_empty_prompt() {
    let mut a = app_with_timers();
    let mut run = None;
    a.set_input("typing".to_string());
    handle_event(&ctrl_key(KeyCode::Char('b')), &mut a, None, &mut run);
    assert!(
        a.background_modal().is_none(),
        "the readline binding keeps b"
    );
    a.set_input(String::new());
    handle_event(&ctrl_key(KeyCode::Char('b')), &mut a, None, &mut run);
    assert!(a.background_modal().is_some(), "ctrl+b opens the dialog");
}

#[test]
fn the_dialog_names_every_tab_and_lists_the_active_ones_rows() {
    let mut a = app_with_timers();
    let timers = a.timers().unwrap();
    timers.schedule_at(
        None,
        std::time::SystemTime::now() + std::time::Duration::from_mins(2),
        Some("poll the build".to_string()),
    );
    a.open_background_modal(BackgroundTab::Timers);
    let screen = screen(&mut a);
    for expected in [
        "Subagents (0)",
        "Jobs (0)",
        "Timers (1)",
        "poll the build",
        "once",
    ] {
        assert!(screen.contains(expected), "missing {expected}:\n{screen}");
    }
}

#[test]
fn an_empty_tab_says_so_while_the_others_keep_their_counts() {
    let mut a = app_with_timers();
    a.timers()
        .unwrap()
        .schedule_every(None, std::time::Duration::from_mins(1), None);
    a.open_background_modal(BackgroundTab::Jobs);
    let screen = screen(&mut a);
    assert!(screen.contains("no jobs"), "{screen}");
    assert!(screen.contains("Timers (1)"), "{screen}");
}

/// A transcript with only the header, ready to take events.
fn session_file(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("timers.jsonl");
    std::fs::write(
        &path,
        b"{\"type\":\"meta\",\"version\":1,\"created\":0,\"cwd\":\"\",\"model\":\"p/m\"}\n",
    )
    .unwrap();
    path
}

fn recorded_timers(path: &Path) -> Vec<lofi_types::TimerRecord> {
    let cursor = store::SessionCursor::open(path.to_path_buf()).unwrap();
    let snapshot = cursor.snapshot().unwrap();
    lofi_core::session::replay::timer_records_at(&cursor, &snapshot.index).unwrap()
}

fn timer_state_count(path: &Path) -> usize {
    store::SessionCursor::open(path.to_path_buf())
        .unwrap()
        .load_events()
        .unwrap()
        .iter()
        .filter(|event| matches!(event.kind, SessionEventKind::TimerState { .. }))
        .count()
}

#[test]
fn a_changed_timer_set_reaches_the_transcript_once() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().unwrap();
    let path = session_file(&dir);
    let mut a = app_with_timers();
    a.session.cursor = Some(store::SessionCursor::new(path.clone(), None));
    a.timers().unwrap().schedule_at(
        None,
        SystemTime::now() + Duration::from_mins(1),
        Some("check the build".into()),
    );
    a.record_timer_state();
    a.record_timer_state();
    assert_eq!(
        timer_state_count(&path),
        1,
        "an unchanged set records nothing new"
    );
    let records = recorded_timers(&path);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].message.as_deref(), Some("check the build"));
}

#[test]
fn a_repeating_timer_does_not_record_every_fire() {
    let dir = tempfile::tempdir().unwrap();
    let path = session_file(&dir);
    let mut a = app_with_timers();
    a.session.cursor = Some(store::SessionCursor::new(path.clone(), None));
    a.timers().unwrap().restore(&[lofi_types::TimerRecord {
        id: 2,
        due_ms: 1,
        every_ms: Some(1_000),
        message: Some("tick".into()),
        owner: None,
    }]);
    a.record_timer_state();
    assert_eq!(
        a.take_timer_notices().len(),
        1,
        "the missed interval fires once"
    );
    a.record_timer_state();
    assert_eq!(
        timer_state_count(&path),
        1,
        "an advanced next fire alone is not worth a record"
    );
}

#[test]
fn the_jobs_tab_names_a_job_the_previous_run_left() {
    let mut a = app();
    a.stale_jobs = vec![stale_job(7, Some("npm run dev"))];
    a.open_background_modal(BackgroundTab::Jobs);
    let screen = screen(&mut a);
    assert!(screen.contains("stale"), "{screen}");
    assert!(screen.contains("npm run dev"), "{screen}");
    assert!(
        !screen.contains("no command recorded"),
        "the row names what it ran: {screen}"
    );
    assert!(!screen.contains("no jobs"), "{screen}");
}

#[test]
fn a_stale_row_without_a_recorded_command_says_so() {
    let mut a = app();
    a.stale_jobs = vec![stale_job(7, None)];
    a.open_background_modal(BackgroundTab::Jobs);
    let screen = screen(&mut a);
    assert!(screen.contains("(no command recorded)"), "{screen}");
}

#[test]
fn a_new_session_drops_the_stale_jobs() {
    let mut a = app_with_timers();
    a.stale_jobs = vec![stale_job(7, None)];
    a.announce_stale_jobs(&[stale_job(7, None)]);
    a.reset_session_jobs();
    assert!(a.jobs_rows().is_empty());
    assert!(
        a.startup_notices.is_empty(),
        "the new session owes the model nothing from the old one"
    );
    assert!(!a.notices_in_flight);
}

#[test]
fn a_failed_timer_record_is_retried() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().unwrap();
    let mut a = app_with_timers();
    // A path whose parent is missing refuses the append.
    a.session.cursor = Some(store::SessionCursor::new(
        dir.path().join("gone").join("session.jsonl"),
        None,
    ));
    a.timers().unwrap().schedule_at(
        None,
        SystemTime::now() + Duration::from_mins(1),
        Some("wake".into()),
    );
    a.record_timer_state();
    assert!(
        a.timers_recorded.is_empty(),
        "an append that failed is not recorded"
    );
    let path = session_file(&dir);
    a.session.cursor = Some(store::SessionCursor::new(path.clone(), None));
    a.record_timer_state();
    assert_eq!(recorded_timers(&path).len(), 1);
}

#[test]
fn a_new_session_records_the_empty_set() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().unwrap();
    let path = session_file(&dir);
    let mut a = app_with_timers();
    a.session.cursor = Some(store::SessionCursor::new(path.clone(), None));
    a.timers().unwrap().schedule_at(
        None,
        SystemTime::now() + Duration::from_mins(1),
        Some("wake".into()),
    );
    a.record_timer_state();
    a.record_dropped_timers().unwrap();
    assert!(
        recorded_timers(&path).is_empty(),
        "the old transcript drops the set this session shed"
    );
    assert_eq!(timer_state_count(&path), 2);
}

#[test]
fn a_switch_adopts_the_recorded_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = session_file(&dir);
    let cursor = store::SessionCursor::open(path).unwrap();
    let mut events = [
        SessionEvent {
            id: String::new(),
            parent_id: None,
            kind: SessionEventKind::JobStarted {
                job_id: 9,
                cmd: Some("cargo watch".into()),
            },
        },
        SessionEvent {
            id: String::new(),
            parent_id: None,
            kind: SessionEventKind::TimerState {
                timers: vec![lofi_types::TimerRecord {
                    id: 4,
                    due_ms: 1,
                    every_ms: None,
                    message: Some("wake".into()),
                    owner: None,
                }],
            },
        },
    ];
    cursor.append_events(&mut events).unwrap();

    let snapshot = cursor.snapshot().unwrap();
    let mut a = app_with_timers();
    // A timer the outgoing session still held must not survive the switch.
    a.timers().unwrap().schedule_at(
        None,
        std::time::SystemTime::now() + std::time::Duration::from_mins(1),
        Some("outgoing".into()),
    );
    a.reset_session_jobs();
    let stale = a.adopt_recorded_work(&cursor, &snapshot.index).unwrap();
    assert_eq!(stale, vec![stale_job(9, Some("cargo watch"))]);
    assert_eq!(a.stale_jobs, stale);
    assert_eq!(
        a.timers().unwrap().records().len(),
        1,
        "a switch replaces the outgoing set instead of merging with it"
    );
    assert_eq!(a.timers().unwrap().listing()[0].id, 4);
    assert_eq!(a.timers_recorded.len(), 1);
}

fn cursor_with_open_job() -> (tempfile::TempDir, store::SessionCursor) {
    let dir = tempfile::tempdir().unwrap();
    let path = session_file(&dir);
    let cursor = store::SessionCursor::open(path).unwrap();
    let mut events = [SessionEvent {
        id: String::new(),
        parent_id: None,
        kind: SessionEventKind::JobStarted {
            job_id: 9,
            cmd: Some("cargo watch".into()),
        },
    }];
    cursor.append_events(&mut events).unwrap();
    (dir, cursor)
}

#[test]
fn a_stale_job_is_closed_after_a_resume_reports_it() {
    let (_dir, cursor) = cursor_with_open_job();
    let snapshot = cursor.snapshot().unwrap();
    let mut a = app();
    a.session.cursor = Some(cursor.clone());
    let stale = a.adopt_recorded_work(&cursor, &snapshot.index).unwrap();
    assert_eq!(stale, vec![stale_job(9, Some("cargo watch"))]);
    a.announce_stale_jobs(&stale);
    let notice = a.startup_notices[0].clone();
    a.notices_in_flight = true;

    // Before the notice reaches the transcript, a later resume still owes it.
    let snapshot = cursor.snapshot().unwrap();
    let mut b = app();
    let repeated = b.adopt_recorded_work(&cursor, &snapshot.index).unwrap();
    assert_eq!(
        repeated, stale,
        "a notice not yet delivered must not be dropped"
    );

    a.acknowledge_handover_notice(&AgentEvent::Prompt {
        prompt: notice,
        kind: PromptKind::Notice,
    });
    let snapshot = cursor.snapshot().unwrap();
    let mut c = app();
    let next = c.adopt_recorded_work(&cursor, &snapshot.index).unwrap();
    assert!(
        next.is_empty(),
        "a stale job is reported once, not on every resume: {next:?}"
    );
    assert_eq!(c.stale_jobs.len(), 0);
}

#[test]
fn a_branch_switch_before_the_notice_keeps_the_stale_jobs() {
    let (_dir, cursor) = cursor_with_open_job();
    let started = cursor.leaf_id().unwrap();
    let mut a = app_with_timers();
    a.session.cursor = Some(cursor.clone());

    // Select the branch with the open job start, then select it again before
    // the notice is delivered. An early close would land on the abandoned
    // branch and the second switch would find the finish anywhere, dropping
    // the notice.
    let snapshot = cursor.switch_branch(started.clone()).unwrap();
    a.adopt_selected_lineage_work(&cursor, &snapshot.index);
    assert_eq!(a.startup_notices.len(), 1);
    let snapshot = cursor.switch_branch(started).unwrap();
    a.adopt_selected_lineage_work(&cursor, &snapshot.index);
    assert_eq!(
        a.startup_notices.len(),
        1,
        "the stale notice must survive a second switch before delivery"
    );
    assert!(
        a.startup_notices[0].contains("jobs [9]"),
        "{:?}",
        a.startup_notices
    );

    let notice = a.startup_notices[0].clone();
    a.notices_in_flight = true;
    a.acknowledge_handover_notice(&AgentEvent::Prompt {
        prompt: notice,
        kind: PromptKind::Notice,
    });
    let snapshot = cursor.snapshot().unwrap();
    assert!(
        lofi_core::session::replay::outstanding_jobs_at(&cursor, &snapshot.index)
            .unwrap()
            .is_empty(),
        "the notice must close the stale start after delivery"
    );
}

#[test]
fn a_branch_switch_restores_an_overdue_timer_as_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let path = session_file(&dir);
    let cursor = store::SessionCursor::open(path).unwrap();
    let recorded = lofi_types::TimerRecord {
        id: 4,
        due_ms: 1,
        every_ms: None,
        message: Some("wake".into()),
        owner: None,
    };
    let mut events = [SessionEvent {
        id: String::new(),
        parent_id: None,
        kind: SessionEventKind::TimerState {
            timers: vec![recorded.clone()],
        },
    }];
    cursor.append_events(&mut events).unwrap();
    let snapshot = cursor.snapshot().unwrap();

    let mut a = app_with_timers();
    a.adopt_selected_lineage_work(&cursor, &snapshot.index);

    // A wake-up that came due while the other branch was showing was never
    // delivered, so selecting this branch owes it and restores it whole.
    let timers = a.timers().unwrap();
    assert_eq!(timers.records(), vec![recorded.clone()], "restored as is");
    assert_eq!(
        a.timers_recorded,
        vec![recorded],
        "the snapshot is what the branch holds"
    );
    let notices = timers.take_notices();
    assert_eq!(notices.len(), 1, "it fires once, not never: {notices:?}");
    assert!(
        notices[0].contains("wake"),
        "the message travels with it: {notices:?}"
    );
    assert!(timers.records().is_empty(), "a one-shot retires");
    assert!(timers.take_notices().is_empty(), "and never fires again");
}

#[test]
fn a_handover_warns_the_model_about_stale_job_ids() {
    let mut a = app();
    a.announce_stale_jobs(&[]);
    assert!(a.startup_notices.is_empty(), "no dead ids, no notice");
    a.announce_stale_jobs(&[stale_job(9, None), stale_job(12, None)]);
    assert_eq!(a.startup_notices.len(), 1);
    assert!(
        a.startup_notices[0].contains("jobs [9, c]"),
        "{:?}",
        a.startup_notices
    );
}

#[test]
fn a_handover_notice_stays_until_the_run_records_it() {
    let mut a = app();
    a.announce_stale_jobs(&[stale_job(7, None)]);
    let notice = a.startup_notices[0].clone();
    a.notices_in_flight = true;

    // Every run reports its model before it opens the turn, and every failure
    // publishes an error, so neither proves the notice is durable.
    a.acknowledge_handover_notice(&AgentEvent::ModelReported {
        id: "p/m".into(),
        display: "m".into(),
    });
    a.acknowledge_handover_notice(&AgentEvent::Error("open turn: broken".into()));
    assert_eq!(
        a.startup_notices,
        vec![notice.clone()],
        "a run that failed before recording keeps the notice for the next"
    );
    assert!(a.notices_in_flight);

    // Another notice in the same turn is not the one this copy stands for.
    a.acknowledge_handover_notice(&AgentEvent::Prompt {
        prompt: "budget is nearly spent".into(),
        kind: PromptKind::Notice,
    });
    assert_eq!(a.startup_notices, vec![notice.clone()]);

    a.acknowledge_handover_notice(&AgentEvent::Prompt {
        prompt: notice,
        kind: PromptKind::Notice,
    });
    assert_eq!(a.startup_notices.len(), 0);
    assert!(!a.notices_in_flight);
}

#[test]
fn a_notice_proves_itself_from_any_event_of_the_batch() {
    let mut a = app();
    a.announce_stale_jobs(&[stale_job(7, None)]);
    let notice = a.startup_notices[0].clone();
    a.notices_in_flight = true;
    // A turn announces itself and publishes its notice back to back, so the
    // waking event is usually the announcement, not the proof.
    let batch = vec![AgentEvent::Prompt {
        prompt: notice.clone(),
        kind: PromptKind::Notice,
    }];
    let mut queued = batch.into_iter();
    drain_run_batch(&mut a, AgentEvent::RunStart, || queued.next());
    assert!(
        a.startup_notices.is_empty(),
        "the drain acknowledges every event, not just the first: {:?}",
        a.startup_notices
    );
    assert!(!a.notices_in_flight);
}

/// Queue a handover notice behind `fillers` fillers and drain one batch woken
/// by a second copy of that notice. Two copies are queued because each one a
/// dispatched event acknowledges is removed, which makes the waking event as
/// visible as the last queued one. Returns how many events were fetched and
/// what is still queued.
fn drain_behind(app: &mut App, fillers: usize) -> (usize, Vec<AgentEvent>) {
    app.announce_stale_jobs(&[stale_job(7, None)]);
    app.announce_stale_jobs(&[stale_job(7, None)]);
    app.notices_in_flight = true;
    assert_eq!(app.startup_notices.len(), 2, "two copies to acknowledge");
    let notice = AgentEvent::Prompt {
        prompt: app.startup_notices[1].clone(),
        kind: PromptKind::Notice,
    };
    let mut queued = (0..fillers)
        .map(|_| AgentEvent::Text("filler".into()))
        .chain([notice.clone()]);
    let mut fetched = 0;
    drain_run_batch(app, notice, || {
        let event = queued.next();
        fetched += usize::from(event.is_some());
        event
    });
    (fetched, queued.collect())
}

#[test]
fn the_batch_cap_bounds_the_events_it_dispatches() {
    let mut a = app();
    // A full batch dispatches its first and its last event: both copies of the
    // notice are acknowledged, and nothing is fetched past the last one.
    let (fetched, rest) = drain_behind(&mut a, RUN_BATCH - 2);
    assert_eq!(fetched, RUN_BATCH - 1, "one full batch is fetched");
    assert!(
        a.startup_notices.is_empty(),
        "both ends of the batch ran: {:?}",
        a.startup_notices
    );
    assert!(!a.notices_in_flight);
    assert!(rest.is_empty());

    // One event past the cap stays in the channel untouched.
    let (fetched, rest) = drain_behind(&mut a, RUN_BATCH - 1);
    assert_eq!(
        fetched,
        RUN_BATCH - 1,
        "the wake plus the queue below the cap is one full batch"
    );
    assert_eq!(
        a.startup_notices.len(),
        1,
        "the swept batch acknowledges the wake only: {:?}",
        a.startup_notices
    );
    assert!(a.notices_in_flight);
    assert_eq!(rest.len(), 1, "the drain stopped at the cap");
    assert!(
        matches!(
            rest.first(),
            Some(AgentEvent::Prompt {
                kind: PromptKind::Notice,
                ..
            })
        ),
        "the queue still holds the notice: {rest:?}"
    );
}

#[test]
fn a_branch_switch_replaces_the_rows_and_the_pending_handover_notice() {
    let mut a = app();
    a.announce_stale_jobs(&[stale_job(7, None)]);
    a.stale_jobs = vec![stale_job(7, None)];
    a.present_lineage_job_reconciliation(&lofi_core::LineageJobReconciliation {
        killed: vec![12],
        stale: vec![stale_job(13, Some("cargo watch"))],
    });
    assert_eq!(
        a.stale_jobs,
        vec![stale_job(13, Some("cargo watch"))],
        "the rows describe the selected lineage, not the abandoned one"
    );
    assert_eq!(a.startup_notices.len(), 1, "{:?}", a.startup_notices);
    assert!(
        a.startup_notices[0].contains("jobs [d]"),
        "handles, not decimal ids: {:?}",
        a.startup_notices
    );
    assert!(
        !a.startup_notices[0].contains("session resumed"),
        "the resume notice named a job this lineage may never have started: {:?}",
        a.startup_notices
    );
    assert!(
        a.prompt_queue.is_empty(),
        "the notice rides the next prompt instead of starting a run"
    );
    assert!(
        a.notify
            .as_ref()
            .is_some_and(|n| n.msg.contains("killed 1") && n.msg.contains(": c")),
        "the toast names handles, not decimal ids: {:?}",
        a.notify
    );

    a.present_lineage_job_reconciliation(&lofi_core::LineageJobReconciliation::default());
    assert!(
        a.stale_jobs.is_empty(),
        "a lineage with nothing stale has no rows"
    );
    assert_eq!(a.startup_notices.len(), 0);
}

#[test]
fn a_new_session_reports_a_dropped_set_it_could_not_record() {
    use std::time::{Duration, SystemTime};
    let dir = tempfile::tempdir().unwrap();
    let mut a = app_with_timers();
    a.session.cursor = Some(store::SessionCursor::new(
        dir.path().join("gone").join("session.jsonl"),
        None,
    ));
    let timers = a.timers().unwrap();
    timers.schedule_at(
        None,
        SystemTime::now() + Duration::from_mins(1),
        Some("wake".into()),
    );
    a.timers_recorded = timers.records();
    assert!(
        a.record_dropped_timers().is_err(),
        "an append that failed is reported"
    );
    // `/new` sheds the timers either way; the warning is the transcript's.
    a.reset_session_jobs();
    assert_eq!(a.timers().unwrap().records().len(), 0);
    assert_eq!(a.timers_recorded.len(), 0);
}
