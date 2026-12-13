use std::io::Write;
use std::path::PathBuf;

use lofi_core::AgentEvent;
use lofi_error::{Error, Result};

use crate::print_summary::PrintSummary;

/// What a print-mode run writes to stdout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum OutputFormat {
    /// Assistant text only
    #[default]
    Text,
    /// One JSON object per event, one per line
    Jsonl,
}

/// Where a print-mode run keeps its transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum PrintSession {
    /// Write no transcript; the default.
    #[default]
    None,
    /// Start a new session for this run.
    Fresh,
    /// Continue the most recent session of this workspace.
    Continue,
    /// Resume the session whose id starts with this prefix.
    Resume(String),
}

#[derive(Debug, Clone)]
pub(crate) struct PrintOptions {
    pub(crate) prompt: String,
    pub(crate) root: PathBuf,
    pub(crate) model: Option<String>,
    pub(crate) backend: Option<String>,
    pub(crate) env: Vec<String>,
    /// Where to write one JSON record of the run; `None` writes nothing.
    pub(crate) summary: Option<PathBuf>,
    /// Where the run keeps its transcript, so a killed run can be resumed.
    pub(crate) session: PrintSession,
    /// Approval mode this run starts in; `None` keeps the configured mode.
    pub(crate) approval: Option<lofi_types::BashApprovalMode>,
    pub(crate) output: OutputFormat,
    /// Session store root for this run; `None` keeps the shared store.
    pub(crate) session_dir: Option<PathBuf>,
}

impl PrintOptions {
    #[must_use]
    pub(crate) fn new(prompt: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            prompt: prompt.into(),
            root: root.into(),
            model: None,
            backend: None,
            env: Vec::new(),
            summary: None,
            session: PrintSession::None,
            approval: None,
            output: OutputFormat::Text,
            session_dir: None,
        }
    }

    #[must_use]
    pub(crate) fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    #[must_use]
    pub(crate) fn with_envs<'a>(mut self, envs: impl IntoIterator<Item = &'a str>) -> Self {
        self.env = envs.into_iter().map(str::to_string).collect();
        self
    }

    /// Write one JSON record of the run to `path` when it ends.
    #[must_use]
    pub(crate) fn with_summary(mut self, path: impl Into<PathBuf>) -> Self {
        self.summary = Some(path.into());
        self
    }

    /// Set the approval mode this run starts in, overriding the config.
    #[must_use]
    pub(crate) fn with_approval(mut self, mode: lofi_types::BashApprovalMode) -> Self {
        self.approval = Some(mode);
        self
    }

    /// Write the run to stdout in `format`.
    #[must_use]
    pub(crate) fn with_output(mut self, format: OutputFormat) -> Self {
        self.output = format;
        self
    }

    /// Keep this run's session store under `dir` instead of the shared one.
    /// It asks for no transcript by itself.
    #[must_use]
    pub(crate) fn with_session_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.session_dir = Some(dir.into());
        self
    }

    /// Start a new session for this run.
    #[must_use]
    pub(crate) fn with_session(mut self) -> Self {
        self.session = PrintSession::Fresh;
        self
    }

    /// Continue the most recent session of this workspace.
    #[must_use]
    pub(crate) fn with_continue(mut self) -> Self {
        self.session = PrintSession::Continue;
        self
    }

    /// Resume the session whose id starts with `id`.
    #[must_use]
    pub(crate) fn with_resume(mut self, id: impl Into<String>) -> Self {
        self.session = PrintSession::Resume(id.into());
        self
    }
}

/// Drives one turn of the selected backend and writes its events to stdio.
/// - `AgentEvent::Text` deltas go to stdout, or every event the stream
///   encodes as one JSON object per line in the `jsonl` format;
/// - errors and tool markers go to stderr, so stdout stays pipeable.
/// # Errors
/// Propagates config, model resolution and turn errors. A run that fails
/// still writes its summary record.
pub(crate) async fn run_print(opts: PrintOptions) -> Result<()> {
    // A stream reader learns a run failed only from its last line, so every
    // failure ends the stream that way, including a summary that cannot be
    // opened or written.
    let jsonl = opts.output == OutputFormat::Jsonl;
    let result = run_print_inner(opts).await;
    if let (true, Err(error)) = (jsonl, &result) {
        let line = crate::print_stream::error(&error.to_string());
        let _ = writeln!(std::io::stdout(), "{line}");
    }
    result
}

