use super::*;

use crate::tui::run::{abandon_hard_compact_continue, drain_run_batch, record_run_join_error};
use crate::tui::todo_reminder::RunOutcome;
use async_trait::async_trait;
use futures::stream;
use lofi_core::backend::Backend;
use lofi_types::{Api, TodoItem, TodoStatus};

struct ScriptProvider(std::sync::Mutex<std::vec::IntoIter<Vec<StreamingEvent>>>);

#[async_trait]
impl Provider for ScriptProvider {
    async fn stream(
        &self,
        _model: &Model,
        _messages: &[Message],
        _tools: &[ToolSchema],
    ) -> lofi_error::Result<BoxStream<'static, lofi_error::Result<StreamingEvent>>> {
        let round = self.0.lock().unwrap().next().unwrap_or_default();
        Ok(Box::pin(stream::iter(round.into_iter().map(Ok))))
    }
}

fn test_model() -> Model {
    Model {
        id: "m".into(),
        name: "m".into(),
        provider: "test".into(),
        api: Api::OpenAiCompletions,
        reasoning: false,
        thinking: ThinkingLevel::Off,
        service_tier: ServiceTier::Auto,
        supports_image: false,
        context_window: Some(100_000),
        max_tokens: None,
        base_url: None,
        input_price: None,
        output_price: None,
        cache_read_price: None,
        cache_write_price: None,
        per_request_price: None,
    }
}

fn todo_item(id: u64, title: &str, status: TodoStatus) -> TodoItem {
    TodoItem {
        id,
        title: title.to_string(),
        status,
        note: None,
    }
}

fn open_items() -> Vec<TodoItem> {
    vec![
        todo_item(1, "pending item", TodoStatus::Pending),
        todo_item(2, "active item", TodoStatus::InProgress),
        todo_item(3, "failed item", TodoStatus::Failed),
    ]
}

fn app_with_todos() -> App {
    let mut a = app();
    a.resumed_todos = open_items();
    a
}

fn arm(a: &mut App) {
    a.todo_reminder_run_settled(RunOutcome::Finished);
}

fn turn_end(safety_stop: bool) -> AgentEvent {
    AgentEvent::TurnEnd {
        model: "p/m".into(),
        elapsed_ms: 1,
        cost: 0.0,
        usage: Usage::default(),
        stop_reason: None,
        safety_stop,
    }
}

fn context_pressure(resume: bool) -> AgentEvent {
    AgentEvent::ContextPressure {
        resume,
        elapsed_ms: 1,
        cost: 0.0,
        usage: Usage::default(),
    }
}

fn queued(text: &str) -> QueuedPrompt {
    QueuedPrompt {
        text: text.to_string(),
        kind: PromptKind::User,
    }
}

#[test]
fn a_live_turn_end_arms_the_reminder_and_file_replay_does_not() {
    let mut live = app_with_todos();
    drain_run_batch(&mut live, turn_end(false), || None);
    assert!(live.take_todo_reminder_notice().is_some());

    let mut replay = app_with_todos();
    replay.apply_file_backed_replay_event(AgentEvent::Prompt {
        prompt: "resumed".into(),
        kind: PromptKind::User,
    });
    replay.apply_file_backed_replay_event(turn_end(false));
    assert!(replay.take_todo_reminder_notice().is_none());
}

#[test]
fn safety_stops_mute_the_reminder_and_resumable_pressure_does_not() {
    for event in [turn_end(true), context_pressure(false)] {
        let mut a = app_with_todos();
        drain_run_batch(&mut a, event, || None);
        a.todo_reminder_run_settled(RunOutcome::Finished);
        assert!(a.take_todo_reminder_notice().is_none());
    }

    let mut resumable = app_with_todos();
    drain_run_batch(&mut resumable, context_pressure(true), || None);
    resumable.todo_reminder_run_settled(RunOutcome::Finished);
    assert!(resumable.take_todo_reminder_notice().is_some());
}

