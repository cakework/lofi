use super::bash_util::{read_capped_into, PgrpKillGuard};
use super::truncate::{format_size, truncate_tail_with};
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::ctx::AutoModeQuery;
use lofi_error::{Error, Result};
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

/// Outcome the race produces: both pipes drained and `wait` returned, or the
/// join itself failed (pipe error or spawn-side I/O). The bytes read live in
/// the caller's buffers, so the arms that cut the command still report them.
type RaceInner = std::result::Result<std::process::ExitStatus, std::io::Error>;
/// How the race ended: the child exited or the join failed, the deadline
/// fired, or the run was cancelled under it. The last two tear down the same
/// way but say different things, so a guest can tell a long command from one
/// the user stopped.
enum End {
    Exited(RaceInner),
    TimedOut,
    Cancelled,
}

/// What the pipe readers collected: the merged, redacted text, and whether the
/// pipe-level cap cut it. The buffers live outside the future the deadline
/// drops, so the arms that cut the command report this too.
struct Capture {
    full: String,
    pipe_capped: bool,
}

/// What an ask prompt came to. `TimedOut` carries its own message because
/// the user never answered: the denial is the tool's, not the user's.
/// `DeadlinePassed` is the call's own deadline closing the prompt, which is
/// not the same story and must not read like a user who walked away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskVerdict {
    Approved,
    Denied,
    TimedOut,
    DeadlinePassed,
}

impl From<bool> for AskVerdict {
    fn from(approved: bool) -> Self {
        if approved {
            Self::Approved
        } else {
            Self::Denied
        }
    }
}