/// Runs the turn and writes its record, without the stream's closing line.
async fn run_print_inner(opts: PrintOptions) -> Result<()> {
    let started = std::time::Instant::now();
    // Open the record before the run: a path that cannot be written must
    // fail before the run costs anything.
    let mut file = match &opts.summary {
        Some(path) => Some(std::fs::File::create(path).map_err(|error| {
            Error::State(format!("open the run summary {}: {error}", path.display()))
        })?),
        None => None,
    };
    // The consumer owns the only view of the run's events, and a setup
    // failure has no events at all, so the record lives outside the turn.
    // Both run on this task, so a plain cell suffices.
    let summary = std::cell::RefCell::new(PrintSummary::default());
    let result = run_print_turn(&opts, &summary).await;
    // A caller that only reads the stream would otherwise never learn that
    // the policy held a command back: the count goes to stderr and into the
    // record.
    let refused = summary.borrow().refused();
    if refused > 0 {
        let verb = if refused == 1 {
            "command was"
        } else {
            "commands were"
        };
        eprintln!("{refused} {verb} refused by the shell policy");
    }
    if let Some(file) = &mut file {
        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut record = summary.into_inner();
        // The record is written for a failed run too: its spend and stop
        // reason are what the caller most needs.
        if let Err(error) = &result {
            record.note_error(&error.to_string());
        }
        if let Err(error) = record.write(file, wall_ms) {
            // A write failure must not hide the run's own error.
            if result.is_ok() {
                return Err(error);
            }
            eprintln!("error: {error}");
        }
    }
    result
}

/// The transcript one print run writes, and the history it resumed.
struct PrintTranscript {
    /// Holds the store and the session file open for the whole run.
    _sink: lofi_core::session::sink::SessionSink,
    cursor: lofi_core::session::store::SessionCursor,
    /// Messages a resumed session already holds, oldest first.
    history: Vec<lofi_types::Message>,
    /// Lineage task checklist restored on resume.
    todos: Vec<lofi_types::TodoItem>,
}

impl PrintTranscript {
    fn cursor(&self) -> &lofi_core::session::store::SessionCursor {
        &self.cursor
    }

    fn id(&self) -> String {
        self.cursor.id()
    }

    /// Hand the resumed history to the turn exactly once.
    fn take_history(&mut self) -> Vec<lofi_types::Message> {
        std::mem::take(&mut self.history)
    }

    fn take_todos(&mut self) -> Vec<lofi_types::TodoItem> {
        std::mem::take(&mut self.todos)
    }
}

/// Open the transcript a print run asked for. A run without one writes
/// nothing, the way every print run used to behave.
fn open_transcript(
    opts: &PrintOptions,
    model: &lofi_types::RunModel,
    system_prompt: &str,
) -> Result<Option<PrintTranscript>> {
    use lofi_core::session::{replay, sink::SessionSink, store::SessionStore};
    // A run without a session flag opens no store, so --session-dir alone
    // writes nothing.
    let store = || match &opts.session_dir {
        Some(dir) => Ok(SessionStore::new(dir.clone())),
        None => SessionStore::open(),
    };
    match &opts.session {
        PrintSession::None => Ok(None),
        PrintSession::Resume(id) => {
            let (sink, cursor, snapshot) = SessionSink::resume_by_id_in(store()?, &opts.root, id)?;
            let history =
                replay::history_from_index(&cursor, &snapshot.index, snapshot.history_start)?;
            let state = replay::lineage_state_at(&cursor, &snapshot.index)?;
            Ok(Some(PrintTranscript {
                _sink: sink,
                cursor,
                history,
                todos: state.todos,
            }))
        }
        PrintSession::Continue => match SessionSink::resume_last_in(store()?, &opts.root)? {
            Some((sink, cursor, snapshot)) => {
                let history =
                    replay::history_from_index(&cursor, &snapshot.index, snapshot.history_start)?;
                let state = replay::lineage_state_at(&cursor, &snapshot.index)?;
                Ok(Some(PrintTranscript {
                    _sink: sink,
                    cursor,
                    history,
                    todos: state.todos,
                }))
            }
            // --continue with nothing to continue starts a session, the way
            // it starts the TUI on a fresh transcript.
            None => Ok(Some(fresh_transcript(
                store()?,
                &opts.root,
                model,
                system_prompt,
            )?)),
        },
        PrintSession::Fresh => Ok(Some(fresh_transcript(
            store()?,
            &opts.root,
            model,
            system_prompt,
        )?)),
    }
}