#[test]
fn host_work_holds_a_due_reminder_without_consuming_it() {
    type Toggle = (fn(&mut App), fn(&mut App));
    let cases: Vec<Toggle> = vec![
        (
            |a| {
                a.begin_active_run();
            },
            |a| a.run_finished(),
        ),
        (|a| a.lifecycle_busy = true, |a| a.lifecycle_busy = false),
        (
            |a| a.prompt_queue.push(queued("queued")),
            |a| {
                a.prompt_queue.clear();
            },
        ),
        (
            |a| a.startup_notices.push("notice".to_string()),
            |a| a.startup_notices.clear(),
        ),
        (
            |a| a.mailbox_wake = Some("mail".to_string()),
            |a| a.mailbox_wake = None,
        ),
        (
            |a| a.open_background_modal(BackgroundTab::Jobs),
            |a| a.close_modal(),
        ),
        (
            |a| {
                let (request, _response) = confirm_request("rm -rf /tmp/x");
                a.confirms.pending.push(request);
            },
            |a| a.confirms.pending.clear(),
        ),
    ];
    for (hold, release) in cases {
        let mut a = app_with_todos();
        hold(&mut a);
        arm(&mut a);
        assert!(a.take_todo_reminder_notice().is_none());
        release(&mut a);
        assert!(a.take_todo_reminder_notice().is_some());
    }
}

#[test]
fn real_registries_do_not_block_when_idle() {
    let mut a = app_with_todos();
    a.executor = Some(
        lofi_core::agent::ToolExecutor::in_memory("/ws")
            .with_jobs(lofi_core::JobRegistry::new())
            .with_subagents(lofi_core::SubagentRegistry::default()),
    );
    a.todos().unwrap().restore(open_items());
    assert!(a.running_jobs().is_empty());
    assert!(!a.has_running_subagents());
    assert!(!a.has_unclaimed_mailbox_wake());
    arm(&mut a);
    assert!(a.take_todo_reminder_notice().is_some());
}

#[test]
fn reset_session_jobs_clears_reminder_state() {
    let mut a = app_with_todos();
    a.todo_reminder_run_settled(RunOutcome::Cancelled);
    a.reset_session_jobs();
    a.resumed_todos = open_items();
    a.todo_reminder_run_settled(RunOutcome::Finished);
    assert!(a.take_todo_reminder_notice().is_some());
}

fn session_snapshot(dir: &tempfile::TempDir) -> (store::SessionCursor, store::SessionSnapshot) {
    let store = store::SessionStore::new(dir.path().join("sessions"));
    let cursor = store
        .create_cursor(Path::new("/workspace"), &"p/m".into())
        .unwrap();
    let mut events = vec![SessionEvent {
        id: String::new(),
        parent_id: None,
        kind: SessionEventKind::TurnStarted,
    }];
    cursor.append_events(&mut events).unwrap();
    let snapshot = cursor.snapshot().unwrap();
    (cursor, snapshot)
}

#[test]
fn restore_indexed_session_clears_reminder_state_after_success() {
    let dir = tempfile::tempdir().unwrap();
    let (cursor, snapshot) = session_snapshot(&dir);
    let mut a = app_with_todos();
    a.session.cursor = Some(cursor.clone());
    a.todo_reminder_run_settled(RunOutcome::Cancelled);
    a.restore_indexed_session(
        &cursor,
        &snapshot.index,
        snapshot.file_size,
        snapshot.history_start,
        snapshot.contiguous,
    )
    .unwrap();
    a.resumed_todos = open_items();
    a.todo_reminder_run_settled(RunOutcome::Finished);
    assert!(a.take_todo_reminder_notice().is_some());
}

#[test]
fn failed_restore_keeps_reminder_state() {
    let dir = tempfile::tempdir().unwrap();
    let (cursor, snapshot) = session_snapshot(&dir);
    let missing = store::SessionCursor::new(
        dir.path().join("gone").join("session.jsonl"),
        Some("gone".to_string()),
    );
    let mut a = app_with_todos();
    a.session.cursor = Some(cursor);
    a.todo_reminder_run_settled(RunOutcome::Cancelled);
    assert!(a
        .restore_indexed_session(
            &missing,
            &snapshot.index,
            snapshot.file_size,
            snapshot.history_start,
            snapshot.contiguous,
        )
        .is_err());
    a.resumed_todos = open_items();
    a.todo_reminder_run_settled(RunOutcome::Finished);
    assert!(a.take_todo_reminder_notice().is_none());
}

fn simple_agent(root: &Path) -> lofi_core::Agent {
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    let rounds = vec![vec![
        StreamingEvent::TextDelta("done".into()),
        StreamingEvent::Done {
            usage: Usage::default(),
            stop_reason: Some(lofi_types::StopReason::EndTurn),
        },
    ]];
    lofi_core::Agent::new(
        Box::new(ScriptProvider(std::sync::Mutex::new(rounds.into_iter()))),
        test_model(),
        root.to_path_buf(),
        root.join("tmp"),
        String::new(),
        None,
        lofi_types::CompactionConfig::default(),
        &lofi_types::BashConfig::default(),
        &[],
        lofi_types::TruncateConfig::default(),
        lofi_types::ImageConfig::default(),
        &lofi_types::ShellPolicyConfig::default(),
    )
}