/// Clears a prompt's `active` flag when the ask ends. The UI drops a prompt
/// only while that flag stays true, so an exec call its deadline drops mid-ask
/// must still close its modal.
struct ActivePrompt(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for ActivePrompt {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

impl BuiltinTools {
    /// Evaluate the command against the configured and session shell policy.
    /// Auto-mode emits an evaluating confirmation request immediately and
    /// races its decision against a manual response. A configured `[[ask]]`
    /// rule skips auto mode and shows the plain policy prompt, under the
    /// auto-mode approval deadline when one is set. Presentation and timing
    /// policy belong to consumers of that event. With `steer` off, a deny keeps
    /// its refusal but drops the steering suggestion. `tool` says which caller
    /// asks: a steering rule names the tools it refuses for, and a deny reason
    /// drops the suggestion to use `jobSpawn` when `jobSpawn` is the caller.
    pub(super) async fn check_policy(
        &self,
        cmd: &str,
        steer: bool,
        tool: lofi_types::SteerTool,
    ) -> Option<Value> {
        // Allow-all auto-passes allow and ask decisions but explicit deny
        // rules still block; deny-all is absolute and overrides even the
        // allow list.
        let mode = self
            .session
            .policy_override
            .effective(self.session.auto_mode.is_some());
        if mode == lofi_types::BashApprovalMode::DenyAll {
            return Some(self.refuse(cmd, "blocked by session policy: deny all commands"));
        }
        let decision = self.session.shell_policy.evaluate(cmd);
        let suffix = decision
            .matched_command
            .as_deref()
            .map_or_default(|c| format!(" (command: {c})"));
        // A deny is authoritative and wins over steering; steering refuses
        // only what would otherwise run or prompt. The backgrounding deny
        // has no opt-out: it stays a refusal with and without steering.
        if steer && decision.action != lofi_types::PolicyAction::Deny {
            if let Some(steering) = self.session.shell_policy.steering_for(cmd, tool) {
                return Some(self.blocked_result(cmd, &steering.message));
            }
        }
        match decision.action {
            lofi_types::PolicyAction::Deny => {
                let reason = if steer && tool == lofi_types::SteerTool::Bash {
                    decision.reason.as_str()
                } else {
                    decision.reason_without_steering()
                };
                let output = format!("blocked by shell policy: {reason}{suffix}");
                Some(self.refuse(cmd, &output))
            }
            lofi_types::PolicyAction::Ask => {
                if mode == lofi_types::BashApprovalMode::AllowAll {
                    return None;
                }
                let verdict = if decision.ask_rule {
                    // A configured `[[ask]]` rule reserves the answer for
                    // the user: auto mode never sees the command, though the
                    // prompt still counts down like the auto-mode one.
                    self.confirm_decision(
                        cmd,
                        crate::ConfirmReason::Policy {
                            reason: decision.reason.clone(),
                        },
                        self.approval_timeout,
                    )
                    .await
                } else {
                    // An explicit `ask (manual)` pick bypasses an available
                    // auto mode; `ask (auto)` falls back to the manual
                    // prompt when no auto mode is configured.
                    let use_auto = mode == lofi_types::BashApprovalMode::AskAuto
                        && self.session.auto_mode.is_some();
                    match (use_auto, &self.session.auto_mode) {
                        (true, Some(auto_mode)) => self.auto_mode_decision(cmd, auto_mode).await,
                        _ => {
                            self.confirm_decision(
                                cmd,
                                crate::ConfirmReason::Policy {
                                    reason: decision.reason.clone(),
                                },
                                None,
                            )
                            .await
                        }
                    }
                };
                match verdict {
                    AskVerdict::Approved => None,
                    AskVerdict::Denied => {
                        // A rule's reason names the reservation itself; an
                        // unmatched command's says nothing about approval.
                        let reason = if decision.ask_rule {
                            format!("{}{}", decision.reason, suffix)
                        } else {
                            format!("requires confirmation: {}{}", decision.reason, suffix)
                        };
                        Some(self.refuse(cmd, &reason))
                    }
                    // The user never came back, so the command is refused on
                    // the tool's own authority rather than left waiting.
                    AskVerdict::TimedOut => Some(self.refuse(
                        cmd,
                        &format!("approval timed out: {}{}", decision.reason, suffix),
                    )),
                    // The call's deadline passed under the wait: nothing was
                    // refused, the call simply had no time left to ask in.
                    AskVerdict::DeadlinePassed => Some(self.cut_short_result(
                        cmd,
                        "timed_out",
                        &format!(
                            "the call's deadline passed before approval: {}{}",
                            decision.reason, suffix
                        ),
                        0,
                    )),
                }
            }
            lofi_types::PolicyAction::Allow => None,
        }
    }

    /// The one result shape for a command that did not live to exit: the call's
    /// deadline left nothing to spawn with (`timed_out`), the command's own
    /// `timeoutMs` fired, or the run was cancelled under it.
    /// What a command the clock cut left behind: the output it reached, with
    /// the cut marked after it. A command that printed nothing keeps the bare
    /// marker the call has always reported.
    fn reached_output(&self, capture: &Capture, marker: &str) -> String {
        let shown = self.format_bash_output(&capture.full, capture.pipe_capped);
        if shown.trim().is_empty() {
            return marker.to_string();
        }
        format!("{shown}\n\n[{marker}: the command was cut here; this is the output it reached]")
    }

    fn cut_short_result(&self, cmd: &str, status: &str, output: &str, duration_ms: u64) -> Value {
        json!({
            "ok": false,
            "output": output,
            "code": Value::Null,
            "command": cmd,
            "directory": self.session.root.display().to_string(),
            "signal": Value::Null,
            "duration_ms": duration_ms,
            "status": status,
        })
    }

    /// The one refusal path: count the call for the run's report and for the
    /// exec call it ran in, then build the result that says policy held the
    /// command back. A steering refusal does not come through here: it names
    /// its own opt-out instead.
    fn refuse(&self, cmd: &str, output: &str) -> Value {
        self.session.refused.record();
        self.refused.record();
        self.blocked_result(cmd, output)
    }

    /// Shared result shape for a command that did not run (denied, steered,
    /// or left un-confirmed). The status says only that policy held the
    /// command back; the output names the rule, or that no answer came.
    fn blocked_result(&self, cmd: &str, output: &str) -> Value {
        json!({
            "ok": false,
            "output": output,
            "code": Value::Null,
            "command": cmd,
            "directory": self.session.root.display().to_string(),
            "signal": Value::Null,
            "duration_ms": 0,
            "status": "blocked",
        })
    }

    async fn auto_mode_decision(&self, cmd: &str, auto_mode: &crate::AutoModeFn) -> AskVerdict {
        let mut evaluation = auto_mode(AutoModeQuery {
            command: cmd.to_string(),
            intent: self.intent.clone(),
        });
        let Some(confirm) = &self.confirm else {
            let outcome = guard_temp_escape(cmd, evaluation.await);
            return matches!(outcome, crate::AutoModeOutcome::Allow { .. }).into();
        };

        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let _closes = ActivePrompt(active.clone());
        let reason = std::sync::Arc::new(std::sync::Mutex::new(
            crate::ConfirmReason::AutoEvaluating {
                started_at: Instant::now(),
            },
        ));
        let deny_at = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mut response = confirm(crate::ConfirmPrompt {
            command: cmd.to_string(),
            reason: reason.clone(),
            active: active.clone(),
            deny_at: deny_at.clone(),
        });

        // Until the evaluation says the command needs an answer, the prompt
        // carries no countdown and the wait for it is unbounded: a slow
        // evaluator must not outlast the call it decides for, so the call's
        // bound closes this phase the way it closes every other ask.
        let bound = self.clock.instant();
        tokio::select! {
            biased;
            outcome = &mut evaluation => {
                let outcome = guard_temp_escape(cmd, outcome);
                let Some(decided) = Self::confirm_reason(outcome) else {
                    return AskVerdict::Approved;
                };
                *reason.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = decided;
                // The deadline is shared with the UI countdown, so the deny
                // fires at the moment the counter the user watches reaches 0.
                // An answer landing in the same poll still wins: the human
                // answered. A wait too large to represent is no deadline,
                // not a panic when the ask is decided. A prompt raised late in
                // the call is cut to the call's bound, which the wait was only
                // measured against when the call started.
                let deadline = self
                    .clock
                    .bind(self.approval_timeout, Instant::now())
                    .instant();
                *deny_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = deadline;
                let approved = if let Some(deadline) = deadline {
                    if let Ok(approved) =
                        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut response)
                            .await
                    {
                        approved
                    } else {
                        return self.ask_timeout(deadline);
                    }
                } else {
                    response.await
                };
                approved.into()
            }
            approved = &mut response => approved.into(),
            () = wait_until(bound) => AskVerdict::DeadlinePassed,
        }
    }

    /// The reason to show when the evaluator did not allow the command.
    /// A `None` return means the command runs without a prompt.
    fn confirm_reason(outcome: crate::AutoModeOutcome) -> Option<crate::ConfirmReason> {
        match outcome {
            crate::AutoModeOutcome::Allow { .. } => None,
            crate::AutoModeOutcome::Ask { reason } => {
                Some(crate::ConfirmReason::AutoAsk { reason })
            }
            crate::AutoModeOutcome::HighRisk { reason } => {
                Some(crate::ConfirmReason::AutoRisk { reason })
            }
            crate::AutoModeOutcome::Failed { reason } => {
                Some(crate::ConfirmReason::AutoFailed { reason })
            }
        }
    }

    /// Ask the user. `timeout` puts a deadline on the wait: the prompt
    /// carries it in `deny_at`, so the deny button counts down to the
    /// denial the tool makes on its own authority.
    async fn confirm_decision(
        &self,
        cmd: &str,
        reason: crate::ConfirmReason,
        timeout: Option<Duration>,
    ) -> AskVerdict {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let _closes = ActivePrompt(active.clone());
        let Some(confirm) = &self.confirm else {
            return AskVerdict::Denied;
        };
        // A wait too large to represent is no deadline, not a panic when the
        // ask is decided. A prompt never outlives the call it belongs to, so
        // the bound cuts it here the way it cuts the auto-mode one: the same
        // stop must not read differently by which ask raised the prompt.
        let deadline = self.clock.bind(timeout, Instant::now()).instant();
        let mut response = confirm(crate::ConfirmPrompt {
            command: cmd.to_string(),
            reason: std::sync::Arc::new(std::sync::Mutex::new(reason)),
            active: active.clone(),
            deny_at: std::sync::Arc::new(std::sync::Mutex::new(deadline)),
        });
        let approved = if let Some(deadline) = deadline {
            let Ok(approved) =
                tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut response)
                    .await
            else {
                return self.ask_timeout(deadline);
            };
            approved
        } else {
            response.await
        };
        approved.into()
    }

    /// What an unanswered prompt came to: the call's bound closing it, or the
    /// approval timeout doing so.
    fn ask_timeout(&self, deadline: Instant) -> AskVerdict {
        if self.clock.instant() == Some(deadline) {
            AskVerdict::DeadlinePassed
        } else {
            AskVerdict::TimedOut
        }
    }

    /// Build the host-level `sh -c` invocation: stdin null (the TUI reader
    /// thread owns the terminal stdin; inheriting it lets the tool win the
    /// read race and swallow typed keys), stdout/stderr piped, own process
    /// group so the whole tree can be killed on timeout/cancel, env resolved
    /// from the `bash` config (minimal baseline by default; specific vars
    /// opted back in via `pass_env`/`env_file`).
    fn command_for(&self, cmd: &str) -> Command {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.session.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        self.session.bash_env.apply(&mut command);
        command
    }

    /// Map the race outcome into the JSON shape returned to the guest: the
    /// child exited and both pipes drained, the join failed (pipe error or
    /// spawn-time I/O), the deadline fired, or the run was cancelled. The last
    /// two are the enum's own arms, because they differ only in what the
    /// result says.
    fn bash_result_json(
        &self,
        cmd: &str,
        timeout_ms: u64,
        started: Instant,
        mut guard: PgrpKillGuard,
        result: End,
        capture: &Capture,
    ) -> Result<Value> {
        match result {
            End::Exited(Ok(status)) => {
                guard.disarm();
                let output = self.format_bash_output(&capture.full, capture.pipe_capped);
                #[allow(clippy::cast_possible_truncation)]
                let duration_ms = started.elapsed().as_millis() as u64;
                Ok(json!({
                    "ok": status.success(),
                    "output": output,
                    "code": status.code(),
                    "command": cmd,
                    "directory": self.session.root.display().to_string(),
                    "signal": status.signal(),
                    "duration_ms": duration_ms,
                    // One vocabulary with a run and a job: a signal death is a
                    // failure the signal field explains.
                    "status": if status.success() { "completed" } else { "failed" },
                }))
            }
            End::Exited(Err(e)) => {
                drop(guard);
                Err(Error::Io(e))
            }
            End::TimedOut => {
                drop(guard);
                let output = self.reached_output(capture, "<timeout>");
                Ok(self.cut_short_result(cmd, "timed_out", &output, timeout_ms))
            }
            End::Cancelled => {
                drop(guard);
                #[allow(clippy::cast_possible_truncation)]
                let duration_ms = started.elapsed().as_millis() as u64;
                let output = self.reached_output(capture, "<cancelled>");
                Ok(self.cut_short_result(cmd, "cancelled", &output, duration_ms))
            }
        }
    }

    /// # Errors
    /// Returns [`Error::Io`] only if the process cannot be spawned.
    pub async fn bash(&self, args: Value) -> Result<Value> {
        let cmd = require_str("bash", &args, "cmd")?;
        let asked_ms = args
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_BASH_TIMEOUT_MS);
        let steer = args.get("steer").and_then(Value::as_bool).unwrap_or(true);

        if let Some(blocked) = self
            .check_policy(&cmd, steer, lofi_types::SteerTool::Bash)
            .await
        {
            return Ok(blocked);
        }

        // Read after the policy check: an approval prompt can hold the call
        // for minutes, and the command's clock starts when it may run. A
        // command never outlives the call it belongs to.
        // An instant, not a countdown: the spawn and the pipe setup below come
        // out of the command's time instead of adding to it. A bound too large
        // to represent is no deadline, not a panic.
        let end = self
            .clock
            .bind(Some(Duration::from_millis(asked_ms)), Instant::now())
            .instant();

        // `bash` is intentionally host-level: it runs the user's project
        // commands and is *not* a security sandbox. The child env is resolved
        // up front from the `bash` config: by default a minimal baseline
        // (`PATH`/`HOME`/locale) so inherited credentials never reach a
        // model-run shell, with `pass_env`/`env_file` opting specific vars
        // back in — whose values are redacted from the captured output below.
        // The child runs in its own process group (`process_group(0)`) so a
        // timeout or cancellation can kill the *entire* tree — background
        // children and grandchildren included — rather than just the `sh`
        // leader. The `PgrpKillGuard` makes that robust against early return
        // or future cancellation.
        let mut command = self.command_for(&cmd);

        // Preparation can consume what was left: an approved call, the policy
        // resolution and building the command all happen first, so the call may
        // have spent its time by now. Nothing starts after that.
        if end.is_some_and(|end| Instant::now() >= end) {
            return Ok(self.cut_short_result(&cmd, "timed_out", "<timeout>", 0));
        }
        let started = Instant::now();
        let mut child = command.spawn()?;
        let guard = PgrpKillGuard::new(child.id());
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Tool("bash: stdout pipe unavailable".into()))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Tool("bash: stderr pipe unavailable".into()))?;

        // The readers append into buffers this scope owns, so the deadline
        // dropping the future cannot take back what the command printed.
        let out = std::sync::Mutex::new(Vec::new());
        let err = std::sync::Mutex::new(Vec::new());

        // Run reads and the child wait inside the timeout so a command that
        // closes its pipes early but keeps running (`exec >/dev/null 2>&1;
        // sleep 1000`) can't outlive `timeoutMs`. `MAX_BASH_OUTPUT_BYTES` is
        // the pipe-level memory safety cap; user-visible truncation is below.
        let timed = Box::pin(async {
            let ((), (), status) = tokio::try_join!(
                read_capped_into(&mut stdout, &out, MAX_BASH_OUTPUT_BYTES),
                read_capped_into(&mut stderr, &err, MAX_BASH_OUTPUT_BYTES),
                child.wait(),
            )?;
            Ok::<_, std::io::Error>(status)
        });
        let run = async move {
            match end {
                Some(end) => {
                    match tokio::time::timeout_at(tokio::time::Instant::from_std(end), timed).await
                    {
                        Ok(inner) => End::Exited(inner),
                        Err(_) => End::TimedOut,
                    }
                }
                None => End::Exited(timed.await),
            }
        };

        // Race the run against user cancellation: while the guest awaits the
        // process, no QuickJS bytecode ticks, so the sandbox interrupt handler
        // can't observe `cancel`. Both ends tear down identically (kill the
        // process group, which EOFs the pipes); they differ only in what the
        // result says, so a cancelled command is not reported as a slow one.
        let result = match &self.cancel {
            Some(flag) => {
                let cancel_wait = crate::tools::wait_for_cancel(flag);
                tokio::pin!(cancel_wait);
                tokio::select! {
                    biased;
                    r = run => r,
                    () = &mut cancel_wait => End::Cancelled,
                }
            }
            None => run.await,
        };

        let (out, err) = (
            out.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            err.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // A full buffer means the safety cap was hit: the reader kept draining
        // the pipe and dropped the rest.
        let pipe_capped = out.len() >= MAX_BASH_OUTPUT_BYTES || err.len() >= MAX_BASH_OUTPUT_BYTES;
        let mut merged = out;
        merged.extend_from_slice(&err);
        let mut full = String::from_utf8_lossy(&merged).into_owned();
        self.session.bash_env.redact(&mut full);

        self.bash_result_json(
            &cmd,
            asked_ms,
            started,
            guard,
            result,
            &Capture { full, pipe_capped },
        )
    }

    /// Tail-truncate `full` to the configured visible-output cap and, when
    /// truncation occurs, write the full output to a temp file under the session
    /// tmp dir and append a notice pointing at it. `pipe_capped` indicates the
    /// pipe-level safety cap (8 MiB) was hit, in which case the temp file holds
    /// only what was captured.
    fn format_bash_output(&self, full: &str, pipe_capped: bool) -> String {
        // A command's conventional final newline terminates its last line; it
        // is not an additional blank line and must not consume one tail slot.
        let truncation_input = full.strip_suffix('\n').unwrap_or(full);
        let cap = self.session.truncate;
        let t = truncate_tail_with(truncation_input, cap.max_lines, cap.max_bytes);
        if !t.truncated && !pipe_capped {
            return full.to_string();
        }
        let mut out = t.content;
        let start_line = t.total_lines.saturating_sub(t.output_lines) + 1;
        let end_line = t.total_lines;
        let path = match self.write_bash_log(full) {
            Ok(p) => p,
            Err(_) => "<temp file unavailable>".to_string(),
        };
        if t.output_lines == 0 {
            let _ = write!(
            out,
            "\n\n[Showing 0 lines; first line exceeds {} limit. Full output: {path}. Use lofi.read(\"{path}\") to page through.]",
            format_size(cap.max_bytes),
        );
        } else if pipe_capped && !t.truncated {
            let _ = write!(
            out,
            "\n\n[Output exceeded {} safety cap; truncated. Full output: {path}. Use lofi.read(\"{path}\") to page through.]",
            format_size(MAX_BASH_OUTPUT_BYTES)
        );
        } else {
            let _ = write!(
            out,
            "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). Full output: {path}. Use lofi.read(\"{path}\") to page through.]",
            t.total_lines,
            format_size(cap.max_bytes)
        );
        }
        out
    }

    fn write_bash_log(&self, content: &str) -> std::io::Result<String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt as _;

        let id = temp_id();
        let path = self.session.tmp_dir.join(format!("lofi-bash-{id}.log"));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::File::open(&self.session.tmp_dir)?.sync_all()?;
        Ok(path.to_string_lossy().into_owned())
    }
}

