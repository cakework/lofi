#[allow(clippy::wildcard_imports)]
use super::*;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

/// How many events one wake drains before it yields to the select loop.
pub(super) const RUN_BATCH: usize = 64;
const STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Dispatch at most `RUN_BATCH` events, the one that woke the loop included.
/// Returns the last outcome the batch ended a run with, or `None` when none
/// did.
///
/// Every event of the batch counts, not only the first: a turn announces
/// itself and publishes its notice prompts back to back, so the proof that a
/// handover notice is recorded usually rides the batch that announced the
/// run. A batch cut short leaves the rest in the channel; the next wake
/// drains them the same way.
pub(super) fn drain_run_batch(
    app: &mut App,
    first: AgentEvent,
    mut next: impl FnMut() -> Option<AgentEvent>,
) -> Option<program_status::Settled> {
    let mut settled = None;
    let mut event = Some(first);
    for index in 0..RUN_BATCH {
        let Some(e) = event.take() else { break };
        app.acknowledge_handover_notice(&e);
        if let Some(s) = program_status::settled(&e) {
            settled = Some(s);
        }
        let outcome = RunOutcome::from_event(&e);
        if let AgentEvent::UserShell {
            command,
            output,
            exit_code,
            signal,
            duration_ms,
            truncated,
            cancelled,
            exclude_from_context,
        } = e
        {
            let result = lofi_core::UserShellResult::from_session(
                command,
                output,
                exit_code,
                signal,
                duration_ms,
                truncated,
                cancelled,
            );
            finish_user_shell(app, result, exclude_from_context);
        } else {
            app.apply_event(e);
        }
        if let Some(outcome) = outcome {
            app.todo_reminder_run_settled(outcome);
        }
        if index + 1 < RUN_BATCH {
            event = next();
        }
    }
    settled
}