async fn drain_spawned_run(a: &mut App, mut run: RunHandle) {
    while run.rx.recv().await.is_some() {}
    run.handle.await.unwrap();
    a.run_finished();
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_paths_reset_only_for_a_user_prompt() {
    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async {
        let root = tempfile::tempdir().unwrap();
        let agent: lofi_core::backend::BackendRef = Arc::new(simple_agent(root.path()));

        let mut user = app_with_todos();
        arm(&mut user);
        let mut run = None;
        spawn_prompt(
            &mut user,
            Some(&agent),
            &mut run,
            "go".into(),
            PromptKind::User,
        );
        drain_spawned_run(&mut user, run.unwrap()).await;
        assert!(user.take_todo_reminder_notice().is_none());

        let mut notice = app_with_todos();
        arm(&mut notice);
        let mut run = None;
        spawn_prompt(
            &mut notice,
            Some(&agent),
            &mut run,
            "notice".into(),
            PromptKind::Notice,
        );
        drain_spawned_run(&mut notice, run.unwrap()).await;
        assert!(notice.take_todo_reminder_notice().is_some());

        let mut continued = app_with_todos();
        arm(&mut continued);
        let mut run = None;
        spawn_continue(&mut continued, Some(&agent), &mut run);
        drain_spawned_run(&mut continued, run.unwrap()).await;
        assert!(continued.take_todo_reminder_notice().is_some());
    }))
    .await;
}

#[test]
fn an_abandoned_hard_compact_continue_mutes_only_when_resume_was_pending() {
    let mut shell = app_with_todos();
    arm(&mut shell);
    abandon_hard_compact_continue(&mut shell, false);
    assert!(shell.take_todo_reminder_notice().is_some());

    let mut resumed = app_with_todos();
    arm(&mut resumed);
    abandon_hard_compact_continue(&mut resumed, true);
    resumed.todo_reminder_run_settled(RunOutcome::Finished);
    assert!(resumed.take_todo_reminder_notice().is_none());
}