/// Wait until `end`, or forever when the run has no cap to reach: a select
/// arm that must never fire on its own still needs a future to poll.
pub(super) async fn wait_until(end: Option<Instant>) {
    match end {
        Some(end) => tokio::time::sleep_until(tokio::time::Instant::from_std(end)).await,
        None => std::future::pending().await,
    }
}

fn temp_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{nanos:016x}")
}

/// Second layer for the temp exception. The evaluator judges command text, so
/// it cannot see a symlink planted in a temp directory or a redirected temp
/// variable. Resolve the literal temp paths a destructive command names; when
/// one resolves outside the temp directories, turn the allowance into a
/// confirmation. It never denies a command.
fn guard_temp_escape(cmd: &str, outcome: crate::AutoModeOutcome) -> crate::AutoModeOutcome {
    match outcome {
        crate::AutoModeOutcome::Allow { reason } if temp_path_escapes(cmd) => {
            crate::AutoModeOutcome::Ask {
                reason: format!(
                    "a temp path in the command resolves outside the temp directories: {reason}"
                ),
            }
        }
        other => other,
    }
}

/// Verbs whose effect is to delete or replace what they name.
const DESTRUCTIVE_VERBS: [&str; 7] = ["rm", "rmdir", "shred", "unlink", "truncate", "mv", "cp"];