fn fresh_transcript(
    store: lofi_core::session::store::SessionStore,
    root: &std::path::Path,
    model: &lofi_types::RunModel,
    system_prompt: &str,
) -> Result<PrintTranscript> {
    let mut sink = lofi_core::session::sink::SessionSink::with_store(store, root, None);
    let cursor = sink.cursor_or_create(model, system_prompt)?;
    Ok(PrintTranscript {
        _sink: sink,
        cursor,
        history: Vec::new(),
        todos: Vec::new(),
    })
}

/// Result of running one turn segment in print mode.
struct SegmentOutcome {
    turn: lofi_core::session::recorder::TurnOutcome,
    last_usage: Option<lofi_types::Usage>,
    observed_window: Option<u64>,
}

/// Runs one non-interactive turn (compacting and continuing on hard-cap
/// context pressure just like the interactive TUI) and folds its events into
/// `summary`.
async fn run_print_turn(
    opts: &PrintOptions,
    summary: &std::cell::RefCell<PrintSummary>,
) -> Result<()> {
    use lofi_core::session::recorder::TurnOutcome;

    let env = lofi_core::config_loader::parse_env_specs(&opts.env)?;
    // A subagent started by this run keeps no transcript of its own: the
    // parent's record carries its spend, and no one resumes a child.
    let bootstrap =
        lofi_core::backend::SessionBootstrap::prepare(None, &opts.root, env, false).await?;
    // `--approval` overrides the mode the config seeded.
    if let Some(mode) = opts.approval {
        bootstrap.executor.policy_override().set(Some(mode));
    }
    summary
        .borrow_mut()
        .watch_refusals(bootstrap.executor.refusals());
    let agent = bootstrap
        .open(opts.backend.as_deref(), opts.model.as_deref())
        .await?;
    // The record names the model the agent settled on even when the run
    // fails before its first round reports one.
    summary.borrow_mut().set_model(agent.run_model());

    // A run in a session keeps a transcript, so a driver that kills it and
    // resumes the id gets every completed round back.
    let mut transcript = open_transcript(opts, &agent.run_model(), agent.system_prompt())?;
    let mut messages = transcript
        .as_mut()
        .map(PrintTranscript::take_history)
        .unwrap_or_default();
    if let Some(todos) = transcript.as_mut().map(PrintTranscript::take_todos) {
        if !todos.is_empty() {
            agent.tool_executor().todos().restore(todos);
        }
    }
    if let Some(transcript) = &transcript {
        // The driver that kills this run needs the id to resume it, and the
        // record carries the same id for a driver that reads it afterwards.
        let id = transcript.id();
        eprintln!("session: {id}");
        summary.borrow_mut().set_session(id);
    }

    let mut lifecycle =
        lofi_core::AgentLifecycle::new(agent.compaction(), agent.context_window().unwrap_or(0));
    lifecycle.set_workspace_root(opts.root.clone());
    lifecycle.set_todos(agent.tool_executor().todos());

    let cursor = transcript.as_ref().map(PrintTranscript::cursor);
    let mut request =
        lofi_core::TurnRequest::prompt(opts.prompt.clone(), lofi_types::PromptKind::User);
    loop {
        let segment = run_print_segment(
            agent.as_ref(),
            &mut messages,
            request,
            cursor,
            summary,
            opts.output == OutputFormat::Jsonl,
        )
        .await?;
        match lifecycle.after_turn_segment(
            &mut messages,
            &segment.turn,
            segment.observed_window,
            cursor,
            agent.system_prompt(),
            false,
        ) {
            lofi_core::CompactionAction::Continue(compaction) => {
                eprintln!("compacted {} messages", compaction.summarized_count);
                request = lofi_core::TurnRequest::continue_turn();
            }
            lofi_core::CompactionAction::Failed(error) => {
                // The event stream names this failure in its closing error
                // line instead.
                if opts.output == OutputFormat::Text {
                    let _ = std::io::stdout().write_all(b"\n");
                }
                eprintln!("error: {error}");
                return Err(error);
            }
            lofi_core::CompactionAction::Done => {
                // Only persisted print sessions have a next turn (--continue or
                // --resume); ephemeral runs exit immediately after this return.
                let should_settle = cursor.is_some()
                    || matches!(segment.turn, TurnOutcome::ContextPressure { resume: false });
                if should_settle {
                    let settled = lifecycle.settle_compaction(
                        &mut messages,
                        &segment.turn,
                        segment.last_usage,
                        cursor,
                        agent.system_prompt(),
                        false,
                    );
                    if let Some(compaction) = settled.compaction {
                        eprintln!("compacted {} messages", compaction.summarized_count);
                    }
                    if let Some(warning) = settled.warning {
                        eprintln!("warning: {warning}");
                    }
                }
                return Ok(());
            }
        }
    }
}

