use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::ToolEvent;
use lofi_error::{Error, Result};
#[cfg(test)]
use lofi_types::HostFile;
pub(crate) mod bash;
mod bash_env;
mod edit;
mod find;
mod grep;
mod ls;
mod patch;
mod read;

mod bash_util;
pub(crate) mod fs;
mod jobs;
pub(crate) mod memory;
pub mod skills;
mod timers;
mod todos;
pub(crate) mod truncate;
mod write;

pub use bash_env::BashEnv;
pub(crate) use bash_util::wait_for_cancel;
pub use bash_util::{read_capped, PgrpKillGuard};
use fs::{
    atomic_write, canonicalize_up, create_dir_with_mode, find_walk, grant_candidate,
    is_outside_error, parse_grep_args, reject_non_regular, reject_symlink_leaf, resolve_for_read,
    set_file_mode, walk_files_capped, WalkCeilings, WalkLimit, OUTSIDE_ROOT_ERROR,
};
pub use jobs::{
    JobAttributes, JobColor, JobInfo, JobNotice, JobRegistry, JobScreen, JobScreenLine, JobSpan,
    JobStyle,
};
pub use timers::{TimerInfo, TimerRegistry};
pub use todos::{TodoPatch, TodoRegistry};
pub(crate) use truncate::{format_size, truncate_head_with};
pub use truncate::{truncate_tail_with, Truncated};

const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;

const MAX_BASH_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_READ_BYTES: usize = 32 * 1024 * 1024;
const MAX_EDIT_BYTES: usize = 8 * 1024 * 1024;
const MAX_GREP_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_GREP_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_GREP_ROWS: usize = 10_000;
const MAX_LS_ENTRIES: usize = 50_000;
const MAX_FIND_RESULTS: usize = 50_000;
const MAX_FIND_VISITED: usize = 65_536;
/// Cap on the workspace file list the `@` prompt completion keeps.
const MAX_WORKSPACE_FILES: usize = 50_000;
/// Visit cap for the workspace file walk. It is higher than `MAX_FIND_VISITED`
/// so a large tree finishes in the parallel walk and keeps its result.
const MAX_WORKSPACE_VISITED: usize = 262_144;
const MAX_GREP_VISITED: usize = 65_536;
const MAX_PENDING_IMAGES: usize = 32;

/// Fetch a required string argument, separating a missing key from a wrong
/// type so the error names the exact coercion the caller made instead of
/// the generic missing-argument guess.
pub(super) fn require_str(tool: &str, args: &Value, key: &str) -> Result<String> {
    let Some(value) = args.get(key) else {
        return Err(Error::Tool(format!("{tool}: missing '{key}'")));
    };
    let Some(text) = value.as_str() else {
        return Err(Error::Tool(format!(
            "{tool}: '{key}' must be a string, got {}",
            json_kind(value)
        )));
    };
    Ok(text.to_owned())
}

/// The JSON type name used in argument errors, matching what a model sees
/// in the tool schema.
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[derive(Clone)]
pub(crate) struct BuiltinTools {
    session: Arc<crate::ToolSession>,
    tool_cb: Option<Arc<dyn Fn(ToolEvent) + Send + Sync>>,
    tool_counter: Arc<AtomicU64>,
    image_counter: Arc<AtomicU64>,
    pending_images: Arc<Mutex<std::collections::HashMap<u64, crate::ExecImage>>>,
    confirm: Option<crate::ConfirmFn>,
    /// The exec call's stated `description`, carried from the call's
    /// context so the gate judges the call's commands with the call's own
    /// intent. `None` outside an exec call.
    intent: Option<String>,
    /// How long an auto-mode ask prompt waits for the user before auto mode
    /// denies it on its own. `None` disables the auto-deny.
    approval_timeout: Option<std::time::Duration>,
    /// The bound this exec's work runs under: the call's own `timeoutMs`,
    /// carried into every tool it starts.
    clock: lofi_types::Deadline,
    /// Grants one directory for use outside the workspace root.
    approve_dir: Option<crate::ApproveDirFn>,
    cancel: Option<Arc<AtomicBool>>,
    on_job_acquired: Option<crate::JobAcquireFn>,
    live_subagents: Option<crate::LiveSubagentsFn>,
    /// Refusals of this exec call alone; the session's count is the run's.
    refused: crate::policy::RefusalCount,
}

impl BuiltinTools {
    #[must_use]
    pub fn from_session(session: Arc<crate::ToolSession>) -> Self {
        Self {
            session,
            tool_cb: None,
            tool_counter: Arc::new(AtomicU64::new(0)),
            image_counter: Arc::new(AtomicU64::new(0)),
            pending_images: Arc::new(Mutex::new(std::collections::HashMap::new())),
            confirm: None,
            intent: None,
            approval_timeout: None,
            clock: lofi_types::Deadline::NONE,
            approve_dir: None,
            cancel: None,
            on_job_acquired: None,
            live_subagents: None,
            refused: crate::policy::RefusalCount::default(),
        }
    }

    #[must_use]
    pub fn with_tool_event(
        mut self,
        tool_cb: Option<Arc<dyn Fn(ToolEvent) + Send + Sync>>,
    ) -> Self {
        self.tool_cb = tool_cb;
        self
    }

    #[must_use]
    pub fn with_confirm(mut self, confirm: Option<crate::ConfirmFn>) -> Self {
        self.confirm = confirm;
        self
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_tool_cb(
        root: PathBuf,
        tool_cb: Option<Arc<dyn Fn(ToolEvent) + Send + Sync>>,
        tmp_dir: PathBuf,
        bash_env: BashEnv,
        shell_policy: crate::policy::ResolvedPolicy,
        confirm: Option<crate::ConfirmFn>,
    ) -> Self {
        Self::with_skills_dir(
            root,
            tool_cb,
            tmp_dir,
            bash_env,
            shell_policy,
            confirm,
            None,
            None,
        )
    }

    #[cfg(test)]
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn with_skills_dir(
        root: PathBuf,
        tool_cb: Option<Arc<dyn Fn(ToolEvent) + Send + Sync>>,
        tmp_dir: PathBuf,
        bash_env: BashEnv,
        shell_policy: crate::policy::ResolvedPolicy,
        confirm: Option<crate::ConfirmFn>,
        auto_mode: Option<crate::AutoModeFn>,
        skills_dir: Option<PathBuf>,
    ) -> Self {
        let mut session = crate::ToolSession::new(root, tmp_dir, bash_env, shell_policy)
            .with_skills_dir(skills_dir);
        session.auto_mode = auto_mode;
        Self::from_session(Arc::new(session))
            .with_tool_event(tool_cb)
            .with_confirm(confirm)
    }

    /// Sets the exec call's stated description, so auto mode judges this
    /// call's shell commands with the call's own intent.
    #[must_use]
    pub fn with_intent(mut self, intent: Option<String>) -> Self {
        self.intent = intent;
        self
    }

    /// Attaches the run's cooperative cancellation flag. Long-running tools
    /// (`bash`) race their work against it so user cancellation takes effect
    /// even while the guest is suspended awaiting the tool — the `QuickJS`
    /// interrupt handler cannot fire there, so this is the only path.
    #[must_use]
    pub fn with_cancel(mut self, cancel: Option<Arc<AtomicBool>>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Counts this call's refusals into `refused` as well as the run's.
    #[must_use]
    pub fn with_refused(mut self, refused: crate::policy::RefusalCount) -> Self {
        self.refused = refused;
        self
    }

    /// The run's cooperative cancellation flag, for bound tools that await
    /// host work outside this module (`lofi.subagent`).
    pub(crate) fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        self.cancel.clone()
    }

    /// Shares the owning session's job registry. Without this each exec
    /// would get a fresh registry and `jobStatus` on the next call could
    /// not see a job spawned by the previous one.
    #[cfg(test)]
    #[must_use]
    pub fn with_jobs(mut self, jobs: JobRegistry) -> Self {
        Arc::make_mut(&mut self.session).jobs = jobs;
        self
    }

    /// Tags spawned jobs and timers with the owning subagent run id so a
    /// subagent cancellation kills exactly its own process tree and
    /// `notifyCancel` drops exactly its own timers.
    #[cfg(test)]
    #[must_use]
    pub fn with_job_owner(mut self, owner: Option<String>) -> Self {
        Arc::make_mut(&mut self.session).job_owner = owner;
        self
    }

    #[must_use]
    pub fn with_on_job_acquired(mut self, hook: Option<crate::JobAcquireFn>) -> Self {
        self.on_job_acquired = hook;
        self
    }

    #[must_use]
    pub fn with_live_subagents(mut self, live_subagents: Option<crate::LiveSubagentsFn>) -> Self {
        self.live_subagents = live_subagents;
        self
    }

    /// Shares the session-scoped `/policy` approval override.
    #[cfg(test)]
    #[must_use]
    pub fn with_policy_override(mut self, policy_override: crate::policy::PolicyOverride) -> Self {
        Arc::make_mut(&mut self.session).policy_override = policy_override;
        self
    }

    /// Installs the outside-workspace directory grant hook.
    #[must_use]
    pub fn with_approve_dir(mut self, approve_dir: Option<crate::ApproveDirFn>) -> Self {
        self.approve_dir = approve_dir;
        self
    }

    /// Attaches granted directories, canonicalized through missing
    /// trailing components so a grant for a not-yet-created path still
    /// matches what a later resolution computes.
    #[cfg(test)]
    #[must_use]
    pub fn with_grants(mut self, grants: Vec<crate::GrantedDir>) -> Self {
        let session = Arc::make_mut(&mut self.session);
        session.grants = grants
            .into_iter()
            .map(|g| crate::GrantedDir {
                dir: canonicalize_up(&g.dir).unwrap_or(g.dir),
                access: g.access,
            })
            .collect();
        self
    }

    /// Sets the visible-output cap applied to reads and bash output.
    #[cfg(test)]
    #[must_use]
    pub fn with_truncate(mut self, truncate: lofi_types::TruncateConfig) -> Self {
        Arc::make_mut(&mut self.session).truncate = truncate;
        self
    }

    #[cfg(test)]
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.session.root
    }