fn temp_path_escapes(cmd: &str) -> bool {
    let destructive = cmd
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')'))
        .any(|word| DESTRUCTIVE_VERBS.contains(&word));
    destructive
        && temp_path_tokens(cmd)
            .iter()
            .any(|path| escapes_temp_roots(path))
}

/// The literal temp paths the command names: /tmp/..., /var/tmp/...,
/// /dev/shm/..., and the TMPDIR forms expanded with their fallback. A bare
/// variable or an unset TMPDIR names nothing resolvable, so it is skipped.
fn temp_path_tokens(cmd: &str) -> Vec<String> {
    let tmpdir = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
    cmd.split_whitespace()
        .filter_map(|token| {
            let token = token.trim_matches(|c: char| {
                matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '*' | '?')
            });
            let expanded = if let Some(rest) = token.strip_prefix("${TMPDIR:-/tmp}").or_else(|| {
                token
                    .strip_prefix("${TMPDIR}")
                    .or_else(|| token.strip_prefix("$TMPDIR"))
            }) {
                if rest.is_empty() || std::env::var("TMPDIR").is_err() {
                    return None;
                }
                format!("{tmpdir}{rest}")
            } else {
                token.to_string()
            };
            names_a_temp_path(&expanded).then_some(expanded)
        })
        .collect()
}

/// Whether the token starts in a temp directory, by the spelling the command
/// uses. The fixed paths and this process's own temp dir both count, so a
/// command naming a `tempfile` directory is checked like one naming `/tmp`.
fn names_a_temp_path(token: &str) -> bool {
    let path = std::path::Path::new(token);
    let temp_dir = std::env::temp_dir();
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .map(std::path::Path::new)
        .chain(std::iter::once(temp_dir.as_path()))
        .any(|root| path.starts_with(root))
}

/// The temp directories a delete may reach, each resolved: macOS reaches
/// `/tmp` and `/var/tmp` through symlinks, so an unresolved root would never
/// contain the path that resolve produced.
fn temp_roots() -> Vec<std::path::PathBuf> {
    let temp_dir = std::env::temp_dir();
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .map(std::path::PathBuf::from)
        .chain(std::iter::once(temp_dir))
        .map(|root| root.canonicalize().unwrap_or(root))
        .collect()
}