/// Cancel an in-flight run and wait for its recorder to flush. Aborting the
/// task skips that flush, so the deadline sits far beyond any healthy
/// round; the engine's cancel flag and idle timeout bound the wait on
/// their own. Returns true when aborted by deadline — quitting must not
/// silently lose the un-flushed suffix.
pub(crate) async fn settle_run_for_quit(run: RunHandle, timeout: Duration) -> bool {
    lofi_core::signal_cancel(&run.cancel);
    let RunHandle { handle, mut rx, .. } = run;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut aborted_by_deadline = false;
    loop {
        tokio::select! {
            ev = rx.recv() => {
                if ev.is_none() {
                    break;
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                aborted_by_deadline = true;
                break;
            },
        }
    }
    if aborted_by_deadline {
        handle.abort();
    } else {
        let _ = handle.await;
    }
    aborted_by_deadline
}

/// Settle the live run and save what was typed but never sent. Returns the
/// error the exit reports, if any.
pub(super) async fn finish_quit(
    app: &mut App,
    current_run: &mut Option<RunHandle>,
) -> Option<String> {
    let mut error = None;
    if let Some(r) = current_run.take() {
        // The worker creates a new session itself, and the loop adopts that
        // cursor only when it reads a run event. A quit that comes first
        // would save the queued prompts to a second, newer session, which
        // `--continue` then opens without the prompt the run recorded.
        let run_cursor = Arc::clone(&r.session_cursor);
        // A turn that never answered a cancel has no flush in
        // progress; waiting the full budget only delays the exit.
        let budget = if app.cancel_unacknowledged() {
            ABANDON_FLUSH_TIMEOUT
        } else {
            QUIT_FLUSH_TIMEOUT
        };
        if settle_run_for_quit(r, budget).await {
            error = Some("quit: run aborted before its final transcript write".to_string());
        }
        attach_run_cursor(app, &run_cursor);
    }
    // Record subagent spend that settled after the last turn flush;
    // the registry is dropped with the process after this.
    app.record_subagent_spend();
    // Queued prompts were never sent; quit must not silently drop
    // typed input.
    persist_unsent_prompts(app);
    error
}

/// Settle a run whose task ended but whose channel did not.
///
/// The loop waits for the event channel to close before it settles a run. A
/// sender clone that outlived the task (a `TurnIo` travels to worker threads)
/// keeps that channel open forever: the status line ticks, queued prompts
/// never start, and nothing reports the turn. Cancellation cannot break that
/// wait either: Escape and Ctrl-C only raise a flag that a live turn polls, so
/// the key press reaches nothing. Closing the receiver here ends the wait;
/// buffered events still arrive first.
pub(super) fn close_finished_run(current_run: &mut Option<RunHandle>) {
    if let Some(run) = current_run.as_mut() {
        if run.handle.is_finished() {
            run.rx.close();
        }
    }
}

pub(crate) struct RunHandle {
    pub(crate) handle: JoinHandle<()>,
    pub(crate) rx: Receiver<AgentEvent>,
    pub(crate) cancel: Arc<AtomicBool>,
    /// When set, the agent exits its round loop gracefully after the current
    /// round finishes (tool results in hand) so the TUI can pop the next
    /// queued prompt at the earliest opportunity — between rounds, not after
    /// the entire multi-round turn.
    pub(crate) preempt: Arc<AtomicBool>,
    pub(crate) session_cursor: Arc<std::sync::Mutex<Option<store::SessionCursor>>>,
    pub(crate) user_shell: Option<(String, bool)>,
}

pub(crate) fn attach_run_cursor(
    app: &mut App,
    run_cursor: &std::sync::Mutex<Option<store::SessionCursor>>,
) {
    if app.session.cursor.is_some() {
        return;
    }
    let cursor = run_cursor
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(cursor) = cursor {
        app.session.attach_cursor(cursor);
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RenderProfile {
    pub(crate) resize_events: usize,
    pub(crate) resize_batch_us: u128,
    pub(crate) resize_quiet_us: u128,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) turns: usize,
    pub(crate) frozen_turns: usize,
    pub(crate) collapsed_cache_hits: usize,
    pub(crate) collapsed_cache_misses: usize,
    pub(crate) collapsed_cache_entries: usize,
    pub(crate) collapsed_cache_bytes: usize,
    pub(crate) materialize_us: u128,
    pub(crate) width_changed: bool,
    pub(crate) ensure_frozen_us: u128,
    pub(crate) live_height_us: u128,
    pub(crate) viewport_cache_us: u128,
    pub(crate) frozen_window_us: u128,
    pub(crate) live_window_us: u128,
    pub(crate) log_total_us: u128,
}

#[derive(Debug, Default)]
pub(crate) struct ResizeState {
    pub(crate) deadline: Option<tokio::time::Instant>,
    pub(crate) started: Option<Instant>,
    pub(crate) last: Option<Instant>,
    pub(crate) events: usize,
}

pub(crate) struct TerminalGuard {
    pub(crate) terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    pub(crate) fn draw(
        &mut self,
        app: &mut App,
        resize_events: usize,
        resize_started: Option<Instant>,
        resize_last: Option<Instant>,
    ) -> Result<()> {
        app.transcript
            .collapsed_turns
            .get_mut()
            .reset_frame_profile();
        *app.render_profile = RenderProfile {
            resize_events,
            resize_batch_us: resize_started.map_or(0, |at| at.elapsed().as_micros()),
            resize_quiet_us: resize_last.map_or(0, |at| at.elapsed().as_micros()),
            ..RenderProfile::default()
        };
        let draw_started = Instant::now();
        let mut render_us = 0;
        let frame = self
            .terminal
            .draw(|f| {
                let render_started = Instant::now();
                view::render(f, app);
                render_us = render_started.elapsed().as_micros();
            })
            .map_err(Error::Io)?;
        let draw_us = draw_started.elapsed().as_micros();
        {
            let cache = app.transcript.collapsed_turns.get_mut();
            app.render_profile.collapsed_cache_hits = cache.frame_hits;
            app.render_profile.collapsed_cache_misses = cache.frame_misses;
            app.render_profile.collapsed_cache_entries = cache.map.len();
            app.render_profile.collapsed_cache_bytes = cache.retained_bytes;
            app.render_profile.materialize_us = cache.frame_materialize_us;
        }
        app.debug_render_timing(frame.area.width, frame.area.height, draw_us, render_us);
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            DisableFocusChange,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        tty_events::set_reports_enabled(false);
        let _ = disable_raw_mode();
    }
}

/// `agent` is `None` when no model is configured: the UI still launches and
/// shows `no_models_hint` in the log; submitting a prompt re-surfaces the
/// hint instead of running.
pub(crate) struct TuiLaunch {
    pub(crate) agent: Option<BackendRef>,
    pub(crate) model_label: String,
    pub(crate) thinking: ThinkingLevel,
    pub(crate) service_tier: ServiceTier,
    pub(crate) ui_theme: lofi_types::ThemeMode,
    pub(crate) session: SessionConfig,
    pub(crate) no_models_hint: Option<String>,
    pub(crate) ctx_limit: u64,
    pub(crate) compaction: lofi_types::CompactionConfig,
    pub(crate) switcher: Option<ModelSwitcher>,
    pub(crate) system_prompt: String,
}

pub(crate) async fn run(launch: TuiLaunch) -> Result<()> {
    tty_events::ensure_terminal_input().map_err(Error::Io)?;
    enable_raw_mode().map_err(Error::Io)?;
    let setup = (|| -> std::io::Result<_> {
        // Name the window and report the cwd before the first frame: a
        // terminal or a mux keeps the title it already holds until something
        // replaces it.
        window::announce(&launch.session.cwd);
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableFocusChange,
            EnableBracketedPaste
        )?;
        let backend = CrosstermBackend::new(stdout);
        Terminal::new(backend)
    })();
    let terminal = match setup {
        Ok(t) => t,
        Err(e) => {
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                DisableFocusChange,
                DisableMouseCapture,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode();
            return Err(Error::Io(e));
        }
    };

    let mut guard = TerminalGuard { terminal };
    let local = LocalSet::new();
    let result = std::panic::AssertUnwindSafe(local.run_until(async move {
        // `run_loop` exceeds clippy's large_futures stack limit.
        Box::pin(run_loop(&mut guard, launch)).await
    }))
    .catch_unwind()
    .await;
    match result {
        Ok(result) => result,
        Err(payload) => Err(Error::State(format!(
            "TUI panicked: {}",
            panic_message(payload.as_ref())
        ))),
    }
}

pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// A resumable hard-compact stop that ends without a continuation must not
/// leave a due reminder armed to start another turn.
pub(super) fn abandon_hard_compact_continue(app: &mut App, resume: bool) {
    if resume {
        app.todo_reminder_run_settled(RunOutcome::Failed);
    }
}

/// Record a run task join failure and mute the todo reminder unless the task
/// was a user-shell command, whose failure is not an agent turn.
pub(super) fn record_run_join_error(app: &mut App, was_user_shell: bool, text: String) -> String {
    app.apply_event(AgentEvent::Error(text.clone()));
    if !was_user_shell {
        app.todo_reminder_run_settled(RunOutcome::Failed);
    }
    text
}

/// Apply one message from the subagent notice channel. Returns true when the
/// screen must be redrawn.
fn handle_subagent_notice(
    app: &mut App,
    agent: Option<&BackendRef>,
    current_run: &mut Option<RunHandle>,
    notice: std::result::Result<lofi_core::SubagentNotice, RecvError>,
) -> bool {
    // Lagging skips ahead; Closed means the registry is gone, which outlives
    // the app only in tests.
    match notice {
        // A mailbox wake never preempts and never joins the prompt queue:
        // that turn may be the one that reads the mail, and a message from a
        // child must not cut the parent's own work short. The at-rest path
        // starts it instead.
        Ok(notice) if notice.kind == lofi_core::SubagentNoticeKind::Mailbox => {
            if app.has_unclaimed_mailbox_wake() {
                app.mailbox_wake = Some(notice.text);
                return true;
            }
        }
        Ok(notice) => {
            let queued = QueuedPrompt {
                text: notice.text,
                kind: lofi_types::PromptKind::Notice,
            };
            if app.busy() {
                app.prompt_queue.push(queued);
                if let Some(r) = current_run {
                    r.preempt.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            } else if agent.is_some() {
                spawn_prompt(app, agent, current_run, queued.text, queued.kind);
            }
            return true;
        }
        // A run notice lost to lag is recoverable through subagentStatus. An
        // untaken mailbox wake is not: the inbox stays nonempty, so no later
        // send raises another.
        Err(RecvError::Lagged(_)) => {
            if let Some(text) = app.lost_mailbox_wake() {
                app.mailbox_wake = Some(text);
                return true;
            }
        }
        Err(RecvError::Closed) => {}
    }
    false
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn run_loop(guard: &mut TerminalGuard, launch: TuiLaunch) -> Result<()> {
    let TuiLaunch {
        mut agent,
        model_label,
        thinking,
        service_tier,
        ui_theme: theme_mode,
        session,
        no_models_hint,
        ctx_limit,
        compaction,
        switcher,
        system_prompt,
    } = launch;
    let SessionConfig {
        sink,
        cursor,
        index,
        file_size,
        history_start,
        contiguous,
        cwd,
    } = session;
    let model_choices = switcher
        .as_ref()
        .map_or_else(Vec::new, ModelSwitcher::choices);
    let mut app = App::new(
        model_label,
        thinking,
        service_tier,
        ctx_limit,
        compaction,
        system_prompt,
    );
    if let Some(backend) = agent.as_ref() {
        app.model.selected_label =
            Some(format!("{}/{}", backend.name(), backend.selection().model));
    }
    app.model.choices = model_choices;
    app.lifecycle.set_workspace_root(cwd.clone());
    app.session = SessionState { sink, cursor, cwd };
    if let Some(cursor) = app.session.cursor.clone() {
        app.restore_indexed_session(&cursor, &index, file_size, history_start, contiguous)?;
        // Jobs whose started marker is on this lineage but whose terminal
        // marker is not (process died, or user /tree'd a fresh branch
        // elsewhere). Their ids are stale; surface that on the first agent
        // turn after resume so the model does not try to poll them. Also
        // takes the recorded timer set; re-armed below, once the agent hands
        // the registry over. Reuses the already-built lineage index; only a
        // started job with no release on this lineage costs a second index
        // read.
        let stale = app.adopt_recorded_work(&cursor, &index)?;
        app.announce_stale_jobs(&stale);
    }
    // The resume index is startup scratch. All persistent UI backing uses the
    // compact turn ranges/offsets built above and opens a fresh cursor snapshot
    // only for branch operations. Explicitly drop it before the event loop so
    // an async state-machine frame cannot retain thousands of ID strings.
    drop(index);
    lofi_types::memory::release_freed_memory();
    // Resume replay creates file-backed shells for every historical turn,
    // including the final one. Viewport materialization owns the bounded
    // display working set from this point onward.
    app.bump_render_epoch();
    app.model.no_models_hint = no_models_hint.clone();
    if let Some(hint) = no_models_hint {
        // Lead with the hint so the user sees why nothing will run.
        app.transcript.insert_turn(
            0,
            Turn {
                prompt: String::new(),
                kind: lofi_types::PromptKind::User,
                blocks: vec![Block::Error(hint)],
            },
        );
    }

    app.enable_debug_from_env();
    if app.debug.is_some() {
        app.debug_after_draw = Some("initial_draw");
    }

    let (confirm_tx, mut confirm_rx) =
        tokio::sync::mpsc::unbounded_channel::<lofi_core::ConfirmRequest>();
    if let Some(a) = agent.take() {
        let a = a.with_confirm_tx(confirm_tx.clone());
        let executor = a.tool_executor();
        // A resumed timer keeps the id the transcript lists, so the dialog
        // and `notifyCancel` manage the same timer the previous run scheduled.
        executor
            .timers()
            .restore(&std::mem::take(&mut app.resumed_timers));
        let resumed_todos = std::mem::take(&mut app.resumed_todos);
        if !resumed_todos.is_empty() {
            executor.todos().restore(resumed_todos);
        }
        app.lifecycle.set_todos(executor.todos());
        app.executor = Some(executor);
        agent = Some(a);
    }

    // Job notices are pulled from the registry on each tick, never pushed:
    // taking one is also what drops the job from the notification area, so
    // the line and the notice prompt change in one frame.
    let mut subagent_notice_rx = app
        .subagents()
        .as_ref()
        .map(lofi_core::SubagentRegistry::subscribe_notices);

    let (picker_load_tx, mut picker_load_rx) = tokio::sync::mpsc::unbounded_channel();
    app.picker_load_tx = Some(picker_load_tx);
    app.request_workspace_files();
    let (lifecycle_tx, mut lifecycle_rx) = tokio::sync::mpsc::unbounded_channel();
    app.lifecycle_tx = Some(lifecycle_tx);
    let mut current_run: Option<RunHandle> = None;
    // The terminal's own view of the program: one report per phase change.
    let mut status = program_status::ProgramStatus::new();
    // What the last run left behind. It stays on screen at rest until the
    // next run reports `working`.
    let mut settled = program_status::Settled::default();
    let mut events = tty_events::TtyEvents::start().map_err(Error::Io)?;
    app.update_theme(theme::ThemeEvent::SetMode(theme_mode));
    let mut sigwinch =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
            .map_err(Error::Io)?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(Error::Io)?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(Error::Io)?;
    let mut last_err: Option<String> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(TICK_MS));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut status_dirty = true;
    let mut last_draw_at: Option<Instant> = None;
    let mut stream_redraw_deadline: Option<tokio::time::Instant> = None;
    let mut resize = Box::<ResizeState>::default();
    // What the last drawn frame showed: a running background subagent's
    // line must leave the screen even when the settled run published no
    // terminal notice. The state is sampled at draw time, not at tick
    // time, so a run drawn between ticks and settled before the next one
    // is still caught.
    let mut subagents_shown = false;
    // Same for the notification area: a job spawned with `notify: false`
    // leaves it with no notice to react to, so the tick compares the lines
    // of the last frame against the registry to take the stale one off.
    let mut jobs_shown = false;
    loop {
        status_dirty |= dirty;
        if dirty && resize.deadline.is_none() && stream_redraw_deadline.is_none() {
            // Bracket the draw: a run that starts or settles while the
            // frame builds must still count as shown, or its status line
            // could stay on screen forever.
            let running_before = app.has_running_subagents();
            guard.draw(&mut app, resize.events, resize.started, resize.last)?;
            last_draw_at = Some(Instant::now());
            subagents_shown = running_before || app.has_running_subagents();
            if resize.deadline.is_none() {
                resize.started = None;
                resize.last = None;
                resize.events = 0;
            }
            if let Some(event) = app.debug_after_draw.take() {
                app.debug_sample(event);
            }
            dirty = if let Some(alert) = app.take_transcript_alert() {
                app.notify(NotifyKind::Error, alert);
                true
            } else {
                false
            };
            status_dirty |= dirty;
        }

        tokio::select! {
            ev = async {
                match &mut current_run {
                    Some(r) => r.rx.recv().await,
                    None => std::future::pending::<Option<AgentEvent>>().await,
                }
            } => {
                if let Some(e) = ev {
                    if let Some(active) = app.active_run.as_mut() {
                        active.event_at = Instant::now();
                    }
                    if let Some(run) = current_run.as_ref() {
                        attach_run_cursor(&mut app, &run.session_cursor);
                    }
                    let batch_settled = drain_run_batch(&mut app, e, || {
                        current_run
                            .as_mut()
                            .and_then(|run| run.rx.try_recv().ok())
                    });
                    if let Some(s) = batch_settled {
                        settled = s;
                        stream_redraw_deadline = None;
                    } else if last_draw_at
                        .is_some_and(|at| at.elapsed() < STREAM_FRAME_INTERVAL)
                        && stream_redraw_deadline.is_none()
                    {
                        stream_redraw_deadline =
                            Some(tokio::time::Instant::now() + STREAM_FRAME_INTERVAL);
                    }
                    // If there's a queued prompt, signal the agent to
                    // exit its round loop after the current round so the
                    // queued prompt is sent at the earliest opportunity.
                    // The flag is only checked between rounds (after tool
                    // results are in hand), so setting it during streaming
                    // or tool execution is safe.
                    if !app.prompt_queue.is_empty() {
                        if let Some(r) = &current_run {
                            r.preempt.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                } else {
                    stream_redraw_deadline = None;
                    if let Some(r) = current_run.take() {
                        attach_run_cursor(&mut app, &r.session_cursor);
                        let was_user_shell = r.user_shell.is_some();
                        if let Err(error) = r.handle.await {
                            let text = record_run_join_error(
                                &mut app,
                                was_user_shell,
                                format!("run task failed: {error}"),
                            );
                            settled = program_status::Settled::failed(text);
                        }
                        app.run_finished();
                        app.request_workspace_files();
                        app.debug_sample(if was_user_shell { "user_shell_settled" } else { "agent_settled" });
                        if !app.should_quit {
                            if was_user_shell {
                                if let Some(queued) = app.prompt_queue.first().cloned() {
                                    app.prompt_queue.remove(0);
                                    spawn_prompt(
                                        &mut app,
                                        agent.as_ref(),
                                        &mut current_run,
                                        queued.text,
                                        queued.kind,
                                    );
                                }
                            } else if let Some(resume) = app.context_pressure.take() {
                                // Core owns hard-cap eligibility and
                                // compaction; the UI only presents its outcome.
                                // A turn that stopped on its own is not
                                // resumed: the compaction only keeps the
                                // round it stopped on out of the next prompt.
                                app.continue_after_hard_compact = resume;
                                if let Some(outcome) = app.hard_compact() {
                                    app.continue_after_hard_compact = false;
                                    match outcome {
                                        HardCompactOutcome::Compacted(_) => {
                                            if resume {
                                                spawn_continue(
                                                    &mut app,
                                                    agent.as_ref(),
                                                    &mut current_run,
                                                );
                                            }
                                        }
                                        other => {
                                            abandon_hard_compact_continue(&mut app, resume);
                                            if let Some(reason) = other.blocked_reason() {
                                                app.notify(NotifyKind::Warn, reason);
                                            }
                                        }
                                    }
                                }
                            } else {
                                app.maybe_auto_compact();
                                if !app.lifecycle_busy && !app.run_active() {
                                    if let Some(queued) = app.prompt_queue.first().cloned() {
                                        app.prompt_queue.remove(0);
                                        spawn_prompt(
                                            &mut app,
                                            agent.as_ref(),
                                            &mut current_run,
                                            queued.text,
                                            queued.kind,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                dirty = true;
            }
            _ = sigterm.recv() => {
                request_quit(&mut app, &mut current_run);
            }
            _ = sighup.recv() => {
                request_quit(&mut app, &mut current_run);
            }
            _ = sigwinch.recv() => {
                if let Ok((w, h)) = crossterm::terminal::size() {
                    handle_event(
                        &Event::Resize(w, h),
                        &mut app,
                        agent.as_ref(),
                        &mut current_run,
                    );
                    let now = Instant::now();
                    if resize.deadline.is_none() {
                        resize.started = Some(now);
                        resize.events = 0;
                    }
                    resize.events = resize.events.saturating_add(1);
                    resize.last = Some(now);
                    resize.deadline = Some(
                        tokio::time::Instant::now()
                            + Duration::from_millis(RESIZE_DEBOUNCE_MS),
                    );
                }
            }
            maybe_ev = events.recv() => {
                let defer_redraw;
                match maybe_ev {
                    Some(Ok(tty_events::TuiEvent::ColorScheme(scheme))) => {
                        defer_redraw = false;
                        if app.update_theme(theme::ThemeEvent::ColorScheme(scheme)) {
                            dirty = true;
                        }
                    }
                    Some(Ok(tty_events::TuiEvent::Background(rgb))) => {
                        defer_redraw = false;
                        if app.update_theme(theme::ThemeEvent::Background(rgb)) {
                            dirty = true;
                        }
                    }
                    Some(Ok(tty_events::TuiEvent::Palette(index, rgb))) => {
                        defer_redraw = false;
                        if app.update_theme(theme::ThemeEvent::Palette(index, rgb)) {
                            dirty = true;
                        }
                    }
                    Some(Ok(tty_events::TuiEvent::Input(ev))) => {
                        defer_redraw = matches!(ev, Event::Resize(_, _));
                        if !app.should_quit {
                            handle_event(&ev, &mut app, agent.as_ref(), &mut current_run);
                        }
                    if let Some(q) = app.model.pending_switch.take() {
                        // The query names the backend and the selection, so
                        // one path switches a model and a transport alike.
                        if let Some(switcher) = switcher.as_ref() {
                            match switcher.switch(agent.as_ref(), &q).await {
                                Ok(new_agent) => {
                                    app.model.choices = switcher.choices();
                                    let selection = new_agent.selection();
                                    let choice = new_agent.choice();
                                    let label =
                                        format!("{}/{}", new_agent.name(), selection.model);
                                    app.usage.reported_context = None;
                                    app.model.selected_label = None;
                                    app.apply_model_switch(
                                        &label,
                                        selection.thinking,
                                        selection.service_tier,
                                        choice.context_window,
                                    );
                                    let new_agent = new_agent.with_confirm_tx(confirm_tx.clone());
                                    app.model.no_models_hint = None;
                                    app.system_prompt = new_agent.system_prompt().into();
                                    let executor = new_agent.tool_executor();
                                    let old_subagents = app.subagents();
                                    let new_subagents = executor.subagents();
                                    // A switch that swaps the registry
                                    // instance orphans the old one's runs:
                                    // settle their spend and cancel them,
                                    // then listen to the new instance. A
                                    // switch that keeps it must not cancel
                                    // its live runs.
                                    let subagents_changed = match (&old_subagents, Some(&new_subagents)) {
                                        (Some(old), Some(new)) => !old.same_instance(new),
                                        (old, new) => old.is_some() != new.is_some(),
                                    };
                                    if subagents_changed {
                                        app.record_subagent_spend();
                                        app.clear_subagents();
                                    }
                                    app.executor = Some(executor);
                                    if app.workspace_files.is_none() {
                                        app.request_workspace_files();
                                    }
                                    if subagents_changed {
                                        subagent_notice_rx = app
                                            .subagents()
                                            .as_ref()
                                            .map(lofi_core::SubagentRegistry::subscribe_notices);
                                    }
                                    agent = Some(new_agent);
                                    app.bump_render_epoch();
                                }
                                Err(e) => app.notify(NotifyKind::Error, format!("switch model: {e}")),
                            }
                        } else {
                            app.notify(NotifyKind::Error, "switch model: no model registry");
                        }
                    }
                    // A prompt queued while a run was live outlives that run,
                    // and Enter during lifecycle work queues one with no run
                    // at all. The queue's usual consumer is the
                    // agent-finished branch of the current_run select arm;
                    // without a live run, that arm never fires and the entry
                    // would sit forever. Drain at rest here, matching the
                    // mpsc notice path.
                    if !app.should_quit
                        && !app.busy()
                        && !app.prompt_queue.is_empty()
                        && agent.is_some()
                    {
                        if let Some(queued) = app.prompt_queue.first().cloned() {
                            app.prompt_queue.remove(0);
                            spawn_prompt(
                                &mut app,
                                agent.as_ref(),
                                &mut current_run,
                                queued.text,
                                queued.kind,
                            );
                        }
                    }
                    }
                    Some(Err(e)) => {
                        last_err = Some(format!("input read failed: {e}"));
                        break;
                    }
                    None => {
                        last_err = Some("input stream ended".to_string());
                        break;
                    }
                }
                if defer_redraw {
                    // Reflowing a large resumed transcript can take hundreds of
                    // milliseconds. Debounce the whole resize burst so one
                    // expensive leading draw cannot block event consumption and
                    // split a single drag into repeated one-event batches.
                    let now = Instant::now();
                    if resize.deadline.is_none() {
                        resize.started = Some(now);
                        resize.events = 0;
                    }
                    resize.events = resize.events.saturating_add(1);
                    resize.last = Some(now);
                    resize.deadline = Some(
                        tokio::time::Instant::now()
                            + Duration::from_millis(RESIZE_DEBOUNCE_MS),
                    );
                } else {
                    // Explicit user input should never wait behind resize UI
                    // policy. Treat it as the end of the current resize burst.
                    resize.deadline = None;
                    stream_redraw_deadline = None;
                    dirty = true;
                }
            }
            () = async {
                match resize.deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                resize.deadline = None;
                dirty = true;
            }
            () = async {
                match stream_redraw_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                stream_redraw_deadline = None;
                dirty = true;
            }
            _ = tick.tick() => {
                close_finished_run(&mut current_run);
                // One pull per tick. Taking a job notice also drops its
                // job from the notification area, so this loop hands the
                // prompt over in the same frame the line goes away. Fired
                // timer notices join the same prompts.
                let mut queued_notices = app.take_job_notices();
                queued_notices.extend(app.take_timer_notices());
                for queued in queued_notices {
                    if app.busy() {
                        app.prompt_queue.push(queued);
                        if let Some(r) = &current_run {
                            r.preempt.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    } else if agent.is_some() {
                        spawn_prompt(
                            &mut app,
                            agent.as_ref(),
                            &mut current_run,
                            queued.text,
                            queued.kind,
                        );
                    }
                    dirty = true;
                }
                // A one-shot that just fired left the set, and a turn may
                // have scheduled or cancelled one: the tick is where the
                // transcript's copy catches up.
                app.record_timer_state();
                if app.refresh_confirmations() || !app.confirms.pending.is_empty() {
                    dirty = true;
                }
                if let Some(active) = app.active_run.as_mut() {
                    active.spinner = active.spinner.wrapping_add(1);
                    dirty = true;
                }
                let jobs_shown_now = !app.running_jobs().is_empty();
                if app.retry.is_some() || jobs_shown_now || jobs_shown != jobs_shown_now {
                    dirty = true;
                }
                jobs_shown = jobs_shown_now;
                // A running background subagent ticks the status line and
                // the drill-in refresh even while the parent is idle. The
                // transition away from what the last frame showed also
                // redraws: without a terminal notice, nothing else would
                // take the line off the screen.
                let subagents_running = app.has_running_subagents();
                if subagents_running || subagents_shown != subagents_running {
                    dirty = true;
                }
                // An open background dialog redraws on every tick: the
                // drill-in and the live cost columns both move on their
                // own.
                if app.background_modal().is_some() {
                    dirty = true;
                }
                // A subagent can finish while the tick writes the
                // transcript. Take its notice before the gates below read
                // the host as at rest.
                if let Some(rx) = subagent_notice_rx.as_mut() {
                    loop {
                        let notice = match rx.try_recv() {
                            Ok(notice) => Ok(notice),
                            Err(TryRecvError::Lagged(skipped)) => Err(RecvError::Lagged(skipped)),
                            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                        };
                        dirty |= handle_subagent_notice(
                            &mut app,
                            agent.as_ref(),
                            &mut current_run,
                            notice,
                        );
                    }
                }
                // The only path that starts a mailbox turn: every other
                // mailbox notice is stored and waits for this one.
                if app.mailbox_wake.is_some() && agent.is_some() {
                    if let Some(text) = app.ready_mailbox_turn() {
                        spawn_prompt(
                            &mut app,
                            agent.as_ref(),
                            &mut current_run,
                            text,
                            lofi_types::PromptKind::Notice,
                        );
                        dirty = true;
                    }
                }
                // Sent directly, never queued: a queued prompt preempts the
                // run, and a reminder must only follow a settled one.
                if agent.is_some() {
                    if let Some(text) = app.take_todo_reminder_notice() {
                        spawn_prompt(
                            &mut app,
                            agent.as_ref(),
                            &mut current_run,
                            text,
                            lofi_types::PromptKind::Notice,
                        );
                        dirty = true;
                    }
                }
                if let Some(t) = app.yank_notify {
                    if t.elapsed() >= YANK_NOTIFY {
                        app.yank_notify = None;
                    }
                    dirty = true;
                }
                if let Some(t) = app.ctrl_c_at {
                    if t.elapsed() >= QUIT_DOUBLE_PRESS {
                        app.ctrl_c_at = None;
                    }
                    dirty = true;
                }
                if let Some(n) = app.notify.as_ref() {
                    if n.at.elapsed() >= NOTIFY_TTL {
                        app.notify = None;
                    }
                    dirty = true;
                }
                // Drain pending height re-measure a little each tick so a
                // width change or estimate-seeded resume never stalls a
                // frame. Nothing moves here: the frame that follows re-derives
                // the cursor and the viewport top from their content anchors,
                // which is the only place the heights they depend on are
                // final. Moving them here, from mid-convergence heights, is
                // what made a scroll in Navigate/Select drift one row per
                // tick.
                if app.remeasure_heights_step(16) {
                    dirty = true;
                }
            }
            notice = async {
                match subagent_notice_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                dirty |= handle_subagent_notice(
                    &mut app,
                    agent.as_ref(),
                    &mut current_run,
                    notice,
                );
            }
            picker_load = picker_load_rx.recv() => {
                if let Some(load) = picker_load {
                    app.apply_picker_load(load);
                    dirty = true;
                }
            }
            lifecycle_result = lifecycle_rx.recv() => {
                if let Some(result) = lifecycle_result {
                    let hard_compacted = app.apply_lifecycle_result(result);
                    let pending_continue = std::mem::take(&mut app.continue_after_hard_compact);
                    if pending_continue && hard_compacted {
                        spawn_continue(&mut app, agent.as_ref(), &mut current_run);
                    } else {
                        abandon_hard_compact_continue(&mut app, pending_continue);
                        if current_run.is_none() {
                            if let Some(queued) = app.prompt_queue.first().cloned() {
                                app.prompt_queue.remove(0);
                                spawn_prompt(
                                    &mut app,
                                    agent.as_ref(),
                                    &mut current_run,
                                    queued.text,
                                    queued.kind,
                                );
                            }
                        }
                    }
                    dirty = true;
                }
            }
            req = confirm_rx.recv() => {
                if let Some(req) = req {
                    if req.active.load(std::sync::atomic::Ordering::Relaxed) {
                        app.queue_confirmation(req);
                        stream_redraw_deadline = None;
                        dirty = true;
                    }
                }
            }
        }

        status_dirty |= dirty;
        if status_dirty || app.should_quit {
            status.publish(
                &program_status::report(&app, &settled),
                &program_status::children(&app),
            );
            status_dirty = false;
        }

        if app.should_quit {
            if let Some(error) = finish_quit(&mut app, &mut current_run).await {
                last_err = Some(error);
            }
            break;
        }
    }
    if let Some(jobs) = app.jobs() {
        jobs.shutdown();
    }
    if let Some(subagents) = app.subagents() {
        // Cancel and abort any surviving background runs; their residue
        // spend is dropped with the process.
        let _ = subagents.clear();
    }
    if let Some(msg) = last_err {
        return Err(Error::Io(std::io::Error::other(msg)));
    }
    Ok(())
}