/// Drive one backend turn and its stdio consumer concurrently on the current task.
#[allow(clippy::too_many_lines)]
async fn run_print_segment(
    agent: &dyn lofi_core::backend::Backend,
    messages: &mut Vec<lofi_types::Message>,
    request: lofi_core::TurnRequest,
    cursor: Option<&lofi_core::session::store::SessionCursor>,
    summary: &std::cell::RefCell<PrintSummary>,
    jsonl: bool,
) -> Result<SegmentOutcome> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);

    let agent_run = agent.run_turn(
        messages,
        request,
        tx,
        cursor,
        lofi_core::RunControls {
            cancel: None,
            preempt: None,
        },
    );

    // The agent future is not `Send` (the QuickJS `AsyncContext` is not
    // `Sync`), so it cannot be `tokio::spawn`'d. Drive it concurrently with
    // the event consumer on the same task: when the agent finishes it drops
    // `tx`, `rx.recv()` returns `None`, and the consumer drains.
    let consumer = async {
        let mut stdout = std::io::stdout().lock();
        let mut stderr = std::io::stderr().lock();
        let mut discard = std::io::sink();
        let mut last_usage: Option<lofi_types::Usage> = None;
        let mut observed_window: Option<u64> = None;
        loop {
            let Some(ev) = rx.recv().await else {
                break;
            };
            summary.borrow_mut().note(&ev);
            let line = if jsonl {
                crate::print_stream::encode(&ev)
            } else {
                None
            };
            // The event stream owns stdout: a bare line of text would break
            // its one object per line. Stderr reads the same in both formats.
            let text: &mut dyn Write = if jsonl { &mut discard } else { &mut stdout };
            let write_res: std::io::Result<()> = match ev {
                AgentEvent::Text(delta) => text.write_all(delta.as_bytes()),
                AgentEvent::RoundUsage { usage, .. } => {
                    last_usage = Some(usage);
                    Ok(())
                }
                AgentEvent::ContextReported { context } => {
                    if let Some(window) = context.and_then(|c| c.size) {
                        observed_window = Some(window);
                    }
                    Ok(())
                }
                AgentEvent::Thinking(_)
                | AgentEvent::ThinkingEnd { .. }
                | AgentEvent::ToolEnd { .. }
                | AgentEvent::NativeToolStart { .. }
                | AgentEvent::NativeToolEnd { .. }
                | AgentEvent::ToolInputDelta { .. }
                | AgentEvent::RoundCommitted { .. }
                | AgentEvent::TurnCommitted { .. }
                | AgentEvent::TurnUsage { .. }
                | AgentEvent::SubagentUsage { .. }
                | AgentEvent::ModelReported { .. }
                | AgentEvent::RetryEnd { .. }
                | AgentEvent::RunStart
                | AgentEvent::Prompt { .. }
                | AgentEvent::TurnContinue
                | AgentEvent::Compaction { .. }
                | AgentEvent::UserShellStart { .. }
                | AgentEvent::UserShellDelta(_)
                | AgentEvent::UserShell { .. }
                | AgentEvent::TodoUpdated { .. } => Ok(()),
                AgentEvent::ContextPressure { resume, .. } => {
                    if resume {
                        // Outer loop compacts and continues silently.
                        Ok(())
                    } else {
                        // The turn already finished with its final text.
                        text.write_all(b"\n")
                    }
                }
                AgentEvent::RetryStart {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error,
                } => writeln!(
                    stderr,
                    "warning: provider retry {attempt}/{max_attempts} in {delay_ms}ms: {error}"
                ),
                AgentEvent::Notice(msg) => writeln!(stderr, "warning: {msg}"),
                AgentEvent::Error(msg) => writeln!(stderr, "error: {msg}"),
                AgentEvent::ToolStart { name, .. } => writeln!(stderr, "[{name}]"),
                AgentEvent::ToolInput { code, .. } => writeln!(stderr, "{code}"),
                AgentEvent::TurnEnd { usage, .. } => {
                    last_usage = Some(usage);
                    text.write_all(b"\n")
                }
                AgentEvent::TurnFailed { error, .. } => {
                    let _ = text.write_all(b"\n");
                    writeln!(stderr, "error: {error}")
                }
                AgentEvent::TurnCancelled { .. } => {
                    let _ = text.write_all(b"\n");
                    writeln!(stderr, "Operation aborted")
                }
            }
            .and_then(|()| match line {
                Some(line) => writeln!(stdout, "{line}"),
                None => Ok(()),
            });
            if let Err(e) = write_res {
                // Close the receive side so agent sends fail immediately
                // instead of filling the bounded channel and blocking
                // forever on a consumer whose output pipe is gone.
                rx.close();
                return Err(Error::Io(e));
            }
        }
        stdout.flush()?;
        stderr.flush()?;
        Ok::<(Option<lofi_types::Usage>, Option<u64>), Error>((last_usage, observed_window))
    };

    // Drive agent and consumer concurrently. The agent future is not `Send`,
    // so both run on this task. If the consumer fails (output pipe gone),
    // return its error immediately without waiting for the agent to time
    // out; the agent future is dropped and its in-flight tool (if any) is
    // left to the `spawn_blocking` cap. On normal agent completion, drain
    // the consumer so buffered events flush before returning.
    tokio::pin!(agent_run, consumer);
    // Neither branch returns early: a failed run still writes its record.
    tokio::select! {
        biased;
        consumer_res = &mut consumer => match consumer_res {
            Ok((last_usage, observed_window)) => {
                let turn = (&mut agent_run).await?;
                Ok(SegmentOutcome {
                    turn,
                    last_usage,
                    observed_window,
                })
            }
            Err(e) => Err(e),
        },
        agent_res = &mut agent_run => {
            // Agent finished and dropped tx; drain remaining events + flush.
            // Propagate the consumer result so a failed terminal write or
            // flush is not silently swallowed.
            match (&mut consumer).await {
                Ok((last_usage, observed_window)) => {
                    let turn = agent_res?;
                    Ok(SegmentOutcome {
                        turn,
                        last_usage,
                        observed_window,
                    })
                }
                // A run that failed after the drain is reported with its own
                // error: the consumer's latch states the stop that came first,
                // and would hide the failure that ended the run behind it.
                Err(e) => match agent_res {
                    Err(error) => Err(error),
                    Ok(_) => Err(e),
                },
            }
        }
    }
}