/// Resolve the deepest part of the path that exists and report whether it
/// stays inside a temp directory. A path whose ancestors cannot be resolved
/// at all names nothing to check.
fn escapes_temp_roots(path: &str) -> bool {
    let roots = temp_roots();
    let mut current = std::path::PathBuf::from(path);
    loop {
        if let Ok(resolved) = current.canonicalize() {
            return !roots.iter().any(|root| resolved.starts_with(root));
        }
        if !current.pop() {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::future;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    fn tools_with_auto(
        auto_mode: crate::AutoModeFn,
        confirm: crate::ConfirmFn,
    ) -> (tempfile::TempDir, BuiltinTools) {
        let dir = tempfile::tempdir().unwrap();
        let policy = crate::policy::ResolvedPolicy {
            allow: Vec::new(),
            ask: Vec::new(),
            deny: Vec::new(),
            steering: crate::policy::steer::builtin_rules(),
            wrappers: std::collections::HashMap::new(),
            redirects: lofi_types::RedirectPolicy::default(),
            heredocs: lofi_types::HeredocPolicy::default(),
            yolo: false,
        };
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tools = BuiltinTools::with_skills_dir(
            dir.path().to_path_buf(),
            None,
            tmp,
            crate::BashEnv::default(),
            policy,
            Some(confirm),
            Some(auto_mode),
            None,
        );
        (dir, tools)
    }

    #[tokio::test]
    async fn a_steering_refusal_is_not_counted_and_a_deny_is() {
        let dir = tempfile::tempdir().unwrap();
        let policy = crate::policy::ResolvedPolicy {
            allow: Vec::new(),
            ask: Vec::new(),
            deny: vec![lofi_types::CommandEntry {
                match_str: "cargo".to_string(),
                mode: lofi_types::MatchMode::Prefix,
            }],
            steering: crate::policy::steer::builtin_rules(),
            wrappers: std::collections::HashMap::new(),
            redirects: lofi_types::RedirectPolicy::default(),
            heredocs: lofi_types::HeredocPolicy::default(),
            yolo: false,
        };
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tools = BuiltinTools::with_skills_dir(
            dir.path().to_path_buf(),
            None,
            tmp,
            crate::BashEnv::default(),
            policy,
            None,
            None,
            None,
        );

        // Steering refuses on its own authority and names its own opt-out, so
        // it is not a policy refusal the run's count should report.
        assert!(tools
            .check_policy("sleep 30", true, lofi_types::SteerTool::Bash)
            .await
            .is_some());
        assert_eq!(tools.session.refused.get(), 0);
        assert_eq!(tools.refused.get(), 0);

        assert!(tools
            .check_policy("cargo --version", true, lofi_types::SteerTool::Bash)
            .await
            .is_some());
        assert_eq!(tools.session.refused.get(), 1);
        assert_eq!(tools.refused.get(), 1);
    }

    #[tokio::test]
    async fn fast_auto_approval_retires_confirmation_event() {
        let confirmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirm: crate::ConfirmFn = {
            let confirmed = confirmed.clone();
            Arc::new(move |_| {
                confirmed.store(true, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { false })
            })
        };
        let auto: crate::AutoModeFn = Arc::new(|_| {
            Box::pin(async {
                crate::AutoModeOutcome::Allow {
                    reason: "safe".to_string(),
                }
            })
        });
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);

        assert_eq!(
            tools.auto_mode_decision("echo ok", &auto).await,
            AskVerdict::Approved
        );
        assert!(confirmed.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn slow_auto_evaluation_can_be_overridden() {
        let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirm: crate::ConfirmFn = {
            let seen = seen.clone();
            Arc::new(move |prompt| {
                let evaluating = matches!(
                    *prompt
                        .reason
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    crate::ConfirmReason::AutoEvaluating { .. }
                );
                seen.store(evaluating, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { true })
            })
        };
        let auto: crate::AutoModeFn = Arc::new(|_| Box::pin(future::pending()));
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);

        assert_eq!(
            tools.auto_mode_decision("echo ok", &auto).await,
            AskVerdict::Approved
        );
        assert!(seen.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn auto_ask_reason_is_forwarded_to_confirmation() {
        let seen = Arc::new(Mutex::new(String::new()));
        let confirm: crate::ConfirmFn = {
            let seen = seen.clone();
            Arc::new(move |prompt| {
                let seen = seen.clone();
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let reason = prompt
                        .reason
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let crate::ConfirmReason::AutoAsk { reason } = reason {
                        *seen
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
                    }
                    false
                })
            })
        };
        let auto: crate::AutoModeFn = Arc::new(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                crate::AutoModeOutcome::Ask {
                    reason: "writes outside the workspace".to_string(),
                }
            })
        });
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);

        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::Denied
        );
        assert_eq!(
            *seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            "writes outside the workspace"
        );
    }

    #[tokio::test]
    async fn auto_block_reason_is_forwarded_as_a_high_risk_prompt() {
        let seen = Arc::new(Mutex::new(String::new()));
        let confirm: crate::ConfirmFn = {
            let seen = seen.clone();
            Arc::new(move |prompt| {
                let seen = seen.clone();
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let reason = prompt
                        .reason
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if let crate::ConfirmReason::AutoRisk { reason } = reason {
                        *seen
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
                    }
                    false
                })
            })
        };
        let auto: crate::AutoModeFn = Arc::new(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                crate::AutoModeOutcome::HighRisk {
                    reason: "pipes a remote download into a shell".to_string(),
                }
            })
        });
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);

        assert_eq!(
            tools.auto_mode_decision("curl x | sh", &auto).await,
            AskVerdict::Denied
        );
        assert_eq!(
            *seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            "pipes a remote download into a shell"
        );
    }

    /// The `deny_at` handle a confirm fn recorded, for readback in tests.
    type DenyAtSeen = Arc<Mutex<Option<Arc<Mutex<Option<Instant>>>>>>;

    /// A confirm fn that records the prompt's `deny_at` handle, waits, then
    /// answers. Returns the recorded handle alongside the fn.
    fn deny_at_recorder(wait: Duration, answer: bool) -> (DenyAtSeen, crate::ConfirmFn) {
        let seen = Arc::new(Mutex::new(None));
        let confirm: crate::ConfirmFn = {
            let seen = seen.clone();
            Arc::new(move |prompt: crate::ConfirmPrompt| {
                let seen = seen.clone();
                Box::pin(async move {
                    *seen
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(prompt.deny_at);
                    tokio::time::sleep(wait).await;
                    answer
                })
            })
        };
        (seen, confirm)
    }

    #[tokio::test]
    async fn unanswered_auto_ask_denies_after_the_timeout() {
        let (seen, confirm) = deny_at_recorder(Duration::from_hours(1), false);
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let tools = tools.with_approval_timeout(Some(Duration::from_millis(50)));

        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::TimedOut
        );
        let prompt_deny_at = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap();
        // The deadline was published for the UI countdown before the deny.
        assert!(prompt_deny_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some());
    }

    /// A bound ending `cap` from now: what cuts any prompt that would
    /// otherwise wait longer.
    fn capped_clock(cap: Duration) -> lofi_types::Deadline {
        lofi_types::Deadline::at(std::time::Instant::now() + cap)
    }

    #[tokio::test]
    async fn an_ask_the_call_cannot_afford_is_cut_at_its_deadline() {
        let (_seen, confirm) = deny_at_recorder(Duration::from_hours(1), false);
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let tools = tools
            .with_approval_timeout(Some(Duration::from_secs(30)))
            .with_clock(capped_clock(Duration::from_millis(50)));

        // The call's deadline is nearer than the approval timeout, so it is
        // the one that closes the prompt: the verdict names the call, not a
        // user who went away.
        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::DeadlinePassed
        );

        // A timeout with no clock waits and denies as before.
        let (_seen, confirm) = deny_at_recorder(Duration::from_hours(1), false);
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let tools = tools.with_approval_timeout(Some(Duration::from_millis(50)));
        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::TimedOut
        );
    }

    #[tokio::test]
    async fn an_evaluation_that_never_decides_is_cut_at_the_call_deadline() {
        // The prompt opens before the evaluator answers, and until it does the
        // countdown is unset: a wait bounded only by the answer would outlive
        // the call, which then settles it as blocked, for a decision nobody
        // made.
        let (_seen, confirm) = deny_at_recorder(Duration::from_hours(1), false);
        let auto: crate::AutoModeFn = Arc::new(|_| Box::pin(future::pending()));
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let tools = tools.with_clock(capped_clock(Duration::from_millis(50)));

        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::DeadlinePassed
        );
    }

    #[tokio::test]
    async fn a_manual_prompt_is_cut_at_the_call_deadline_too() {
        // An `[[ask]]` rule's prompt waits under the call's deadline, like the
        // auto-mode one: for the same command at the same instant, a bounded
        // call must not read one prompt kind as blocked and the other as
        // spent.
        let (_seen, confirm) = deny_at_recorder(Duration::from_hours(1), false);
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto, confirm);
        let tools = tools.with_clock(capped_clock(Duration::from_millis(50)));
        assert_eq!(
            tools
                .confirm_decision(
                    "cp x /tmp/x",
                    crate::ConfirmReason::Policy {
                        reason: "writes outside the workspace".to_string(),
                    },
                    None,
                )
                .await,
            AskVerdict::DeadlinePassed
        );
    }

    #[tokio::test]
    async fn an_ask_the_call_deadline_cut_reports_it_not_a_timeout() {
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(future::pending()));
        let auto = asking_auto();
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            Some(auto),
        );
        let tools = tools
            .with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto))
            .with_approval_timeout(Some(Duration::from_secs(30)))
            .with_clock(capped_clock(Duration::from_millis(50)));

        let res = tools
            .check_policy("cp x /tmp/x", true, lofi_types::SteerTool::Bash)
            .await
            .unwrap();
        assert_eq!(res["status"], json!("timed_out"));
        let output = res["output"].as_str().unwrap();
        assert!(
            output.contains("the call's deadline passed before approval"),
            "{output}"
        );
    }

    #[tokio::test]
    async fn answered_auto_ask_before_the_deadline_is_approved() {
        let (seen, confirm) = deny_at_recorder(Duration::from_millis(30), true);
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let tools = tools.with_approval_timeout(Some(Duration::from_secs(5)));

        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::Approved
        );
        let prompt_deny_at = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap();
        assert!(prompt_deny_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some());
    }

    #[tokio::test]
    async fn disabled_auto_deny_leaves_the_prompt_open() {
        let (seen, confirm) = deny_at_recorder(Duration::from_millis(30), false);
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let tools = tools.with_approval_timeout(None);

        assert_eq!(
            tools.auto_mode_decision("cp x /tmp/x", &auto).await,
            AskVerdict::Denied
        );
        let prompt_deny_at = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap();
        assert!(prompt_deny_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none());
    }

    #[tokio::test]
    async fn timed_out_approval_reports_a_denied_result() {
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(future::pending()));
        let auto = asking_auto();
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            Some(auto),
        );
        let tools = tools
            .with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto))
            .with_approval_timeout(Some(Duration::from_millis(50)));

        let res = tools
            .check_policy("cp x /tmp/x", true, lofi_types::SteerTool::Bash)
            .await
            .unwrap();
        assert_eq!(res["status"], json!("blocked"));
        let output = res["output"].as_str().unwrap();
        assert!(output.contains("approval timed out"));
    }

    /// A confirm fn that holds the prompt and records the flag the UI reads,
    /// so a test can drop the ask mid-wait and see the prompt close.
    fn held_prompt() -> (Arc<Mutex<Option<Arc<AtomicBool>>>>, crate::ConfirmFn) {
        let seen = Arc::new(Mutex::new(None));
        let confirm: crate::ConfirmFn = {
            let seen = seen.clone();
            Arc::new(move |prompt: crate::ConfirmPrompt| {
                *seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(prompt.active);
                Box::pin(future::pending::<bool>())
            })
        };
        (seen, confirm)
    }

    fn recorded_active(seen: &Arc<Mutex<Option<Arc<AtomicBool>>>>) -> Arc<AtomicBool> {
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap()
    }

    #[tokio::test]
    async fn a_dropped_ask_closes_the_prompt_it_raised() {
        // The call's deadline drops a guest mid-ask; the modal must not stay
        // up for a call that no longer exists.
        let (seen, confirm) = held_prompt();
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto.clone(), confirm);
        let dropped = tokio::time::timeout(
            Duration::from_millis(50),
            tools.auto_mode_decision("cp x /tmp/x", &auto),
        )
        .await;
        assert!(dropped.is_err(), "the ask is still waiting");
        assert!(
            !recorded_active(&seen).load(std::sync::atomic::Ordering::Relaxed),
            "the prompt closes with the call that raised it"
        );
    }

    #[tokio::test]
    async fn a_dropped_manual_ask_closes_the_prompt_it_raised() {
        let (seen, confirm) = held_prompt();
        let auto = asking_auto();
        let (_dir, tools) = tools_with_auto(auto, confirm);
        let dropped = tokio::time::timeout(
            Duration::from_millis(50),
            tools.confirm_decision(
                "cp x /tmp/x",
                crate::ConfirmReason::Policy {
                    reason: "writes outside the workspace".to_string(),
                },
                None,
            ),
        )
        .await;
        assert!(dropped.is_err(), "the ask is still waiting");
        assert!(
            !recorded_active(&seen).load(std::sync::atomic::Ordering::Relaxed),
            "the prompt closes with the call that raised it"
        );
    }

    fn asking_auto() -> crate::AutoModeFn {
        Arc::new(|_| {
            Box::pin(async {
                crate::AutoModeOutcome::Ask {
                    reason: "writes outside the workspace".to_string(),
                }
            })
        })
    }

    fn tools_with_cancel(cancel: Arc<AtomicBool>) -> (tempfile::TempDir, BuiltinTools) {
        let dir = tempfile::tempdir().unwrap();
        let auto: crate::AutoModeFn =
            Arc::new(|_| Box::pin(async { crate::AutoModeOutcome::Allow { reason: "t".into() } }));
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tools = BuiltinTools::with_skills_dir(
            dir.path().to_path_buf(),
            None,
            tmp,
            crate::BashEnv::default(),
            crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig::default()),
            None,
            Some(auto),
            None,
        )
        .with_cancel(Some(cancel));
        (dir, tools)
    }

    #[tokio::test]
    async fn cancel_terminates_a_long_running_command_promptly() {
        let marker_dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (_dir, tools) = tools_with_cancel(cancel.clone());
        let marker = marker_dir.path().to_path_buf();
        let bash = tokio::spawn(async move {
            tools
                .bash(json!({
                    "cmd": format!("sleep 30; touch {}/ran", marker.display()),
                    "timeoutMs": 60_000
                }))
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.store(true, Ordering::Relaxed);
        let settled = tokio::time::timeout(Duration::from_secs(5), bash).await;
        assert!(settled.is_ok(), "bash must settle promptly on cancel");
        let res = settled.unwrap().unwrap();
        assert_eq!(res["ok"], json!(false), "got: {res}");
        assert!(!marker_dir.path().join("ran").exists());
    }

    #[tokio::test]
    async fn bash_completes_normally_without_cancel() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (_dir, tools) = tools_with_cancel(cancel);
        let res = tools.bash(json!({ "cmd": "echo hi" })).await.unwrap();
        assert_eq!(res["ok"], json!(true), "got: {res}");
        assert_eq!(res["status"], json!("completed"));
    }

    /// The refusal runs nothing; `steer: false` reports the filter's own status.
    #[tokio::test]
    async fn steer_false_runs_a_piped_command() {
        let (_dir, tools) = tools_with_cancel(Arc::new(AtomicBool::new(false)));
        let refused = tools
            .bash(json!({ "cmd": "printf 'a\\n' | tail -1" }))
            .await
            .unwrap();
        assert_eq!(refused["status"], json!("blocked"), "got: {refused}");
        assert_eq!(refused["ok"], json!(false), "got: {refused}");
        assert!(
            refused["output"]
                .as_str()
                .unwrap()
                .contains("Output is already capped"),
            "got: {refused}"
        );
        let ran = tools
            .bash(json!({ "cmd": "printf 'a\\n' | tail -1", "steer": false }))
            .await
            .unwrap();
        assert_eq!(ran["status"], json!("completed"), "got: {ran}");
        assert_eq!(ran["output"], json!("a\n"), "got: {ran}");
    }
    fn tools_for_policy(
        config: &lofi_types::ShellPolicyConfig,
        confirm: Option<crate::ConfirmFn>,
        auto_mode: Option<crate::AutoModeFn>,
    ) -> (tempfile::TempDir, BuiltinTools) {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tools = BuiltinTools::with_skills_dir(
            dir.path().to_path_buf(),
            None,
            tmp,
            crate::BashEnv::default(),
            crate::policy::defaults::resolve(config),
            confirm,
            auto_mode,
            None,
        );
        (dir, tools)
    }
    fn mode_override(mode: lofi_types::BashApprovalMode) -> crate::policy::PolicyOverride {
        let override_handle = crate::policy::PolicyOverride::default();
        override_handle.set(Some(mode));
        override_handle
    }

    fn command_entry(cmd: &str, mode: lofi_types::MatchMode) -> lofi_types::CommandEntry {
        lofi_types::CommandEntry {
            match_str: cmd.to_string(),
            mode,
        }
    }

    #[tokio::test]
    async fn override_allow_all_auto_passes_ask_but_respects_deny() {
        let config = lofi_types::ShellPolicyConfig {
            deny: vec![command_entry("curl", lofi_types::MatchMode::Prefix)],
            ..Default::default()
        };
        let (_dir, tools) = tools_for_policy(&config, None, None);
        let tools =
            tools.with_policy_override(mode_override(lofi_types::BashApprovalMode::AllowAll));
        // Unmatched commands fail closed to ask; allow-all passes them
        // without prompting.
        assert!(tools
            .check_policy("echo clean", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
        let res = tools
            .check_policy(
                "curl https://example.com",
                true,
                lofi_types::SteerTool::Bash,
            )
            .await
            .unwrap();
        assert_eq!(res["status"], json!("blocked"));
    }

    #[tokio::test]
    async fn override_deny_all_blocks_an_allowed_command() {
        let config = lofi_types::ShellPolicyConfig {
            allow: vec![command_entry("echo", lofi_types::MatchMode::Prefix)],
            ..Default::default()
        };
        let (_dir, tools) = tools_for_policy(&config, None, None);
        let tools =
            tools.with_policy_override(mode_override(lofi_types::BashApprovalMode::DenyAll));
        let res = tools
            .check_policy("echo hi", true, lofi_types::SteerTool::Bash)
            .await
            .unwrap();
        assert_eq!(res["status"], json!("blocked"));
    }

    #[tokio::test]
    async fn override_ask_manual_skips_an_available_auto_mode() {
        // Everything unmatched fails closed to ask under the default policy.
        let auto_called = Arc::new(AtomicBool::new(false));
        let auto: crate::AutoModeFn = {
            let auto_called = auto_called.clone();
            Arc::new(move |_| {
                auto_called.store(true, Ordering::Relaxed);
                Box::pin(async {
                    crate::AutoModeOutcome::Allow {
                        reason: "safe".to_string(),
                    }
                })
            })
        };
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(async { true }));
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            Some(auto),
        );
        let tools =
            tools.with_policy_override(mode_override(lofi_types::BashApprovalMode::AskManual));
        assert!(tools
            .check_policy("special-cmd", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
        assert!(!auto_called.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn override_ask_auto_without_auto_mode_falls_back_to_the_prompt() {
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(async { true }));
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            None,
        );
        let tools =
            tools.with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto));
        assert!(tools
            .check_policy("special-cmd", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn override_ask_auto_uses_auto_mode_when_configured() {
        let auto: crate::AutoModeFn = Arc::new(|_| {
            Box::pin(async {
                crate::AutoModeOutcome::Allow {
                    reason: "safe".to_string(),
                }
            })
        });
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(async { false }));
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            Some(auto),
        );
        let tools =
            tools.with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto));
        // Auto allowed it; the manual prompt answer (false) must not win.
        assert!(tools
            .check_policy("special-cmd", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
    }

    fn allow(reason: &str) -> crate::AutoModeOutcome {
        crate::AutoModeOutcome::Allow {
            reason: reason.to_string(),
        }
    }

    #[test]
    fn temp_guard_keeps_a_plain_temp_delete_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build");
        std::fs::create_dir(&path).unwrap();
        let cmd = format!("rm -rf {}", path.display());
        assert!(!temp_path_escapes(&cmd));
        assert!(matches!(
            guard_temp_escape(&cmd, allow("safe")),
            crate::AutoModeOutcome::Allow { .. }
        ));
    }

    #[test]
    fn temp_guard_downgrades_a_symlink_planted_in_temp() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("x");
        std::os::unix::fs::symlink(std::env::current_dir().unwrap(), &link).unwrap();
        let cmd = format!("rm -rf {}", link.display());
        assert!(temp_path_escapes(&cmd));
        assert!(matches!(
            guard_temp_escape(&cmd, allow("safe")),
            crate::AutoModeOutcome::Ask { .. }
        ));
    }

    #[test]
    fn temp_guard_ignores_deletes_without_a_temp_path() {
        assert!(!temp_path_escapes("rm -rf target"));
        assert!(!temp_path_escapes("cat /tmp/notes"));
        assert!(!temp_path_escapes("echo rm /tmp/x"));
    }

    fn ask_rule_config(cmd: &str) -> lofi_types::ShellPolicyConfig {
        lofi_types::ShellPolicyConfig {
            ask: vec![command_entry(cmd, lofi_types::MatchMode::Prefix)],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_ask_rule_keeps_auto_mode_out_of_the_decision() {
        let auto_called = Arc::new(AtomicBool::new(false));
        let auto: crate::AutoModeFn = {
            let auto_called = auto_called.clone();
            Arc::new(move |_| {
                auto_called.store(true, Ordering::Relaxed);
                Box::pin(async { allow("safe") })
            })
        };
        let (seen, confirm) = deny_at_recorder(Duration::from_millis(10), true);
        let (_dir, tools) =
            tools_for_policy(&ask_rule_config("git push"), Some(confirm), Some(auto));
        let tools = tools
            .with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto))
            .with_approval_timeout(Some(Duration::from_secs(5)));

        assert!(tools
            .check_policy("git push origin main", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
        assert!(
            !auto_called.load(Ordering::Relaxed),
            "a configured ask rule must never reach the evaluator"
        );
        let prompt_deny_at = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap();
        // The countdown runs on the explicit ask too.
        assert!(prompt_deny_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some());
    }

    #[tokio::test]
    async fn an_unanswered_ask_rule_is_denied_after_the_timeout() {
        let auto: crate::AutoModeFn = Arc::new(|_| Box::pin(async { allow("safe") }));
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(future::pending()));
        let (_dir, tools) =
            tools_for_policy(&ask_rule_config("git push"), Some(confirm), Some(auto));
        let tools = tools
            .with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto))
            .with_approval_timeout(Some(Duration::from_millis(50)));

        let res = tools
            .check_policy("git push origin main", true, lofi_types::SteerTool::Bash)
            .await
            .unwrap();
        assert_eq!(res["status"], json!("blocked"));
        let output = res["output"].as_str().unwrap();
        assert!(
            output.starts_with(
                "approval timed out: requires confirmation by a configured rule: git push"
            ),
            "{output}"
        );
        assert_eq!(
            output.matches("requires confirmation").count(),
            1,
            "the reason must not repeat its own prefix: {output}"
        );
    }

    #[tokio::test]
    async fn an_unmatched_ask_still_reaches_auto_mode() {
        let auto_called = Arc::new(AtomicBool::new(false));
        let auto: crate::AutoModeFn = {
            let auto_called = auto_called.clone();
            Arc::new(move |_| {
                auto_called.store(true, Ordering::Relaxed);
                Box::pin(async { allow("safe") })
            })
        };
        let confirm: crate::ConfirmFn = Arc::new(|_| Box::pin(async { false }));
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            Some(auto),
        );
        let tools =
            tools.with_policy_override(mode_override(lofi_types::BashApprovalMode::AskAuto));

        assert!(tools
            .check_policy("special-cmd", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
        assert!(auto_called.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_manual_prompt_has_no_deadline() {
        let (seen, confirm) = deny_at_recorder(Duration::from_millis(10), true);
        let (_dir, tools) = tools_for_policy(
            &lofi_types::ShellPolicyConfig::default(),
            Some(confirm),
            None,
        );
        // The approval timeout is configured: a manual prompt must ignore it.
        let tools = tools
            .with_policy_override(mode_override(lofi_types::BashApprovalMode::AskManual))
            .with_approval_timeout(Some(Duration::from_secs(5)));

        assert!(tools
            .check_policy("special-cmd", true, lofi_types::SteerTool::Bash)
            .await
            .is_none());
        let prompt_deny_at = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap();
        assert!(prompt_deny_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none());
    }

    #[test]
    fn temp_guard_never_turns_a_non_allow_into_something_else() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("x");
        std::os::unix::fs::symlink(std::env::current_dir().unwrap(), &link).unwrap();
        let cmd = format!("rm -rf {}", link.display());
        let ask = crate::AutoModeOutcome::Ask {
            reason: "deletes".to_string(),
        };
        assert!(matches!(
            guard_temp_escape(&cmd, ask),
            crate::AutoModeOutcome::Ask { .. }
        ));
    }
}