    pub(super) fn register_image(&self, file: std::fs::File, bytes: usize) -> Result<u64> {
        let id = self.image_counter.fetch_add(1, Ordering::Relaxed);
        let mut images = self
            .pending_images
            .lock()
            .map_err(|_| Error::Tool("image registry lock poisoned".to_string()))?;
        if images.len() >= MAX_PENDING_IMAGES {
            return Err(Error::Tool(format!(
                "exec exceeded {MAX_PENDING_IMAGES}-image limit"
            )));
        }
        images.insert(id, crate::ExecImage { file, bytes });
        Ok(id)
    }

    pub(crate) fn take_image(&self, id: u64) -> Option<crate::ExecImage> {
        self.pending_images
            .lock()
            .ok()
            .and_then(|mut images| images.remove(&id))
    }

    #[must_use]
    pub fn tmp_dir(&self) -> &Path {
        &self.session.tmp_dir
    }

    /// Set how long an auto-mode ask prompt waits before auto mode denies
    /// it on its own. `None` (the default) disables the auto-deny.
    #[must_use]
    pub fn with_approval_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.approval_timeout = timeout;
        self
    }

    /// Clamps every command this bundle starts to what the exec has left.
    #[must_use]
    pub fn with_clock(mut self, clock: lofi_types::Deadline) -> Self {
        self.clock = clock;
        self
    }

    /// Attaches the workspace memory file `lofi.memory` reports. The path
    /// and the modes are host-chosen and never resolved from guest input.
    /// It registers the file as a root the file tools accept for read and
    /// write without a prompt.
    #[cfg(test)]
    #[must_use]
    pub fn with_memory(mut self, memory: Option<HostFile>) -> Self {
        let session = Arc::make_mut(&mut self.session);
        session.memory = memory.map(|file| {
            let canon = canonicalize_up(&file.path).unwrap_or(file.path);
            HostFile {
                path: canon,
                ..file
            }
        });
        session.recompute_read_roots();
        self
    }

    /// Read the workspace memory and report its file location; an empty
    /// string is the "no memory yet" case.
    /// # Errors
    /// Returns [`Error::Tool`] when no memory path is attached or the read
    /// fails.
    pub(crate) fn memory_read(&self) -> Result<serde_json::Value> {
        let path = self
            .session
            .memory
            .as_ref()
            .map(|file| &file.path)
            .ok_or_else(|| {
                Error::Tool("lofi.memory is not available in this context".to_string())
            })?;
        let text = memory::read(path)?;
        Ok(serde_json::json!({
            "path": path.to_string_lossy(),
            "text": text,
        }))
    }

    /// The roots a read may use: the builtin read roots plus every granted
    /// directory, whatever its level.
    fn read_roots_with_grants(&self) -> Vec<PathBuf> {
        let mut roots = self.session.read_roots.clone();
        roots.extend(self.session.grants.iter().map(|g| g.dir.clone()));
        roots
    }

    /// The roots a mutation may use without a prompt: the session temp
    /// directory, write grants, and the memory file.
    fn write_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::with_capacity(2 + self.session.grants.len());
        roots.push(self.tmp_root());
        roots.extend(
            self.session
                .grants
                .iter()
                .filter(|g| g.access.allows(lofi_types::Access::Write))
                .map(|g| g.dir.clone()),
        );
        if let Some(memory) = &self.session.memory {
            roots.push(memory.path.clone());
        }
        roots
    }

    /// The canonical session temp directory, which reads and writes both
    /// reach without a prompt.
    fn tmp_root(&self) -> PathBuf {
        self.session
            .tmp_dir
            .canonicalize()
            .unwrap_or_else(|_| self.session.tmp_dir.clone())
    }

    /// Resolves a read path that lies lexically under a skill root (global
    /// `skills_dir` or workspace `.lofi/skills`) when a symlink inside that
    /// tree points outside the allowed roots (for example into the Nix store).
    /// Rejects any `..` traversal.
    fn resolve_skill_symlink(&self, p: &str) -> Option<(PathBuf, PathBuf)> {
        if p.is_empty() {
            return None;
        }
        let raw = Path::new(p);
        let mut normalized = if raw.is_absolute() {
            PathBuf::new()
        } else {
            self.session.root.clone()
        };
        for component in raw.components() {
            match component {
                std::path::Component::ParentDir => return None,
                std::path::Component::CurDir => {}
                other => normalized.push(other.as_os_str()),
            }
        }

        let ws_skills = self.session.root.join(".lofi").join("skills");
        let mut skill_roots = vec![ws_skills];
        if let Some(sd) = &self.session.skills_dir {
            skill_roots.push(sd.clone());
            if let Ok(canon) = sd.canonicalize() {
                if canon != *sd {
                    skill_roots.push(canon);
                }
            }
        }

        let under_skill_root = skill_roots
            .iter()
            .any(|root| normalized != *root && normalized.starts_with(root));
        if !under_skill_root {
            return None;
        }

        let resolved = if normalized.exists() {
            normalized.canonicalize().ok()?
        } else {
            canonicalize_up(&normalized)?
        };
        let strip_root = if resolved.is_dir() {
            resolved.clone()
        } else {
            resolved.parent().unwrap_or(&resolved).to_path_buf()
        };
        Some((resolved, strip_root))
    }

    /// Resolves a read-only tool path against the workspace root, the
    /// registered read roots, and every granted directory. Returns the
    /// resolved path and the root that contains it, which
    /// `ls`/`find`/`grep` strip from results.
    pub(super) async fn resolve_read(&self, p: &str) -> Result<(PathBuf, PathBuf)> {
        let extra = self.read_roots_with_grants();
        if let Ok(resolved) = resolve_for_read(&self.session.root, &extra, p) {
            return Ok(resolved);
        }
        if let Some(resolved) = self.resolve_skill_symlink(p) {
            return Ok(resolved);
        }
        self.resolve_with_approval(p, extra, lofi_types::Access::Read)
            .await
    }

    /// Resolves a mutation path. Relative paths land under the workspace
    /// root. The session temp directory, the memory file, and every write
    /// grant are writable without a prompt; the skill directories stay
    /// read-only. A write anywhere else — inside a read-only grant or
    /// outside every root — offers a one-directory write grant first: the
    /// host widens a covering read-only grant or grants fresh access, and
    /// remembers the answer.
    pub(super) async fn resolve_mutate(&self, p: &str) -> Result<PathBuf> {
        // Writable without a prompt: the workspace root, the session temp
        // directory, write grants, and the memory file.
        if let Ok((resolved, _)) = resolve_for_read(&self.session.root, &self.write_roots(), p) {
            return Ok(resolved);
        }
        // A read-only builtin root (the skill directories, including symlinked
        // skill targets) cannot be widened: no grant names it, so a prompt has
        // nothing to widen.
        let tmp = self.tmp_root();
        let builtin: Vec<PathBuf> = self
            .session
            .read_roots
            .iter()
            .filter(|r| **r != tmp && self.session.memory.as_ref().is_none_or(|m| *r != &m.path))
            .cloned()
            .collect();
        if resolve_for_read(&self.session.root, &builtin, p).is_ok()
            || self.resolve_skill_symlink(p).is_some()
        {
            return Err(Error::Tool(format!("path is read-only: {p}")));
        }
        self.resolve_with_approval(p, self.write_roots(), lofi_types::Access::Write)
            .await
            .map(|(resolved, _)| resolved)
    }

    /// [`resolve_for_read`] with a one-directory grant for an absolute path
    /// the roots in `roots` reject. The grant is offered only for the
    /// outside-roots rejection — it cannot fix a "cannot resolve" or
    /// "invalid path" failure — and never for a filesystem-root candidate.
    /// On grant the granted directory is appended and the lookup runs
    /// again, so the granted root also names the root that contains the
    /// result. A grant that does not allow `requested` is treated as a
    /// refusal; a refused or unavailable approval keeps the path rejected;
    /// relative paths never reach the hook.
    async fn resolve_with_approval(
        &self,
        p: &str,
        extra_roots: Vec<PathBuf>,
        requested: lofi_types::Access,
    ) -> Result<(PathBuf, PathBuf)> {
        let mut roots = Vec::with_capacity(1 + extra_roots.len());
        roots.push(self.session.root.clone());
        roots.extend(extra_roots);
        match resolve_for_read(&roots[0], &roots[1..], p) {
            Err(err)
                if Path::new(p).is_absolute()
                    && matches!(&err, Error::Tool(msg) if is_outside_error(msg)) =>
            {
                let Some(approve) = &self.approve_dir else {
                    return Err(err);
                };
                let Some(candidate) = grant_candidate(Path::new(p)) else {
                    return Err(err);
                };
                // A prompt does not outlive the call it was raised for: the
                // clock's own instant closes it, the way it closes an ask for
                // a command. An answer landing there is refused rather than
                // acted on, so a stopped guest cannot lay down a write its
                // result does not mention.
                let bound = self.clock.instant();
                // The bound closing the prompt is the call's story, not a
                // user who walked away.
                let out_of_budget = || {
                    Error::Tool(format!(
                        "the call's deadline passed before approval: {OUTSIDE_ROOT_ERROR}: {p}"
                    ))
                };
                let answer = tokio::select! {
                    biased;
                    answer = approve(crate::DirApproval {
                        dir: candidate.dir.clone(),
                        narrow: candidate.narrow.clone(),
                        marker: candidate.marker,
                        requested,
                    }) => Some(answer),
                    () = bash::wait_until(bound) => None,
                };
                let Some(answer) = answer else {
                    return Err(out_of_budget());
                };
                let Some(granted) = answer.filter(|g| {
                    // narrow, when present, lies below the project root, so
                    // one comparison covers both units the prompt offered.
                    let unit = candidate.narrow.as_ref().unwrap_or(&candidate.dir);
                    g.access.allows(requested) && unit.starts_with(&g.dir)
                }) else {
                    return Err(Error::Tool(format!(
                        "{OUTSIDE_ROOT_ERROR}: {p} (user refused {} access to {})",
                        requested.as_str(),
                        candidate.dir.display()
                    )));
                };
                if bound.is_some_and(|end| std::time::Instant::now() >= end) {
                    return Err(out_of_budget());
                }
                roots.push(granted.dir);
                resolve_for_read(&roots[0], &roots[1..], p)
            }
            result => result,
        }
    }

    pub(crate) fn next_tool_id(&self) -> u64 {
        self.tool_counter.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn emit(&self, ev: ToolEvent) {
        if let Some(cb) = &self.tool_cb {
            cb(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tempfile::tempdir;

    /// A bound ending `left` from now.
    fn clock(left: Duration) -> lofi_types::Deadline {
        lofi_types::Deadline::at(std::time::Instant::now() + left)
    }

    fn tools() -> (tempfile::TempDir, BuiltinTools) {
        let dir = tempdir().unwrap();
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tools = tools_in(dir.path().to_path_buf(), tmp);
        (dir, tools)
    }

    /// A policy that allows every command, so a test exercises the file
    /// tools rather than the shell rules.
    fn yolo_policy() -> crate::policy::ResolvedPolicy {
        crate::policy::ResolvedPolicy {
            allow: Vec::new(),
            ask: Vec::new(),
            deny: Vec::new(),
            steering: crate::policy::steer::builtin_rules(),
            wrappers: std::collections::HashMap::new(),
            redirects: lofi_types::RedirectPolicy::default(),
            heredocs: lofi_types::HeredocPolicy::default(),
            yolo: true,
        }
    }

    /// A bundle whose registered read root (`tmp_dir`) sits outside the
    /// workspace root, like the real session temporary directory.
    fn tools_in(root: PathBuf, tmp_dir: PathBuf) -> BuiltinTools {
        BuiltinTools::with_tool_cb(root, None, tmp_dir, BashEnv::default(), yolo_policy(), None)
    }

    /// A host-owned target with the state-tree modes, the way the host
    /// hands the memory file to the tools.
    fn host_file(path: &std::path::Path) -> HostFile {
        HostFile {
            path: path.to_path_buf(),
            dir_mode: 0o700,
            file_mode: 0o600,
        }
    }

    fn grep_lines(v: &Value) -> Vec<String> {
        v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                format!(
                    "{}:{}:{}",
                    m["file"].as_str().unwrap_or(""),
                    m["line"].as_u64().unwrap_or(0),
                    m["content"].as_str().unwrap_or("")
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn read_file() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "hello").unwrap();
        let v = tools.read("a.txt", None, None).await.unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["content"], json!("hello"));
    }

    #[tokio::test]
    async fn patch_applies_unified_diff() {
        let (_dir, tools) = tools();
        std::fs::write(
            tools.root().join("p.txt"),
            "alpha\nbeta\ngamma\ndelta\nepsilon\n",
        )
        .unwrap();
        let patch = "--- a/p.txt\n+++ b/p.txt\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma\n@@ -4,2 +4,2 @@\n-delta\n+DELTA\n epsilon\n";
        let v = tools
            .patch(json!({ "path": "p.txt", "patch": patch }))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["hunks"], json!(2));
        let content = std::fs::read_to_string(tools.root().join("p.txt")).unwrap();
        assert_eq!(content, "alpha\nBETA\ngamma\nDELTA\nepsilon\n");
    }

    #[tokio::test]
    async fn patch_errors_on_missing_context() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("q.txt"), "one\ntwo\n").unwrap();
        let err = tools
            .patch(json!({ "path": "q.txt", "patch": "@@ -1,2 +1,2 @@\n-nope\n+NOPE\n two\n" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("context not found"), "got: {err}");
    }

    #[tokio::test]
    async fn read_offset_skips_lines() {
        let (_dir, tools) = tools();
        let content = (0..10)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(tools.root().join("big.txt"), content).unwrap();
        let v = tools.read("big.txt", Some(3), None).await.unwrap();
        let s = v["content"].as_str().unwrap();
        assert!(s.starts_with("line2"), "got: {s}");
        assert!(!s.contains("line1\n"));
    }

    #[tokio::test]
    async fn read_limit_caps_line_count() {
        let (_dir, tools) = tools();
        let content = (0..10)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(tools.root().join("big.txt"), content).unwrap();
        let v = tools.read("big.txt", Some(1), Some(3)).await.unwrap();
        assert_eq!(v["content"], json!("line0\nline1\nline2"));
        assert_eq!(v["truncated"], json!(true));
        assert_eq!(v["total_lines"], json!(10));
    }

    #[tokio::test]
    async fn read_next_offset_pages_to_eof() {
        let (_dir, tools) = tools();
        let content = (0..10)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(tools.root().join("big.txt"), content).unwrap();

        let v = tools.read("big.txt", Some(1), Some(3)).await.unwrap();
        assert_eq!(v["next_offset"], json!(4));
        assert_eq!(v["truncated"], json!(true));

        let v = tools.read("big.txt", Some(4), Some(3)).await.unwrap();
        assert_eq!(v["content"], json!("line3\nline4\nline5"));
        assert_eq!(v["next_offset"], json!(7));

        let v = tools.read("big.txt", Some(10), None).await.unwrap();
        assert_eq!(v["truncated"], json!(false));
        assert_eq!(v["next_offset"], json!(null));
    }

    #[tokio::test]
    async fn read_next_offset_skips_overlong_line() {
        // A single line larger than max_bytes returns no content; the cursor
        // must still advance so paging loops do not stall on it.
        let (_dir, tools) = tools();
        let long = "x".repeat(truncate::DEFAULT_MAX_BYTES + 1);
        std::fs::write(tools.root().join("long.txt"), format!("{long}\nshort")).unwrap();
        let v = tools.read("long.txt", Some(1), None).await.unwrap();
        assert_eq!(v["content"], json!(""));
        assert_eq!(v["truncated"], json!(true));
        assert_eq!(v["next_offset"], json!(2));
        let v = tools.read("long.txt", Some(2), None).await.unwrap();
        assert_eq!(v["content"], json!("short"));
        assert_eq!(v["next_offset"], json!(null));
    }

    #[tokio::test]
    async fn read_offset_beyond_end_errors() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "one\ntwo").unwrap();
        let err = tools.read("a.txt", Some(99), None).await.unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn read_escape_rejected() {
        let (_dir, tools) = tools();
        let err = tools.read("../escape", None, None).await.unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn read_absolute_path_in_read_root() {
        let (_dir, tools) = tools();
        std::fs::write(tools.tmp_dir().join("log.txt"), "first\nsecond\nthird").unwrap();
        let path = tools
            .tmp_dir()
            .join("log.txt")
            .to_string_lossy()
            .into_owned();
        let v = tools.read(&path, None, None).await.unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["content"], json!("first\nsecond\nthird"));
    }

    #[tokio::test]
    async fn read_absolute_path_outside_roots_rejected() {
        let (_dir, tools) = tools();
        let err = tools.read("/etc/passwd", None, None).await.unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn parent_dir_in_nonexistent_tail_rejected() {
        // A `..` after a not-yet-created component must not be collapsible
        // into an ancestor that passes the root check.
        let (_dir, tools) = tools();
        let err = tools
            .write(json!({ "path": "new/../../escape.txt", "text": "x" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
        assert!(!std::path::Path::new("escape.txt").exists());
    }

    #[tokio::test]
    async fn absolute_path_rejected() {
        let (_dir, tools) = tools();
        let err = tools.read("/etc/passwd", None, None).await.unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn ls_lists_entries() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("b.txt"), "b").unwrap();
        std::fs::create_dir(tools.root().join("sub")).unwrap();
        std::fs::write(tools.root().join("sub/c.txt"), "c").unwrap();
        let v = tools.ls("").await.unwrap();
        let entries: Vec<&str> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str())
            .collect();
        assert_eq!(v["ok"], json!(true));
        assert!(entries.contains(&"b.txt"));
        assert!(entries.contains(&"sub"));
    }

    #[tokio::test]
    async fn find_glob() {
        let (_dir, tools) = tools();
        std::fs::create_dir_all(tools.root().join("src")).unwrap();
        std::fs::write(tools.root().join("src/a.rs"), "").unwrap();
        std::fs::write(tools.root().join("src/b.txt"), "").unwrap();
        std::fs::write(tools.root().join("root.rs"), "").unwrap();
        let v = tools.find("**/*.rs", None, false).await.unwrap();
        let matches: Vec<&str> = v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str())
            .collect();
        assert_eq!(v["ok"], json!(true));
        assert!(matches.contains(&"root.rs"));
        assert!(matches.contains(&"src/a.rs"));
        assert!(!matches.contains(&"src/b.txt"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn find_follows_symlinked_file() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("real.rs"), "").unwrap();
        symlink("real.rs", tools.root().join("link.rs")).unwrap();
        let v = tools.find("**/*.rs", None, false).await.unwrap();
        let matches: Vec<&str> = v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str())
            .collect();
        assert!(matches.contains(&"link.rs"), "matches: {matches:?}");
        assert!(matches.contains(&"real.rs"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn find_follows_symlinked_dir() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        std::fs::create_dir_all(tools.root().join("realdir")).unwrap();
        std::fs::write(tools.root().join("realdir/inner.rs"), "").unwrap();
        symlink("realdir", tools.root().join("linkdir")).unwrap();
        let v = tools.find("**/*.rs", None, false).await.unwrap();
        let matches: Vec<&str> = v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str())
            .collect();
        assert!(
            matches.contains(&"linkdir/inner.rs"),
            "matches: {matches:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn find_does_not_follow_symlinked_dir_outside_read_root() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "secret").unwrap();
        symlink(outside.path(), tools.root().join("outside")).unwrap();

        let v = tools.find("**/*.rs", None, false).await.unwrap();
        let matches: Vec<&str> = v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str())
            .collect();
        assert!(
            !matches.contains(&"outside/secret.rs"),
            "matches: {matches:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_does_not_follow_symlinked_dir_outside_read_root() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
        symlink(outside.path(), tools.root().join("outside")).unwrap();

        let v = tools.grep(json!("needle"), None).await.unwrap();
        assert!(v["matches"].as_array().unwrap().is_empty(), "result: {v}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recursive_tools_keep_subdir_walk_inside_its_read_root() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        std::fs::create_dir_all(tools.root().join("sub")).unwrap();
        std::fs::write(tools.root().join("peer.txt"), "needle\n").unwrap();
        std::fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
        symlink(outside.path(), tools.root().join("sub/outside")).unwrap();

        let found = tools.find("**/*.txt", Some("sub"), false).await.unwrap();
        assert!(
            found["matches"].as_array().unwrap().is_empty(),
            "result: {found}"
        );
        let grepped = tools.grep(json!("needle"), Some("sub")).await.unwrap();
        assert!(
            grepped["matches"].as_array().unwrap().is_empty(),
            "result: {grepped}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recursive_tools_skip_symlink_cycles() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        std::fs::create_dir_all(tools.root().join("sub")).unwrap();
        std::fs::write(tools.root().join("sub/a.txt"), "needle\n").unwrap();
        symlink("..", tools.root().join("sub/loop")).unwrap();

        let found = tools.find("**/*.txt", None, false).await.unwrap();
        assert_eq!(found["matches"], json!(["sub/a.txt"]));
        let grepped = tools.grep(json!("needle"), None).await.unwrap();
        assert_eq!(grepped["matches"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn grep_basic_and_case_insensitive() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "Foo\nbar\nFOO\n").unwrap();
        let v = tools.grep(json!("FOO"), None).await.unwrap();
        let lines = grep_lines(&v);
        assert!(lines.contains(&"a.txt:3:FOO".to_string()));
        assert!(!lines.contains(&"a.txt:1:Foo".to_string()));

        let v = tools
            .grep(json!({ "regex": "foo", "ic": true }), None)
            .await
            .unwrap();
        let lines = grep_lines(&v);
        assert!(lines.contains(&"a.txt:1:Foo".to_string()));
        assert!(lines.contains(&"a.txt:3:FOO".to_string()));
    }

    #[tokio::test]
    async fn grep_object_with_context() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "l1\nl2\nMATCH\nl4\nl5\n").unwrap();
        let v = tools
            .grep(json!({ "regex": "MATCH", "ctx": 1 }), None)
            .await
            .unwrap();
        let lines = grep_lines(&v);
        assert!(lines.contains(&"a.txt:2:l2".to_string()));
        assert!(lines.contains(&"a.txt:3:MATCH".to_string()));
        assert!(lines.contains(&"a.txt:4:l4".to_string()));
    }

    #[tokio::test]
    async fn grep_single_file_path() {
        // A regular-file `path` scans just that file instead of silently
        // returning nothing (the directory walk returns early on a file).
        let (_dir, tools) = tools();
        std::fs::create_dir_all(tools.root().join("sub")).unwrap();
        std::fs::write(tools.root().join("sub/a.txt"), "alpha\n").unwrap();
        std::fs::write(tools.root().join("sub/b.txt"), "beta\n").unwrap();
        let v = tools.grep(json!("alpha"), Some("sub/a.txt")).await.unwrap();
        let lines = grep_lines(&v);
        assert!(lines.contains(&"sub/a.txt:1:alpha".to_string()));
        assert!(lines.iter().all(|l| !l.contains("b.txt")));
    }

    #[tokio::test]
    async fn write_then_read_round_trip() {
        let (_dir, tools) = tools();
        let v = tools
            .write(json!({ "path": "nested/x.txt", "text": "hi" }))
            .await
            .unwrap();
        assert_eq!(v["content"], json!("hi"));
        assert_eq!(v["ok"], json!(true));
        let v = tools.read("nested/x.txt", None, None).await.unwrap();
        assert_eq!(v["content"], json!("hi"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_follows_leaf_symlink() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("real.txt"), "payload").unwrap();
        symlink("real.txt", tools.root().join("link.txt")).unwrap();
        let v = tools.read("link.txt", None, None).await.unwrap();
        assert_eq!(v["content"], json!("payload"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_edit_reject_leaf_symlink() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("real.txt"), "payload").unwrap();
        symlink("real.txt", tools.root().join("link.txt")).unwrap();
        let err = tools
            .write(json!({ "path": "link.txt", "text": "x" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symlink"));
        let err = tools
            .edit(json!({ "path": "link.txt", "old": "a", "new": "b" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symlink"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_rejects_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        // A dangling leaf symlink must not be followed (which could create
        // its target, potentially outside the workspace).
        symlink("/nonexistent/elsewhere", tools.root().join("dangling")).unwrap();
        let err = tools
            .write(json!({ "path": "dangling", "text": "x" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("symlink"));
    }

    #[tokio::test]
    async fn write_escape_rejected() {
        let (_dir, tools) = tools();
        let err = tools
            .write(json!({ "path": "../escape", "text": "x" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn edit_success() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "alpha beta gamma").unwrap();
        let v = tools
            .edit(json!({ "path": "a.txt", "old": "beta", "new": "BETA" }))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["old"], json!("beta"));
        assert_eq!(v["new"], json!("BETA"));
        let v = tools.read("a.txt", None, None).await.unwrap();
        assert_eq!(v["content"], json!("alpha BETA gamma"));
    }

    #[tokio::test]
    async fn edit_error_zero_occurrences() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "alpha beta").unwrap();
        let err = tools
            .edit(json!({ "path": "a.txt", "old": "zzz", "new": "y" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn edit_error_multiple_occurrences() {
        let (_dir, tools) = tools();
        std::fs::write(tools.root().join("a.txt"), "x x x").unwrap();
        let err = tools
            .edit(json!({ "path": "a.txt", "old": "x", "new": "y" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn edit_escape_rejected() {
        let (_dir, tools) = tools();
        let err = tools
            .edit(json!({ "path": "../escape", "old": "a", "new": "b" }))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Tool(_)));
    }

    #[tokio::test]
    async fn bash_echo() {
        let (_dir, tools) = tools();
        let v = tools.bash(json!({ "cmd": "echo hello" })).await.unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["code"], json!(0));
        assert!(v["output"].as_str().unwrap().contains("hello"));
        assert_eq!(v["command"], json!("echo hello"));
        assert_eq!(v["directory"], json!(tools.root().display().to_string()));
        assert_eq!(v["signal"], Value::Null);
        assert_eq!(v["status"], json!("completed"));
        assert!(v["duration_ms"].as_u64().is_some());
    }

    #[tokio::test]
    async fn bash_sleep_command_is_refused_by_steering() {
        let (_dir, tools) = tools();
        let v = tools.bash(json!({ "cmd": "sleep 0.1" })).await.unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["status"], json!("blocked"));
        assert_eq!(v["duration_ms"], json!(0));
        let output = v["output"].as_str().unwrap();
        assert!(output.contains("End the turn"), "output: {output}");
        assert!(
            output.contains("Set steer: false to run this command."),
            "output: {output}"
        );
    }

    #[tokio::test]
    async fn bash_steer_false_runs_the_command() {
        let (_dir, tools) = tools();
        let v = tools
            .bash(json!({ "cmd": "sleep 0.1", "steer": false }))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(true));
        assert!(!v["output"].as_str().unwrap().contains("Steering"));
    }

    /// A tool bundle whose policy steers one command by prefix. `yolo` is
    /// on, so a command only fails to run when steering refuses it.
    fn tools_steering(match_str: &str, hint: &str) -> (tempfile::TempDir, BuiltinTools) {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        // Resolved from a config so the standard wrappers apply: `sudo git`
        // must be steered exactly as `git` is.
        let policy = crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig {
            yolo: true,
            steer: vec![lofi_types::SteerEntry {
                match_str: match_str.to_string(),
                mode: Some(lofi_types::MatchMode::Prefix),
                hint: hint.to_string(),
                tools: Vec::new(),
                enabled: true,
            }],
            ..lofi_types::ShellPolicyConfig::default()
        });
        let tools = BuiltinTools::with_tool_cb(
            dir.path().to_path_buf(),
            None,
            tmp,
            BashEnv::default(),
            policy,
            None,
        );
        (dir, tools)
    }

    #[tokio::test]
    async fn a_configured_steer_rule_refuses_the_command_with_its_hint() {
        let (dir, tools) =
            tools_steering("git", "Use jj instead: jj status, jj diff -s, jj commit.");
        // `yolo` allows everything here, so a command that runs would run.
        // `sudo` cannot show the wrapper case: the universal deny refuses it
        // before steering is consulted, so `env` stands in for it.
        for cmd in ["git status", "env git status"] {
            let v = tools
                .bash(json!({ "cmd": cmd, "timeoutMs": 5000 }))
                .await
                .unwrap();
            assert_eq!(v["status"], json!("blocked"), "cmd: {cmd}");
            let output = v["output"].as_str().unwrap();
            assert!(
                output.contains("Steering: Use jj instead: jj status, jj diff -s, jj commit."),
                "cmd: {cmd}, output: {output}"
            );
            // The opt-out is named once, by the tool, not by the hint.
            assert_eq!(output.matches("Set steer: false").count(), 1, "{output}");
        }
        // The rule names a program, not a word: nothing else is steered.
        std::fs::create_dir_all(dir.path().join("tmp")).unwrap();
        std::fs::write(dir.path().join("tmp/git-notes"), "notes").unwrap();
        for cmd in ["printf git", "grep -rn git .", "cat tmp/git-notes"] {
            let v = tools
                .bash(json!({ "cmd": cmd, "timeoutMs": 5000 }))
                .await
                .unwrap();
            // A non-zero exit is fine here; only a steering refusal is not.
            assert_ne!(v["status"], json!("blocked"), "cmd: {cmd}");
            assert!(
                !v["output"].as_str().unwrap().contains("Steering"),
                "cmd: {cmd}, output: {output}",
                output = v["output"]
            );
        }
    }

    #[tokio::test]
    async fn a_configured_steer_rule_is_turned_off_by_steer_false() {
        let (_dir, tools) = tools_steering("printf", "Use lofi.read instead.");
        let steered = tools.bash(json!({ "cmd": "printf hold" })).await.unwrap();
        assert_eq!(steered["status"], json!("blocked"));
        let opted_out = tools
            .bash(json!({ "cmd": "printf hold", "steer": false }))
            .await
            .unwrap();
        assert_eq!(opted_out["status"], json!("completed"));
        assert_eq!(opted_out["output"], json!("hold"));
    }

    #[tokio::test]
    async fn a_configured_rule_replaces_a_built_in_hint_and_leaves_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        // Both rules present: the configured one covers sleep, and the
        // built-in patterns still cover the command no rule names.
        let policy = crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig {
            yolo: true,
            steer: vec![
                lofi_types::SteerEntry {
                    match_str: "git".to_string(),
                    mode: Some(lofi_types::MatchMode::Prefix),
                    hint: "Use jj instead.".to_string(),
                    tools: Vec::new(),
                    enabled: true,
                },
                lofi_types::SteerEntry {
                    match_str: "sleep".to_string(),
                    mode: Some(lofi_types::MatchMode::Prefix),
                    hint: "Configured sleep hint.".to_string(),
                    tools: Vec::new(),
                    enabled: true,
                },
            ],
            ..lofi_types::ShellPolicyConfig::default()
        });
        let tools = BuiltinTools::with_tool_cb(
            dir.path().to_path_buf(),
            None,
            tmp,
            BashEnv::default(),
            policy,
            None,
        );

        let sleep = tools.bash(json!({ "cmd": "sleep 30" })).await.unwrap();
        assert_eq!(sleep["status"], json!("blocked"));
        let output = sleep["output"].as_str().unwrap();
        assert!(
            output.contains("Configured sleep hint."),
            "output: {output}"
        );
        assert!(!output.contains("foreground sleep"), "output: {output}");

        let cli = tools.bash(json!({ "cmd": "claude -p x" })).await.unwrap();
        assert_eq!(cli["status"], json!("blocked"));
        let output = cli["output"].as_str().unwrap();
        assert!(output.contains("lofi.subagent"), "output: {output}");
    }

    #[tokio::test]
    async fn a_steer_rule_wins_over_an_ask_rule() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let policy = crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig {
            ask: vec![lofi_types::CommandEntry {
                match_str: "git".to_string(),
                mode: lofi_types::MatchMode::Prefix,
            }],
            steer: vec![lofi_types::SteerEntry {
                match_str: "git".to_string(),
                mode: Some(lofi_types::MatchMode::Prefix),
                hint: "Use jj instead.".to_string(),
                tools: Vec::new(),
                enabled: true,
            }],
            ..lofi_types::ShellPolicyConfig::default()
        });
        // A confirmed ask would run the command, so the counter proves the
        // steer refusal came first.
        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirm: crate::ConfirmFn = {
            let asked = asked.clone();
            Arc::new(move |_| {
                asked.store(true, std::sync::atomic::Ordering::Relaxed);
                Box::pin(async { true })
            })
        };
        let tools = BuiltinTools::with_skills_dir(
            dir.path().to_path_buf(),
            None,
            tmp,
            BashEnv::default(),
            policy,
            Some(confirm),
            None,
            None,
        );
        let v = tools
            .bash(json!({ "cmd": "git status", "timeoutMs": 5000 }))
            .await
            .unwrap();
        assert_eq!(v["status"], json!("blocked"));
        assert!(
            v["output"].as_str().unwrap().contains("Use jj instead."),
            "output: {}",
            v["output"]
        );
        assert!(
            !asked.load(std::sync::atomic::Ordering::Relaxed),
            "steering refuses before the ask is raised"
        );
    }

    #[tokio::test]
    async fn a_steer_rule_matches_through_a_leading_assignment() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("lofi-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let policy = crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig {
            yolo: true,
            steer: vec![lofi_types::SteerEntry {
                match_str: "git".to_string(),
                mode: Some(lofi_types::MatchMode::Prefix),
                hint: "Use jj instead.".to_string(),
                tools: Vec::new(),
                enabled: true,
            }],
            ..lofi_types::ShellPolicyConfig::default()
        });
        let tools = BuiltinTools::with_tool_cb(
            dir.path().to_path_buf(),
            None,
            tmp,
            BashEnv::default(),
            policy,
            None,
        );
        // The assignment applies to the command, so it is the same git call.
        let v = tools
            .bash(json!({ "cmd": "GIT_PAGER=cat git status", "timeoutMs": 5000 }))
            .await
            .unwrap();
        assert_eq!(v["status"], json!("blocked"));
        assert!(
            v["output"].as_str().unwrap().contains("Use jj instead."),
            "output: {}",
            v["output"]
        );
    }

    #[tokio::test]
    async fn a_deny_rule_beats_a_configured_steer_rule() {
        let (dir, _) = tools_steering("git", "Use jj instead.");
        let tmp = dir.path().join("lofi-tmp");
        let policy = crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig {
            deny: vec![lofi_types::CommandEntry {
                match_str: "git".to_string(),
                mode: lofi_types::MatchMode::Prefix,
            }],
            steer: vec![lofi_types::SteerEntry {
                match_str: "git".to_string(),
                mode: Some(lofi_types::MatchMode::Prefix),
                hint: "Use jj instead.".to_string(),
                tools: Vec::new(),
                enabled: true,
            }],
            ..lofi_types::ShellPolicyConfig::default()
        });
        let tools = BuiltinTools::with_tool_cb(
            dir.path().to_path_buf(),
            None,
            tmp,
            BashEnv::default(),
            policy,
            None,
        );
        let v = tools
            .bash(json!({ "cmd": "git status", "timeoutMs": 5000 }))
            .await
            .unwrap();
        assert_eq!(v["status"], json!("blocked"));
        let output = v["output"].as_str().unwrap();
        assert!(output.contains("denied: git"), "output: {output}");
        assert!(!output.contains("Steering"), "output: {output}");
    }

    #[tokio::test]
    async fn bash_external_agent_cli_is_refused_by_steering() {
        let (_dir, tools) = tools();
        // The refusal follows the parsed command shape: the CLI need not
        // exist, and the command does not run.
        let v = tools
            .bash(json!({ "cmd": "codex --help", "timeoutMs": 5000 }))
            .await
            .unwrap();
        assert_eq!(v["status"], json!("blocked"));
        assert!(v["output"].as_str().unwrap().contains("lofi.subagent"));
    }

    #[tokio::test]
    async fn bash_backgrounding_refusal_names_jobspawn() {
        let (_dir, tools) = tools();
        let v = tools.bash(json!({ "cmd": "sleep 30 &" })).await.unwrap();
        assert_eq!(v["status"], json!("blocked"));
        let output = v["output"].as_str().unwrap();
        assert!(output.contains("bare & is not allowed"), "output: {output}");
        assert!(output.contains("jobSpawn"), "output: {output}");
        // The refusal has no opt-out; no line may promise one.
        assert!(!output.contains("steer: false"), "output: {output}");
    }

    #[tokio::test]
    async fn bash_backgrounding_refusal_drops_the_suggestion_with_steer_false() {
        let (_dir, tools) = tools();
        // Every detach idiom keeps its refusal with steer: false; only the
        // jobSpawn suggestion is dropped.
        for (cmd, base) in [
            ("sleep 0.1 &", "bare & is not allowed"),
            ("nohup sleep 5", "nohup is not allowed"),
        ] {
            let v = tools
                .bash(json!({ "cmd": cmd, "steer": false }))
                .await
                .unwrap();
            assert_eq!(v["status"], json!("blocked"), "cmd: {cmd}");
            let output = v["output"].as_str().unwrap();
            assert!(output.contains(base), "cmd: {cmd}, output: {output}");
            assert!(!output.contains("jobSpawn"), "cmd: {cmd}, output: {output}");
            assert!(
                !output.contains("steer: false"),
                "cmd: {cmd}, output: {output}"
            );
        }
    }

    #[tokio::test]
    async fn bash_keeps_only_a_compact_tail_and_saves_full_output() {
        // A bash output cap this small forces truncation of a 30-line output
        // so the tail behavior is pinchable in a tiny fixture.
        let (_dir, tools) = {
            let (d, t) = tools();
            (
                d,
                t.with_truncate(lofi_types::TruncateConfig {
                    max_lines: 20,
                    max_bytes: 4096,
                }),
            )
        };
        let v = tools
            .bash(json!({
                "cmd": "i=1; while [ $i -le 30 ]; do echo line$i; i=$((i + 1)); done"
            }))
            .await
            .unwrap();
        let output = v["output"].as_str().unwrap();
        assert!(!output.contains("line10\n"), "output: {output}");
        assert!(output.starts_with("line11\n"), "output: {output}");
        assert!(output.contains("line30\n"), "output: {output}");
        assert!(output.contains("[Showing lines 11-30 of 30 (4.0KB limit)."));

        let path = output
            .split("Full output: ")
            .nth(1)
            .and_then(|tail| tail.split(". Use lofi.read").next())
            .unwrap();
        let full = std::fs::read_to_string(path).unwrap();
        assert!(full.starts_with("line1\n"));
        assert!(full.contains("line30\n"));
    }

    #[tokio::test]
    async fn bash_nonzero_exit() {
        let (_dir, tools) = tools();
        let v = tools.bash(json!({ "cmd": "false" })).await.unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_ne!(v["code"], json!(0));
    }

    #[tokio::test]
    async fn bash_timeout() {
        let (_dir, tools) = tools();
        // Not a plain `sleep`: steering refuses that command, and this
        // test pins the bare timeout output.
        let v = tools
            .bash(json!({ "cmd": "tail -f /dev/null", "timeoutMs": 50 }))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["output"], json!("<timeout>"));
        assert_eq!(v["code"], Value::Null);
        assert_eq!(v["status"], json!("timed_out"));
        assert_eq!(v["duration_ms"], json!(50));
        assert_eq!(v["signal"], Value::Null);
        assert_eq!(v["command"], json!("tail -f /dev/null"));
    }

    /// A command the clock cuts keeps what it printed: the readers own the
    /// bytes, so dropping the timed future cannot take them back.
    #[tokio::test]
    async fn bash_timeout_keeps_the_output_it_reached() {
        let (_dir, tools) = tools();
        let v = tools
            .bash(json!({
                "cmd": "echo reached; tail -f /dev/null",
                "timeoutMs": 200,
                "steer": false,
            }))
            .await
            .unwrap();

        assert_eq!(v["status"], json!("timed_out"));
        let output = v["output"].as_str().unwrap();
        assert!(output.starts_with("reached"), "{output}");
        assert!(
            output.contains("<timeout>"),
            "a cut command has to say it was cut: {output}"
        );
    }

    #[tokio::test]
    async fn bash_signal_death_reports_signal() {
        let (_dir, tools) = tools();
        let v = tools.bash(json!({ "cmd": "kill -9 $$" })).await.unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["code"], Value::Null);
        assert_eq!(v["signal"], json!(9));
        assert_eq!(v["status"], json!("failed"));
    }

    #[tokio::test]
    async fn find_filtered_prunes_ignored_and_hidden() {
        let (_dir, tools) = tools();
        std::fs::create_dir_all(tools.root().join("target")).unwrap();
        std::fs::create_dir_all(tools.root().join(".hidden")).unwrap();
        std::fs::create_dir_all(tools.root().join("src")).unwrap();
        std::fs::write(tools.root().join("target/built.rs"), "needle\n").unwrap();
        std::fs::write(tools.root().join(".hidden/dot.rs"), "needle\n").unwrap();
        std::fs::write(tools.root().join("src/main.rs"), "needle\n").unwrap();
        std::fs::write(tools.root().join(".gitignore"), "target/\n").unwrap();

        let names = |v: &Value| -> Vec<String> {
            v["matches"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m.as_str().map(str::to_owned))
                .collect()
        };

        // Filtered (the default): target/ is gitignored, .hidden/ is hidden.
        let v = tools.find("**/*.rs", None, true).await.unwrap();
        assert_eq!(names(&v), vec!["src/main.rs".to_string()]);

        // Unfiltered: every file is visited.
        let v = tools.find("**/*.rs", None, false).await.unwrap();
        let got = names(&v);
        assert!(got.contains(&"target/built.rs".to_string()), "got: {got:?}");
        assert!(got.contains(&".hidden/dot.rs".to_string()), "got: {got:?}");
        assert!(got.contains(&"src/main.rs".to_string()), "got: {got:?}");

        // Grep honours `filtered` too (default true via parse_grep_args).
        let v = tools.grep(json!("needle"), None).await.unwrap();
        let files: Vec<&str> = v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["file"].as_str())
            .collect();
        assert_eq!(files, vec!["src/main.rs"]);

        let v = tools
            .grep(json!({ "regex": "needle", "filtered": false }), None)
            .await
            .unwrap();
        let files: std::collections::HashSet<&str> = v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["file"].as_str())
            .collect();
        assert!(files.contains("target/built.rs"), "files: {files:?}");
        assert!(files.contains(".hidden/dot.rs"), "files: {files:?}");
        assert!(files.contains("src/main.rs"), "files: {files:?}");
    }

    #[test]
    fn workspace_files_lists_only_filtered_workspace_regular_files() {
        let (_dir, tools) = tools();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tools.root().join("target")).unwrap();
        std::fs::create_dir_all(tools.root().join(".hidden")).unwrap();
        std::fs::create_dir_all(tools.root().join("src")).unwrap();
        std::fs::write(tools.root().join("target/built.rs"), "").unwrap();
        std::fs::write(tools.root().join(".hidden/dot.rs"), "").unwrap();
        std::fs::write(tools.root().join("src/main.rs"), "").unwrap();
        std::fs::write(tools.root().join(".gitignore"), "target/\n").unwrap();
        std::fs::write(outside.path().join("secret.rs"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), tools.root().join("link")).unwrap();

        let snapshot = crate::workspace_files(tools.root()).unwrap();

        assert_eq!(snapshot.paths, vec!["src/main.rs".to_string()]);
        assert!(!snapshot.truncated);
    }

    #[test]
    fn workspace_files_cap_keeps_a_sorted_prefix_across_parallel_walks() {
        let (_dir, tools) = tools();
        let root = tools.root();
        let mut all = Vec::new();
        for dir in 0..10 {
            let path = root.join(format!("dir{dir:02}"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..30 {
                let rel = format!("dir{dir:02}/file{file:02}.rs");
                std::fs::write(root.join(&rel), "").unwrap();
                all.push(rel);
            }
        }
        all.sort();
        let expected: Vec<String> = all.into_iter().take(25).collect();

        for _ in 0..4 {
            let snapshot =
                crate::tools::fs::workspace_files_with_limits(root, 25, MAX_WORKSPACE_VISITED)
                    .unwrap();
            assert_eq!(snapshot.paths, expected);
            assert!(snapshot.truncated);
        }
    }

    #[test]
    fn workspace_files_visit_cap_falls_back_to_a_stable_ordered_walk() {
        let (_dir, tools) = tools();
        let root = tools.root();
        for dir in 0..20 {
            let path = root.join(format!("dir{dir:02}"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..20 {
                std::fs::write(path.join(format!("file{file:02}.rs")), "").unwrap();
            }
        }

        let first = crate::tools::fs::workspace_files_with_limits(root, 50, 100).unwrap();
        assert_eq!(first.paths.len(), 50);
        assert!(first.truncated);
        assert!(first.paths.windows(2).all(|pair| pair[0] < pair[1]));
        for _ in 0..4 {
            let snapshot = crate::tools::fs::workspace_files_with_limits(root, 50, 100).unwrap();
            assert_eq!(snapshot.paths, first.paths);
            assert!(snapshot.truncated);
        }
    }

    /// A grant hook that records every requested candidate and answers with
    /// a write grant for `answer`.
    fn recording_hook(
        answer: Option<PathBuf>,
        asked: Arc<Mutex<Vec<PathBuf>>>,
    ) -> crate::ApproveDirFn {
        Arc::new(move |approval: crate::DirApproval| {
            let answer = answer.clone();
            let asked = asked.clone();
            Box::pin(async move {
                asked.lock().unwrap().push(approval.dir);
                answer.map(|dir| crate::GrantedDir {
                    dir,
                    access: lofi_types::Access::Write,
                })
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Option<crate::GrantedDir>> + Send + Sync>,
                >
        })
    }

    #[tokio::test]
    async fn read_grant_reads_without_prompt_and_widens_through_the_hook() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("b.txt"), "hello").unwrap();
        let outside_root = outside.path().canonicalize().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools
            .with_grants(vec![crate::GrantedDir {
                dir: outside_root.clone(),
                access: lofi_types::Access::Read,
            }])
            .with_approve_dir(Some(recording_hook(None, asked.clone())));

        // A read under the grant resolves without the hook.
        let path = outside.path().join("b.txt").to_string_lossy().into_owned();
        let v = tools.read(&path, None, None).await.unwrap();
        assert_eq!(v["content"], json!("hello"));
        assert!(asked.lock().unwrap().is_empty());

        // A write under the read-only grant asks for write access and is
        // refused.
        let err = tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("user refused write access"),
            "got: {err}"
        );
        assert_eq!(*asked.lock().unwrap(), vec![outside_root]);
    }

    /// The clock closes a prompt the user never answers: it does not outlive
    /// the call it was raised for, and the refusal reads as the call's deadline
    /// rather than a user who walked away.
    #[tokio::test]
    async fn a_prompt_the_wall_closes_is_refused_with_the_deadline() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let target = outside.path().join("x.txt");
        let open: crate::ApproveDirFn = Arc::new(|_approval| {
            Box::pin(std::future::pending())
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Option<crate::GrantedDir>> + Send + Sync>,
                >
        });
        let tools = tools
            .with_clock(clock(Duration::from_millis(20)))
            .with_approve_dir(Some(open));

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            tools.write(json!({ "path": target.to_string_lossy(), "text": "x" })),
        )
        .await
        .unwrap_or_else(|_| panic!("a prompt does not outlive the call"))
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("the call's deadline passed before approval"),
            "got: {err}"
        );
        assert!(!target.exists(), "a stopped call writes nothing");
    }

    /// An answer landing at the wall is refused rather than acted on: the
    /// exec reports the stop, so a write it never mentions must not happen.
    #[tokio::test]
    async fn an_answer_after_the_wall_writes_nothing() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let granted = outside.path().canonicalize().unwrap();
        let target = outside.path().join("x.txt");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools
            .with_clock(clock(Duration::ZERO))
            .with_approve_dir(Some(recording_hook(Some(granted), asked)));

        let err = tools
            .write(json!({ "path": target.to_string_lossy(), "text": "x" }))
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("the call's deadline passed before approval"),
            "got: {err}"
        );
        assert!(!target.exists(), "a stopped call writes nothing");
    }

    #[tokio::test]
    async fn write_grant_allows_mutations_without_the_hook() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let outside_root = outside.path().canonicalize().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools
            .with_grants(vec![crate::GrantedDir {
                dir: outside_root.clone(),
                access: lofi_types::Access::Write,
            }])
            .with_approve_dir(Some(recording_hook(None, asked.clone())));

        let path = outside
            .path()
            .join("new.txt")
            .to_string_lossy()
            .into_owned();
        let v = tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(true));
        assert!(asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_only_grant_without_hook_rejects_writes() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let outside_root = outside.path().canonicalize().unwrap();
        // No hook: the read-only grant alone must reject the write.
        let tools = tools.with_grants(vec![crate::GrantedDir {
            dir: outside_root.clone(),
            access: lofi_types::Access::Read,
        }]);

        let path = outside
            .path()
            .join("new.txt")
            .to_string_lossy()
            .into_owned();
        let err = tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("path outside allowed roots"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn outside_read_asks_and_grants_the_holding_directory() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        std::fs::create_dir(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("sub/b.txt"), "hello").unwrap();
        let outside_root = outside.path().canonicalize().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(
            Some(outside_root.clone()),
            asked.clone(),
        )));

        let path = outside
            .path()
            .join("sub/b.txt")
            .to_string_lossy()
            .into_owned();
        let v = tools.read(&path, None, None).await.unwrap();
        assert_eq!(v["content"], json!("hello"));

        // The candidate is the directory that holds the file, not the whole
        // outside tree.
        assert_eq!(*asked.lock().unwrap(), vec![outside_root.join("sub")]);

        // Results are shown against the granted root, the same way workspace
        // results are shown against the workspace root.
        let dir = outside.path().join("sub").to_string_lossy().into_owned();
        let v = tools.ls(&dir).await.unwrap();
        assert_eq!(v["entries"], json!(["sub/b.txt"]));
    }

    #[tokio::test]
    async fn outside_write_grants_the_holding_directory() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let outside_root = outside.path().canonicalize().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(
            Some(outside_root.clone()),
            asked.clone(),
        )));

        let path = outside
            .path()
            .join("new.txt")
            .to_string_lossy()
            .into_owned();
        let v = tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap();
        assert_eq!(v["ok"], json!(true));
        assert_eq!(
            std::fs::read_to_string(outside.path().join("new.txt")).unwrap(),
            "x"
        );
        assert_eq!(*asked.lock().unwrap(), vec![outside_root]);
    }

    #[tokio::test]
    async fn outside_new_directory_is_granted_at_the_request() {
        // A candidate that does not exist yet is granted as named, so a new
        // top-level directory never turns into a grant for its parent.
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let candidate = outside.path().canonicalize().unwrap().join("new/deep");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools =
            tools.with_approve_dir(Some(recording_hook(Some(candidate.clone()), asked.clone())));

        let path = outside
            .path()
            .join("new/deep/file.txt")
            .to_string_lossy()
            .into_owned();
        tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(outside.path().join("new/deep/file.txt")).unwrap(),
            "x"
        );
        assert_eq!(*asked.lock().unwrap(), vec![candidate]);
    }

    #[test]
    fn a_request_below_a_project_root_offers_the_root() {
        // The grant unit is the checkout, not the requested directory: a grant
        // for one directory leaves every sibling asking again.
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let src = repo.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(repo.join(".jj"), "").unwrap();

        let candidate = fs::grant_candidate_in(src.canonicalize().unwrap(), None);
        assert_eq!(candidate.dir, repo.canonicalize().unwrap());
        assert_eq!(candidate.narrow, Some(src.canonicalize().unwrap()));
        assert_eq!(candidate.marker, Some(".jj"));
    }

    #[test]
    fn a_request_the_home_bound_rejects_is_granted_as_named() {
        // A stray marker in the home directory must not become a home-wide
        // grant, so the request keeps its own directory as the unit.
        let home = tempdir().unwrap();
        let dev = home.path().join("dev");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(home.path().join("flake.nix"), "").unwrap();

        let home = home.path().canonicalize().unwrap();
        let candidate = fs::grant_candidate_in(dev.canonicalize().unwrap(), Some(&home));
        assert_eq!(candidate.dir, dev.canonicalize().unwrap());
        assert_eq!(candidate.narrow, None);
        assert_eq!(candidate.marker, None);
    }

    #[test]
    fn a_symlinked_home_still_bounds_the_walk() {
        // The request is canonical, so the bound has to be: a home reached
        // through a symlink does not contain its own physical path, and the
        // walk would otherwise offer the home directory itself.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let dev = home.join("dev");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(home.join(".git"), "").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();

        let candidate = fs::grant_candidate_in(dev.canonicalize().unwrap(), Some(&link));
        assert_eq!(candidate.dir, dev.canonicalize().unwrap());
        assert_eq!(candidate.narrow, None);
        assert_eq!(candidate.marker, None);
    }

    #[tokio::test]
    async fn an_outside_read_asks_for_the_project_root() {
        let (_dir, tools) = tools();
        let outside = tempdir().unwrap();
        let repo = outside.path().canonicalize().unwrap().join("repo");
        let src = repo.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(repo.join(".jj"), "").unwrap();
        std::fs::write(src.join("f.txt"), "hello").unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(Some(repo.clone()), asked.clone())));

        let path = src.join("f.txt").to_string_lossy().into_owned();
        let out = tools.read(&path, None, None).await.unwrap();
        assert_eq!(out["content"], json!("hello"));
        assert_eq!(*asked.lock().unwrap(), vec![repo]);
    }

    #[tokio::test]
    async fn outside_refusal_keeps_the_path_rejected() {
        let (_dir, tools) = tools();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(None, asked.clone())));

        let err = tools.read("/etc/passwd", None, None).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("path outside allowed roots"), "got: {msg}");
        assert!(msg.contains("user refused"), "got: {msg}");
        // The grant names the directory the retry resolves into, and `/etc`
        // is a symlink on macOS.
        let expected = PathBuf::from("/etc").canonicalize().unwrap();
        assert_eq!(*asked.lock().unwrap(), vec![expected]);
    }

    #[tokio::test]
    async fn filesystem_root_is_never_an_approval_candidate() {
        let (_dir, tools) = tools();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(
            Some(PathBuf::from("/")),
            asked.clone(),
        )));

        let err = tools.ls("/").await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("path outside allowed roots"), "got: {msg}");
        assert!(!msg.contains("user refused"), "got: {msg}");
        assert!(asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn write_under_the_tmp_root_needs_no_prompt() {
        let ws = tempdir().unwrap();
        let tmp = tempdir().unwrap();
        let tools = tools_in(ws.path().to_path_buf(), tmp.path().to_path_buf());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(
            Some(tmp.path().to_path_buf()),
            asked.clone(),
        )));

        let path = tools
            .tmp_dir()
            .join("out.txt")
            .to_string_lossy()
            .into_owned();
        tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(tools.tmp_dir().join("out.txt")).unwrap(),
            "x"
        );
        assert!(asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn write_under_a_skill_dir_is_read_only_without_a_prompt() {
        // Reading a skill script is built in; writing one is not, and no
        // grant names the directory, so there is nothing to widen.
        let ws = tempdir().unwrap();
        let tmp = tempdir().unwrap();
        let skills = tempdir().unwrap();
        let session = crate::ToolSession::new(
            ws.path().to_path_buf(),
            tmp.path().to_path_buf(),
            BashEnv::default(),
            yolo_policy(),
        )
        .with_skills_dir(Some(skills.path().to_path_buf()));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = BuiltinTools::from_session(Arc::new(session)).with_approve_dir(Some(
            recording_hook(Some(skills.path().to_path_buf()), asked.clone()),
        ));

        let path = skills.path().join("out.txt").to_string_lossy().into_owned();
        let err = tools
            .write(json!({ "path": path, "text": "x" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("path is read-only"), "got: {err}");
        assert!(!skills.path().join("out.txt").exists());
        assert!(asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn write_creates_the_memory_directory_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let ws = tempdir().unwrap();
        let holder = tempdir().unwrap();
        let tmp = tempdir().unwrap();
        // The state tree is empty: the path is known, nothing is created.
        let memory = holder.path().join("states").join("proj").join("memory.md");
        let tools = tools_in(ws.path().to_path_buf(), tmp.path().to_path_buf())
            .with_memory(Some(host_file(&memory)));
        assert!(!memory.parent().unwrap().exists());

        let path = memory.to_string_lossy().into_owned();
        tools
            .write(json!({ "path": path, "text": "state" }))
            .await
            .unwrap();

        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(memory.parent().unwrap()), 0o700);
        assert_eq!(mode(&memory), 0o600);
        assert_eq!(std::fs::read_to_string(&memory).unwrap(), "state");
    }

    #[tokio::test]
    async fn write_accepts_the_memory_file_but_not_its_neighbors() {
        let ws = tempdir().unwrap();
        let holder = tempdir().unwrap();
        let tmp = tempdir().unwrap();
        let tools = tools_in(ws.path().to_path_buf(), tmp.path().to_path_buf());
        let memory = holder.path().join("memory.md");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools
            .with_memory(Some(host_file(&memory)))
            .with_approve_dir(Some(recording_hook(None, asked.clone())));

        // The memory file itself is writable without a prompt.
        let path = memory.to_string_lossy().into_owned();
        tools
            .write(json!({ "path": path, "text": "state" }))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&memory).unwrap(), "state");

        // A neighbor in the same directory is not part of the root: the
        // approval hook is offered, and a refusal keeps it rejected.
        let neighbor = holder
            .path()
            .join("state.json")
            .to_string_lossy()
            .into_owned();
        let err = tools
            .write(json!({ "path": neighbor, "text": "x" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("user refused"), "got: {err}");
        assert!(!holder.path().join("state.json").exists());
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_request_approves_the_resolved_directory() {
        use std::os::unix::fs::symlink;
        let (_dir, tools) = tools();
        let target = tempdir().unwrap();
        std::fs::write(target.path().join("x.txt"), "payload").unwrap();
        let holder = tempdir().unwrap();
        symlink(target.path().join("x.txt"), holder.path().join("link")).unwrap();
        let target_root = target.path().canonicalize().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(
            Some(target_root.clone()),
            asked.clone(),
        )));

        let path = holder.path().join("link").to_string_lossy().into_owned();
        let v = tools.read(&path, None, None).await.unwrap();
        assert_eq!(v["content"], json!("payload"));
        // The candidate is the directory the symlink resolves into, so the
        // retry after approval succeeds instead of failing again.
        assert_eq!(*asked.lock().unwrap(), vec![target_root]);
    }

    #[tokio::test]
    async fn relative_escape_never_asks() {
        let (_dir, tools) = tools();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tools = tools.with_approve_dir(Some(recording_hook(
            Some(PathBuf::from("/")),
            asked.clone(),
        )));

        let err = tools.read("../escape", None, None).await.unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace root"),
            "got: {err}"
        );
        assert!(asked.lock().unwrap().is_empty());
    }
}
