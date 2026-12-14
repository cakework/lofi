use super::*;

struct PanickingProvider;

#[async_trait]
impl Provider for PanickingProvider {
    async fn stream(
        &self,
        _model: &Model,
        _messages: &[Message],
        _tools: &[ToolSchema],
    ) -> lofi_error::Result<BoxStream<'static, lofi_error::Result<StreamingEvent>>> {
        panic!("provider settlement panic");
    }
}

fn panicking_agent(root: &Path) -> lofi_core::Agent {
    lofi_core::Agent::new(
        Box::new(PanickingProvider),
        Model {
            id: "panic".into(),
            name: "Panic".into(),
            provider: "test".into(),
            api: lofi_types::Api::OpenAiCompletions,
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
        },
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

async fn run_agent_task_panic_tui_e2e_child() {
    let root = tempfile::tempdir().unwrap();
    let agent = panicking_agent(root.path());
    run(TuiLaunch {
        agent: Some(std::sync::Arc::new(agent)),
        model_label: "test/panic".into(),
        thinking: ThinkingLevel::Off,
        service_tier: ServiceTier::Auto,
        ui_theme: lofi_types::ThemeMode::Dark,
        session: SessionConfig::ephemeral(root.path().to_path_buf()),
        no_models_hint: None,
        ctx_limit: 100_000,
        compaction: lofi_types::CompactionConfig::default(),
        switcher: None,
        system_prompt: String::new(),
    })
    .await
    .unwrap();
}

/// Read the pty master on its own thread, the way the e2e harness does. A
/// non-blocking read of a terminal master does not behave the same on every
/// platform, and a read that blocks inside the test holds the whole job open.
fn spawn_pty_reader(
    mut master: std::fs::File,
) -> (
    std::sync::Arc<std::sync::Mutex<String>>,
    std::thread::JoinHandle<()>,
) {
    use std::io::Read as _;

    let output = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let writer = std::sync::Arc::clone(&output);
    let reader = std::thread::spawn(move || {
        let mut chunk = [0_u8; 8192];
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => writer
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&chunk[..read])),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    (output, reader)
}

fn wait_for_tui_output(
    child: &mut std::process::Child,
    output: &std::sync::Mutex<String>,
    needle: &str,
) {
    let start = Instant::now();
    loop {
        let captured = output.lock().unwrap().clone();
        if captured.contains(needle) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {needle:?}; terminal output:\n{captured}"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "child exited: {captured}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Kill the spawned terminal, so a failed assertion cannot leave a TUI running
/// in the job and keep its log open.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn agent_task_panic_is_visible_in_tui_e2e() {
    use nix::pty::{openpty, Winsize};
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::thread;

    if std::env::var_os("LOFI_E2E_PANIC_CHILD").is_some() {
        run_agent_task_panic_tui_e2e_child().await;
        return;
    }

    let pty = openpty(
        Some(&Winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }),
        None,
    )
    .unwrap();
    let master = File::from(pty.master);
    let slave = File::from(pty.slave);
    let stdin = slave.try_clone().unwrap();
    let stdout = slave.try_clone().unwrap();
    let controlling = slave.try_clone().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "tui::tests::reliability::agent_task_panic_is_visible_in_tui_e2e",
            "--nocapture",
        ])
        .env("LOFI_E2E_PANIC_CHILD", "1")
        .env("TERM", "xterm-256color")
        .env("COLUMNS", "120")
        .env("LINES", "30")
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(slave));
    #[allow(unsafe_code)]
    unsafe {
        let fd = controlling.as_raw_fd();
        command.pre_exec(move || {
            nix::unistd::setsid().map_err(std::io::Error::from)?;
            // `TIOCSCTTY` is a `c_uint` on macOS and a `c_ulong` on Linux;
            // `ioctl` takes a `c_ulong` request on both.
            #[cfg(target_os = "macos")]
            let request = nix::libc::c_ulong::from(nix::libc::TIOCSCTTY);
            #[cfg(not(target_os = "macos"))]
            let request = nix::libc::TIOCSCTTY;
            if nix::libc::ioctl(fd, request, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = ChildGuard(command.spawn().unwrap());
    drop(controlling);

    // The child must not inherit the master, or it keeps the pty open after
    // the test gives up on it.
    nix::fcntl::fcntl(
        master.as_raw_fd(),
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )
    .unwrap();
    let (output, _reader) = spawn_pty_reader(master.try_clone().unwrap());
    let mut input = master;

    wait_for_tui_output(&mut child.0, &output, "test/panic");
    input.write_all(b"trigger panic\r").unwrap();
    input.flush().unwrap();
    wait_for_tui_output(
        &mut child.0,
        &output,
        "agent task panicked: provider settlement panic",
    );
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "child did not exit; terminal output:\n{}",
            output.lock().unwrap()
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "terminal output:\n{}",
        output.lock().unwrap()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_finished_run_settles_even_when_a_sender_outlives_it() {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let handle = tokio::spawn(async {});
    for _ in 0..10 {
        if handle.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(handle.is_finished(), "the task must finish for this test");
    // The turn's own sender died with the task; this clone stands for a
    // `TurnIo` that a worker thread kept, which is what leaves the channel
    // open after the run is over.
    tx.send(AgentEvent::Notice("late".into())).await.unwrap();
    let mut run = Some(RunHandle {
        handle,
        rx,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        preempt: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        session_cursor: std::sync::Arc::new(std::sync::Mutex::new(None)),
        user_shell: None,
    });

    super::run::close_finished_run(&mut run);

    let run = run.as_mut().expect("run kept until the loop settles it");
    assert!(
        matches!(run.rx.recv().await, Some(AgentEvent::Notice(_))),
        "buffered events still arrive first"
    );
    assert!(
        run.rx.recv().await.is_none(),
        "the loop must see the channel close with the sender still alive"
    );
    assert!(
        tx.send(AgentEvent::Notice("after".into())).await.is_err(),
        "a late sender gets a closed channel"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_quit_before_any_run_event_keeps_queued_prompts_in_the_run_session() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let agent: lofi_core::backend::BackendRef =
                std::sync::Arc::new(panicking_agent(root.path()));
            let mut a = app();
            a.session.sink = Some(lofi_core::session::sink::SessionSink::with_store(
                store::SessionStore::new(sessions.clone()),
                root.path(),
                None,
            ));
            a.session.cwd = root.path().to_path_buf();
            let mut run = None;

            spawn_prompt(
                &mut a,
                Some(&agent),
                &mut run,
                "first prompt marker".into(),
                lofi_types::PromptKind::User,
            );
            a.prompt_queue.push(QueuedPrompt {
                text: "queued prompt marker".into(),
                kind: lofi_types::PromptKind::User,
            });
            // The loop reads no run event before the quit: a worker slow to
            // reach its first event gives this order.
            assert!(super::run::finish_quit(&mut a, &mut run).await.is_none());

            let files = store::SessionStore::new(sessions)
                .list_files_for_cwd(root.path())
                .unwrap();
            assert_eq!(files.len(), 1, "the quit must reuse the run's session");
            let text = std::fs::read_to_string(files[0].path()).unwrap();
            assert!(text.contains("first prompt marker"), "{text}");
            assert!(text.contains("queued prompt marker"), "{text}");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn agent_task_panic_is_visible_and_task_settles() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let root = tempfile::tempdir().unwrap();
            let agent: lofi_core::backend::BackendRef =
                std::sync::Arc::new(panicking_agent(root.path()));
            let mut a = app();
            let mut run = None;

            spawn_prompt(
                &mut a,
                Some(&agent),
                &mut run,
                "trigger panic".into(),
                lofi_types::PromptKind::User,
            );

            let mut run = run.expect("agent run");
            while let Some(event) = run.rx.recv().await {
                a.apply_event(event);
            }
            run.handle.await.expect("agent task settled");
            a.run_finished();

            assert!(a.transcript.turns[0].blocks.iter().any(|block| matches!(
                block,
                Block::Error(message)
                    if message == "agent task panicked: provider settlement panic"
            )));
            assert!(!a.run_active());
        })
        .await;
}