#[test]
fn join_errors_mute_only_agent_runs() {
    let mut agent = app_with_todos();
    arm(&mut agent);
    let text = record_run_join_error(&mut agent, false, "run task failed: boom".into());
    assert_eq!(text, "run task failed: boom");
    agent.todo_reminder_run_settled(RunOutcome::Finished);
    assert!(agent.take_todo_reminder_notice().is_none());

    let mut shell = app_with_todos();
    arm(&mut shell);
    record_run_join_error(&mut shell, true, "run task failed: shell".into());
    assert!(shell.take_todo_reminder_notice().is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn a_running_job_holds_the_reminder_until_it_is_reset() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    let rounds = vec![
        vec![
            StreamingEvent::ToolUseStart {
                id: "t1".into(),
                name: "exec".into(),
            },
            StreamingEvent::ToolUseInputDelta {
                id: "t1".into(),
                delta: serde_json::json!({
                    "code": "return await lofi.jobSpawn({ cmd: \"sleep 60\" });",
                    "description": "spawn a background job"
                })
                .to_string(),
            },
            StreamingEvent::ToolUseEnd { id: "t1".into() },
            StreamingEvent::Done {
                usage: Usage::default(),
                stop_reason: Some(lofi_types::StopReason::ToolUse),
            },
        ],
        vec![
            StreamingEvent::TextDelta("started".into()),
            StreamingEvent::Done {
                usage: Usage::default(),
                stop_reason: Some(lofi_types::StopReason::EndTurn),
            },
        ],
    ];
    let agent = lofi_core::Agent::new(
        Box::new(ScriptProvider(std::sync::Mutex::new(rounds.into_iter()))),
        test_model(),
        root.path().to_path_buf(),
        root.path().join("tmp"),
        String::new(),
        None,
        lofi_types::CompactionConfig::default(),
        &lofi_types::BashConfig::default(),
        &[],
        lofi_types::TruncateConfig::default(),
        lofi_types::ImageConfig::default(),
        &lofi_types::ShellPolicyConfig {
            yolo: true,
            ..Default::default()
        },
    );
    let executor = agent.tool_executor();
    let jobs = executor.jobs();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    agent
        .run_turn(
            &mut Vec::new(),
            lofi_core::TurnRequest::prompt("go".into(), PromptKind::User),
            tx,
            None,
            lofi_core::RunControls {
                cancel: None,
                preempt: None,
            },
        )
        .await
        .unwrap();
    let mut ended_tool = false;
    while let Ok(event) = rx.try_recv() {
        if matches!(event, AgentEvent::ToolEnd { .. }) {
            ended_tool = true;
        }
    }
    assert!(ended_tool, "jobSpawn tool did not finish");
    assert!(!jobs.active_items().is_empty(), "job should be running");

    let mut a = app_with_todos();
    a.executor = Some(executor);
    a.todos().unwrap().restore(open_items());
    arm(&mut a);
    assert!(a.take_todo_reminder_notice().is_none());
    a.jobs().unwrap().reset();
    assert!(a.running_jobs().is_empty());
    assert!(a.take_todo_reminder_notice().is_some());
}

fn switcher_for(addr: std::net::SocketAddr, root: &Path) -> crate::tui::ModelSwitcher {
    let config: lofi_types::Config = serde_json::from_value(serde_json::json!({
        "providers": {
            "test": {
                "api_type": "openai_completions",
                "base_url": format!("http://{addr}"),
                "no_auth": true,
                "models": { "m": {} }
            }
        }
    }))
    .unwrap();
    let factory = lofi_core::backend::BackendFactory::new(config, root, Vec::new()).unwrap();
    crate::tui::ModelSwitcher::new(factory).with_subagent_persistence(false)
}

#[tokio::test(flavor = "current_thread")]
async fn a_running_background_subagent_holds_the_reminder() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let root = tempfile::tempdir().unwrap();
    let switcher = switcher_for(addr, root.path());
    let agent = switcher.switch(None, "test/m").await.unwrap();
    let registry = agent.subagents();
    let hook = agent.subagent_hook().expect("subagent hook");
    let out = hook(
        lofi_core::SubagentOp::Spawn,
        serde_json::json!({ "prompt": "hold", "timeout_ms": 60_000 }),
    )
    .await;
    assert_eq!(out["status"], serde_json::json!("running"), "{out}");

    let mut a = app_with_todos();
    a.executor =
        Some(lofi_core::agent::ToolExecutor::in_memory("/ws").with_subagents(registry.clone()));
    a.todos().unwrap().restore(open_items());
    assert!(a.has_running_subagents());
    arm(&mut a);
    assert!(a.take_todo_reminder_notice().is_none());
    let _ = registry.clear();
    server.abort();
    assert!(!a.has_running_subagents());
    assert!(a.take_todo_reminder_notice().is_some());
}

fn sse(events: &[serde_json::Value]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for event in events {
        let _ = writeln!(out, "data: {event}\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

async fn serve(replies: Vec<String>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        for reply in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 8192];
            let _ = stream.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (addr, handle)
}

#[tokio::test(flavor = "current_thread")]
async fn an_unclaimed_mailbox_wake_holds_the_reminder() {
    let args = serde_json::json!({
        "code": "return await lofi.subagentMailboxSend({ to: \"parent\", body: \"hi\" });",
        "description": "send mail"
    })
    .to_string();
    let tool_call = sse(&[
        serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "exec", "arguments": args }
                    }]
                },
                "finish_reason": null
            }]
        }),
        serde_json::json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ]);
    let answer = sse(&[
        serde_json::json!({
            "choices": [{ "delta": { "content": "sent" }, "finish_reason": null }]
        }),
        serde_json::json!({
            "choices": [{ "delta": {}, "finish_reason": "stop" }]
        }),
    ]);
    let (addr, server) = serve(vec![tool_call, answer]).await;
    let root = tempfile::tempdir().unwrap();
    let switcher = switcher_for(addr, root.path());
    let agent = switcher.switch(None, "test/m").await.unwrap();
    let registry = agent.subagents();
    let hook = agent.subagent_hook().expect("subagent hook");
    let out = hook(
        lofi_core::SubagentOp::Run,
        serde_json::json!({ "prompt": "send" }),
    )
    .await;
    assert_eq!(out["status"], serde_json::json!("completed"), "{out}");
    server.await.unwrap();

    let mut a = app_with_todos();
    a.executor =
        Some(lofi_core::agent::ToolExecutor::in_memory("/ws").with_subagents(registry.clone()));
    a.todos().unwrap().restore(open_items());
    assert!(a.has_unclaimed_mailbox_wake());
    arm(&mut a);
    assert!(a.take_todo_reminder_notice().is_none());
    assert!(registry.claim_mailbox_wake());
    assert!(!a.has_unclaimed_mailbox_wake());
    assert!(a.take_todo_reminder_notice().is_some());
}
