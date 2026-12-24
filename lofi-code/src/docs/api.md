# lofi API reference

The agent's single tool is `exec`. Inside `exec`, call async methods on the global `lofi` object with `await`. See `Exec environment` and `Paths and permissions` below for runtime rules, limits, and filesystem grants.

## Exec environment

Execute JavaScript inside an isolated async sandbox via `exec({ code, description, strings?, timeoutMs? })`.

- `code` runs as `(async () => { ... })()`, so top-level `await` and `return` work directly.
- `description` (required) labels the call in the UI and transcript; values over 200 characters are capped with ` [...truncated]`.
- `strings` (optional object) populates the frozen global `lofi_strings`, avoiding string-escaping issues for large literal payloads.
- `print(...)` appends to the `logs` buffer (1 MiB cap) for scratch/progress output; `return` the final decision-relevant value.
- Tool results are objects with a string-coercion guard: `String(res)`, template interpolation (`${res}`), and `+` throw. Read fields directly or use `JSON.stringify(res)`.
- Await every foreground `lofi` call. The sandbox drains unawaited promises before exit; rejections or `ok: false` results populate `errors` and fail the `exec`. Use `lofi.jobSpawn` or `lofi.subagentSpawn` for background work.

**Result envelope:** `{ ok, status, value?, logs?, errors?, subagents?, truncated? }`.
- `status` is `"completed"`, `"failed"` (guest threw, or a drained pending call rejected / returned `ok: false`), `"timed_out"` (enclosing `exec` `timeoutMs` or CPU budget expired), or `"cancelled"` (the run was cancelled).
- Failed results keep `errors` and `subagents` spend; `logs` are returned unless the guest threw (an uncaught throw returns only the error message).
- `subagents` is included whenever the `exec` started any subagent (same shape as `lofi.subagentUsage`).
- `truncated` is set when the serialized `exec` result is clipped at the 200 KiB cap.

**Sandbox limits:** 8 MiB JS heap, 1 MiB stack, 120s CPU budget, 4096 tool calls per `exec`, 1 MiB `print` buffer, 200 KiB serialized result cap, `Error.stackTraceLimit = 0`. JS-to-JSON conversion caps nesting at depth 64 and 10,000 nodes, and serializes `Date` values as RFC 3339 strings.

```ts
const files = await lofi.ls("src");
const a = await lofi.read("src/a.ts");
return { files: files.entries, len: a.content.length };
```

## Paths and permissions

File tools resolve relative paths against the workspace root and reject relative paths that escape it. Tilde (`~`) is never expanded.

- **Registered roots (no prompt):**
  - `lofi.tmpDir` — read and write.
  - Workspace memory file (`lofi.memory().path`) — read and write.
  - Global `skills_dir` (`<config_dir>/skills/`) and workspace skills (`<root>/.lofi/skills/`) — read-only.
  - Symlinked skill directories and files — read-only without a grant prompt.
- **Outside-root grants:** an absolute path outside every allowed root prompts the user to grant the enclosing project root (nearest ancestor with a VCS marker such as `.git`/`.jj`, or a build manifest such as `Cargo.toml`/`package.json`) or the requested directory alone. Paths above the home directory are never offered as a root. Grants start read-only (or read/write), cover the root and its subdirectories, and persist across sessions. Writing under a read-only grant prompts to widen it. Use an absolute path to reach a granted directory.
- **Symlink safety:** mutating tools (`lofi.write`, `lofi.edit`, `lofi.patch`) reject writing through a leaf symlink.

## Work handles

Jobs, subagents, and timers share one handle space per session, so each handle names exactly one item. Handles seed from the microsecond clock plus random low bits, sort by start time, and format as ~13-character unpadded base-36 strings (e.g. `2k3f9xwq1m4dq`). Pass them back verbatim as strings. Resumed sessions keep handles listed in their transcript.

## lofi.read(path, opts?)

Read a file as UTF-8 with optional line range, or attach an image.

**Parameters:**
- `path` (string, required) — workspace-relative path or absolute path under a registered/granted read root. No `~` expansion. 32 MiB file size cap.
- `opts` (object, optional) — `{ offset?, limit? }`. `offset` is a 1-indexed starting line (default `1`; `0` clamps to `1`; an `offset` past EOF throws). `limit` selects at most that many source lines (`0` returns `""`; omit to read to EOF before truncation).

**Returns (text):** `{ ok, content, start_line, total_lines, truncated, next_offset }`.
Text is decoded with lossy UTF-8 (invalid bytes become U+FFFD) and head-truncated to `[truncate] max_lines` / `max_bytes` (defaults: 2000 lines, 50 KiB). `start_line` is the 1-indexed first returned line, `total_lines` is the file's total line count, and `truncated` is `true` when more lines remain.

`next_offset` is the paging cursor (`null` when EOF is reached). The cursor always advances; a single line larger than `max_bytes` is skipped. Page a whole file with:

```ts
let offset = 1;
while (true) {
    const page = await lofi.read(path, { offset });
    // ... use page.content ...
    if (page.next_offset === null) break;
    offset = page.next_offset;
}
```

**Returns (image):** for `.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`, `.bmp`, returns `{ ok, type: "image", media_type, bytes }` (ignores `offset`/`limit`; images may be resized or re-encoded to fit model limits). Returning that object from `exec` attaches the image as vision input (`return await lofi.read(path)`). At most 32 pending images are allowed per `exec`; internal `image_token` markers are stripped on `exec` return.

## lofi.ls(dir?)

List entries under a directory.

**Parameters:**
- `dir` (string, optional) — workspace-relative directory or absolute directory under a registered/granted read root. Empty or `.` means the workspace root.

**Returns:** `{ ok, entries }` — sorted array of relative paths. Complete or nothing: throws if the directory has more than 50,000 entries (narrow `dir`).

## lofi.find(glob, dir?, filtered?)

Recursive glob match.

**Parameters:**
- `glob` (string, required) — glob pattern.
- `dir` (string, optional) — workspace-relative directory or absolute directory under a registered/granted read root (default: workspace root).
- `filtered` (boolean, optional, default `true`) — prunes `.gitignore`/`.ignore` and hidden (dot) files like `rg`/`fd`. Pass `false` to traverse everything.

**Returns:** `{ ok, matches }` — sorted array of relative paths. Throws if it exceeds 50,000 matches or 65,536 traversed entries (narrow `glob` or `dir`).

## lofi.grep(pattern, path?)

Search file contents with a regex.

**Parameters:**
- `pattern` (string or object, required) — regex string, or `{ regex, ic?, ctx?, filtered? }` (`ic`: case-insensitive, `ctx`: context lines around each match, `filtered`: prune ignored/hidden files, default `true`).
- `path` (string, optional) — workspace-relative file/directory or absolute path under a registered/granted read root (default: workspace root).

**Returns:** `{ ok, matches, skipped }`. `matches` is an array of `{ file, line, content, matched }` (`matched` is `false` for context lines). `skipped: { oversize, unreadable }` counts files skipped for exceeding 8 MiB or being unreadable. Throws if it exceeds 65,536 walked entries (files + dirs), reaches 10,000 matching/context rows (must stay `< 10,000`), or exceeds 8 MiB total output (narrow `path` or `regex`).

## lofi.write({ path, text })

Write a file, creating parent directories as needed.

**Parameters:**
- `path` (string, required) — workspace-relative path or absolute path under a writable root (`lofi.tmpDir`, workspace memory file, or a write grant; outside-root paths prompt for a write grant). No `~` expansion. Rejects leaf symlinks.
- `text` (string, required) — content to write.

**Returns:** `{ ok, content }` — `content` echoes the text written.

## lofi.edit({ path, old, new })

Replace a single occurrence of text in a file.

**Parameters:**
- `path` (string, required) — workspace-relative path or absolute path under a writable root or write grant (same rules as `lofi.write`, including outside-root grant prompts and leaf symlink rejection). Enforces an 8 MiB file cap.
- `old` (string, required) — exact text to find.
- `new` (string, required) — replacement text.

**Returns:** `{ ok, old, new }` — echoes the replaced and replacement text. Throws if `old` is absent or appears more than once.

## lofi.patch({ path, patch })

Edit a file with a unified-diff patch (best for several discontiguous changes).

**Parameters:**
- `path` (string, required) — workspace-relative path or absolute path under a writable root or write grant (same rules as `lofi.write`, including outside-root grant prompts and leaf symlink rejection). Enforces an 8 MiB file cap.
- `patch` (string, required) — unified-diff body (`--- a/`/`+++ b/` headers are optional; bare `@@` hunk blocks work). Prefix context lines with space, removals with `-`, additions with `+`. Hunks apply in order; a modest context window tolerates line-number drift.

**Returns:** `{ ok, path, hunks }` — number of hunks applied. Throws if the patch is malformed, a hunk's context is missing, or hunks are out of order.

## lofi.bash({ cmd, timeoutMs?, steer? })

Run a shell command with `sh -c`, cwd pinned to the workspace root. Stdout and stderr are merged.

**Parameters:**
- `cmd` (string, required) — shell command.
- `timeoutMs` (number, optional, default `120000`) — timeout in milliseconds, clamped to the enclosing `exec`'s remaining `timeoutMs`. Passing `0` (or starting with no `exec` time left) reports an immediate timeout without running.
- `steer` (boolean, optional, default `true`) — pass `false` to disable steering refusals (policy rules and backgrounding refusals still apply).

**Returns:** `{ ok, output, code, command, directory, signal, duration_ms, status }`.
- `code` is the exit code (`null` on signal, timeout, cancel, or block); `signal` is the Unix signal number (`null` unless signal-killed); `duration_ms` is wall time.
- `status` is `"completed"`, `"failed"` (non-zero exit or signal death), `"timed_out"`, `"cancelled"`, or `"blocked"` (`ok: false`, no exit code, `output` names the rule or missing approval).
- A cut-short command keeps the output reached and appends `\n<timeout>` or `\n<cancelled>` (or reports `<timeout>` / `<cancelled>` alone if nothing was printed).
- Each pipe stream (stdout, stderr) is capped at 8 MiB during capture. Merged output is tail-truncated to `[truncate] max_lines` / `max_bytes` (defaults: 2000 lines, 50 KiB); when truncated, full output is saved under `lofi.tmpDir` and the notice prints its path for `lofi.read`.
- Child env is stripped to a minimal baseline; user-approved env vars are passed through and their values are replaced with `[redacted]` in output.

**Steering (bash and jobSpawn):**
- Configured `[[steer]]` rules in `policy.toml` and the rules lofi ships form one ordered list: the configured table first, then the shipped rules, and the first match decides. A rule is known by its `match`, or by its `mode` when it has no `match`. The shipped rules are `sleep` (`mode = "whole"`), `claude` and `codex` (`prefix`), `head`, `tail`, `grep`, and `sed -n` (`pipe`), and a `redirect` rule that refuses a job writing to a file nothing else reads. `whole` matches a line that is one invocation of `match`, `pipe` matches a pipeline whose last stage starts with `match`, and `redirect` takes no `match`; these three modes work in `[[steer]]` rules only. An entry with the `match` of a shipped rule replaces it, and `enabled = false` on an entry with that `match` turns it off. A rule names the calls it refuses in `tools` (`["bash"]`, `["jobSpawn"]`, or both when the list is absent). `deny` rules always win over steering.
- Built-in leading-command steering refuses the `claude` and `codex` CLIs for both tools (suggests `lofi.subagent`), and a standalone `sleep` for `lofi.bash` alone (suggests `lofi.sleep`, `notifyAt`, or `notifyEvery`); a job may sleep. Leading `NAME=value` words and argv wrappers (`env`, `sudo`, `nice`, ...) are unwrapped, but not shell wrappers (`sh -c '...'`).
- A pipeline that ends in `head`, `tail`, `grep`, or `sed -n` is refused: the result would carry the filter's status instead of the command's, and `output` is already capped. Run the command unpiped and filter `output` in the script, or pass `steer: false`.
- Unconditional backgrounding refusal (no opt-out): bare `&`, `nohup`, `setsid`, and `disown` are always refused. `steer: false` drops the `jobSpawn` suggestion but keeps the refusal.
- `steer: false` disables steering only; configured policy rules still apply. `jobSpawn` takes the same steering and drops the `jobSpawn` suggestion from a deny reason, since the caller already asked for a job.

## lofi.jobSpawn({ cmd, steer?, tty?, cols?, rows?, idleMs?, timeoutMs?, notify?, notifyIntervalMs? })

Start a background shell command without blocking the current turn. Runs `sh -c` from the workspace root in its own process group with the same shell policy, steering, stripped env, and output redaction as `lofi.bash`. Returns immediately.

Use the default completion notification instead of polling to wait for a background job to finish: the notice arrives as a new user message once your turn ends, so end the turn rather than sleep or poll. Inspect state and output with `jobStatus` and `jobRead`.

**Parameters:**
- `cmd` (string, required) — shell command.
- `tty` (boolean, optional, default `false`) — run on a pseudo-terminal instead of pipes, with its own session, controlling terminal (`Ctrl+C` delivers SIGINT, `/dev/tty` works), and `TERM=xterm-256color`. Drive with `jobType` and `jobKeyPress`.
- `cols`, `rows` (number, optional, defaults `120`, `40`) — PTY dimensions, clamped to `1–1000` (`tty: true` only).
- `idleMs` (number, optional) — output-idle threshold (floor `500` ms; defaults to `15000` for tty jobs, disabled for non-tty). Marks the job `idle` and queues one idle notice after output stops changing for `idleMs`.
- `timeoutMs` (number, optional, no default; `0` is rejected) — kill deadline in ms. Outlives the spawning `exec` (`exec({ timeoutMs })` does not kill it). On timeout, kills the process group and ends as `"timed_out"`.
- `steer` (boolean, optional, default `true`) — pass `false` to disable steering refusals for this job (backgrounding refusals still apply).
- `notify` (boolean, optional, default `true`) — master switch for terminal, idle, and periodic notices (`false` silences all).
- `notifyIntervalMs` (number, optional, floor `5000`) — enables periodic progress pings and implies `notify: true`.

A job that redirects its output to a file is refused. Read the output with `jobRead` instead. Pass `steer: false` to write the file anyway. This rule covers jobs only, and a job that sleeps is not steered.

**Limits:** subagents can run at most 16 concurrent jobs. Sessions retain at most 64 terminal jobs; exceeding 64 evicts the oldest terminal entry and deletes its log file.

**Returns:** `{ ok, id, state, command, directory, pid, timeoutMs, logPath, tty, cols, rows, idleMs }`.
`state` starts `"running"`. `logPath` is the merged stdout/stderr log under `lofi.tmpDir` (readable via `jobRead` or `lofi.read`; grows unbounded until eviction or session end). A policy refusal returns `{ ok: false, status: "blocked", ... }` naming the rule or missing approval.

## lofi.jobStatus({ id })

Current state, timestamps, exit status, and limits for a job.

**Returns:** `{ ok, id, state, command, directory, pid, exitCode, signal, durationMs, timeoutMs, logPath, notify, notifyIntervalMs, notifyChanged, tty, cols, rows, idle, idleMs, idleForMs }`.
`state` is `"running"`, `"completed"`, `"failed"`, `"cancelled"`, or `"timed_out"`. `idle` is `true` once output has been unchanged for `idleMs`; `idleForMs` is elapsed idle time. Unknown ids return `{ ok: false, error }`.

## lofi.jobList()

List every job this session spawned, newest first. Session-scoped.

**Returns:** `{ ok, jobs }` where each entry has the `jobStatus` shape (empty array if none).

## lofi.jobRead({ id, cursor?, limit? })

Incremental read of a job's merged stdout/stderr log.

**Parameters:**
- `id` (string, required) — job id from `jobSpawn`.
- `cursor` (number, optional, default `0`) — byte offset to resume from.
- `limit` (number, optional, default and max `65536`) — max bytes to return.

**Returns:** `{ ok, id, state, cursor, totalBytes, output, done }`.
`cursor` is the next byte offset to pass; `output` is redacted; `done` is `true` once terminal.

## lofi.jobScreen({ id })

Read the current visible screen of a tty job after terminal control sequences are applied.

**Parameters:**
- `id` (string, required) — tty job id from `jobSpawn`.

**Returns:** `{ ok, id, cols, rows, lines }`. `lines` holds one redacted string per row with trailing blanks stripped. Plain (non-tty) jobs return `{ ok: false, id, error }`.

## lofi.jobKill({ id, reason? })

Cancel a job: SIGKILL its entire process group and mark it `"cancelled"`. Idempotent on terminal jobs.

**Parameters:**
- `id` (string, required) — job id.
- `reason` (string, optional, default `"killed by agent"`) — recorded cancellation reason.

**Returns:** `{ ok, id, state, command, directory, pid, exitCode, signal, durationMs, timeoutMs, logPath, notify, notifyIntervalMs, notifyChanged, tty, cols, rows, idle, idleMs, idleForMs, killed, reason }`.
`killed` is `true` when this call terminated a running job and `false` when the job was already terminal.

## lofi.jobNotify({ id, enabled?, intervalMs?, changed?, idleMs? })

Configure notifications for a job (one-line notices injected at round boundaries and surfaced in the UI).

**Parameters:**
- `id` (string, required) — job id.
- `enabled` (boolean, optional, default `true`) — master switch; `false` silences all notices including terminal.
- `intervalMs` (number, optional, floor `5000`) — periodic progress interval (defaults to `30000` when omitted and unset).
- `changed` (boolean, optional, default `true`) — emit periodic ticks only if the log grew; terminal notice always fires when `enabled`.
- `idleMs` (number, optional, floor `500`) — output-idle threshold.

**Returns:** `{ ok, id, notify, intervalMs, changed, idleMs }`.

## lofi.jobType({ id, text })

Write literal bytes to a tty job's PTY input. Include a trailing newline or follow with `jobKeyPress({ id, key: "Enter" })`.

**Parameters:**
- `id` (string, required) — tty job id.
- `text` (string, required) — bytes to write (max 64 KiB per call).

**Returns:** `{ ok, id, sent }`. An unknown valid-format `id` returns `{ ok: false, error }`. Throws a JS exception if the job is not a tty job, is not running, `text` exceeds 64 KiB, or the PTY input buffer is full.

## lofi.jobKeyPress({ id, key })

Send one named key to a tty job.

**Parameters:**
- `id` (string, required) — tty job id.
- `key` (string, required) — one of `Enter`, `Return`, `Tab`, `Escape` (alias `Esc`), `Backspace`, `Delete`, `Insert`, `Up`, `Down`, `Left`, `Right`, `Home`, `End`, `PageUp`, `PageDown`, `Space`, `Ctrl+C`, `Ctrl+D`, `Ctrl+Z`, `Ctrl+U`, `Ctrl+L`, `Ctrl+A`, `Ctrl+E`, or `F1`–`F12`.

**Returns:** `{ ok, id, key }`. An unknown valid-format `id` returns `{ ok: false, error }`. Throws a JS exception if the job is not a tty job, is not running, `key` is unknown, or the PTY input buffer is full.

## lofi.sleep(seconds, options?)

Wait inside `exec` for `seconds` seconds (fractions allowed). The wait observes run cancellation and the enclosing `exec` deadline. For pauses over `86400` s (1 day), use `notifyAt` and end the turn. End the turn to receive a background job's completion notice.

If the run that called `lofi.sleep` still has a background job or a subagent running, the call throws a `Steering:` refusal and does not wait. The refusal shows the job ids and subagent ids, for example `job 3, subagent a1b2`. End the turn to get the completion notice. For a job with `notify: false`, call `lofi.jobRead` to read its log. A run steers on the jobs and subagents that it started, so a child subagent can sleep while the jobs of its parent run. `[[steer]]` rules apply to `bash` and `jobSpawn`.

**Parameters:**
- `seconds` (number, required) — non-negative wait duration up to `86400`; `0` resolves at once and never steers.
- `options` (object, optional) — `{ steer: boolean }`, default `{ steer: true }`. `steer: false` waits even when live work exists. Any other key, or a `steer` that is not a boolean, is an error.

**Returns:** `{ ok: true }`. Throws on invalid `seconds`, invalid `options`, a steered wait with live work, run cancellation, or `exec` timeout.

## lofi.notifyAt(at, message?)

Queue a one-shot session-scoped wake-up notice delivered as a notice prompt when `at` passes (even mid-turn; past timestamps fire on the next poll). Persists across restarts; `/new` drops pending timers.

**Parameters:**
- `at` (string, required) — RFC 3339 timestamp with timezone offset, e.g. `2026-01-01T09:00:00Z`, `2026-01-01T09:00:00+00:00`, or colon-free offsets like `+0900`.
- `message` (string, optional, max 500 chars) — delivered as `notifyAt fired: <message>` (or `notifyAt fired`).

**Returns:** `{ ok, id, at, message }`. Subagents are capped at 16 pending timers (returns `{ ok: false, error }` at cap). Throws if `at` is not parseable or `message` is invalid.

## lofi.notifyEvery(every, message?)

Queue a repeating session-scoped wake-up notice. First fire is one `every` from now; late polls emit at most one notice per elapsed window (never a burst). Persists across restarts (may deliver one extra notice after a restart because only set changes are recorded).

**Parameters:**
- `every` (string, required) — duration at least `1s`, with a unit on every segment (`ms`, `s`, `m`, `h`, `d`), e.g. `5m` or `1h30m`.
- `message` (string, optional, max 500 chars) — delivered as `notifyEvery fired: <message>` (or `notifyEvery fired`).

**Returns:** `{ ok, id, every, message }`. Subagents are capped at 16 pending timers (returns `{ ok: false, error }` at cap). Throws if `every` is unparseable or under `1s`, or if `message` is invalid.

## lofi.notifyCancel()

Drop every pending `notifyAt` and `notifyEvery` timer of this caller. Subagents cancel only their own timers.

**Returns:** `{ ok, cancelled }` — count of timers dropped.

## lofi.todoSet({ items })

Set the session task checklist. An item keeps the id it had when its title comes back, so re-sending the same list to change statuses does not renumber anything; a new title gets a new id. Ids are handles in the same shape as job and subagent ids, and they never order the list.

**Parameters:**
- `items` (array, required) — at most 50 entries; each entry is a title string (defaulting to `"pending"`) or `{ title, status?, note? }`. Pass `[]` to clear the checklist. `status` is `"pending"`, `"in_progress"`, `"done"`, `"skipped"`, or `"failed"`. `title` is at most 200 characters; `note` is at most 500 characters.

Status meanings: `pending` is not started, `in_progress` is being worked on, `done` is complete, `skipped` is deliberately not done and settled, and `failed` is attempted and unsuccessful. A `failed` item stays open, so it remains visible and requires a retry, `done`, or `skipped`.

**Returns:** `{ ok, items }` — each item is `{ id, title, status, note? }`. Multiple items may be `"in_progress"` concurrently. Unavailable inside child subagents (`{ ok: false, status: "unavailable", error }`). Changes render live in the TUI above the prompt and hide once every item is done or skipped (`/todo` still lists them all), persist in the session transcript (restored on `--resume` and `/tree` rollback), and survive compaction in the `[Tasks]` summary section.

## lofi.todoUpdate({ id, status?, title?, note? } | { updates })

Update one or more task checklist items atomically by id.

**Parameters:**
- Single form: `{ id, status?, title?, note? }` — `id` is the handle returned by `todoSet`, `todoAdd`, or `todoList`. Pass `note: null` or `""` to clear a note.
- Batch form: `{ updates: [{ id, status?, title?, note? }, ...] }` — validates every id and field before committing any change.

**Returns:** `{ ok, items }`.

## lofi.todoAdd({ title, status?, after?, note? })

Append or insert one task checklist item.

**Parameters:**
- `title` (string, required) — non-empty, at most 200 characters.
- `status` (string, optional, default `"pending"`) — `"pending"`, `"in_progress"`, `"done"`, `"skipped"`, or `"failed"`, with the meanings defined under `lofi.todoSet`.
- `after` (string, optional) — handle of the existing item to insert immediately after; omit to append.
- `note` (string, optional) — at most 500 characters.

**Returns:** `{ ok, id, items }` — `id` is the new item's handle.

## lofi.todoList()

Return the current session task checklist.

**Returns:** `{ ok, items }`.

## lofi.tmpDir

String property: absolute path to the per-session read/write tmp directory used for `lofi.bash`/`lofi.jobSpawn` full-output logs and agent scratch files. Accessible by file tools without a grant prompt.

## lofi.memory()

Read the workspace memory file shared across all sessions in this workspace and injected into compaction handoffs.

**Returns:** `{ path, text }` (no `ok` field; throws if workspace memory is unavailable). `path` is the absolute file path (a read/write registered root); `text` is its content or `""`. Update via `lofi.write`/`edit`/`patch` — prefer rewriting the whole file and keep it under 3000 characters (compaction clips at 3000).

## lofi.recall({ query?, scope?, page?, expand? })

Search or browse the full session transcript (including compacted history) and return rendered text. Calling `lofi.recall()` with no arguments browses the most recent entries.

**Parameters:**
- `query` (string, optional) — regex or multi-word BM25 query (returns up to 50 matches, `MAX_SEARCH_RESULTS = 50`). Omit to browse recent entries (`DEFAULT_RECENT = 25`).
- `scope` (string, optional) — `"lineage"` (default, active branch), `"all"` (whole session), `"latest"` (most recent compaction's summarized range), or `"compaction:N"` (0-based integer compaction index; `"compaction:latest"` is not valid).
- `page` (number, optional) — 1-based page number (`PAGE_SIZE = 5` entries per page, max `MAX_PAGES = 5` pages).
- `expand` (array of number, optional) — entry indices to return with full untruncated content; works with or without `query`.

**Returns:** `{ text, status }`. Returns `{ text, status: "unavailable" }` when there is no active session.

## lofi.result(eventId)

Recover the retained content of a tool result or tool call elided by compaction. Legacy values above the current result limit are bounded on recovery.

**Parameters:**
- `eventId` (string, required) — event id from a cleared stub (`[id]`).

**Returns:** `string` — raw tool output text or tool-call input JSON. Returns a diagnostic string rather than throwing if the id is missing or unavailable.

## lofi.subagent({ prompt, id?, model?, thinking?, system?, timeout_ms?, idle_ms?, output_limit?, token_budget? })

Delegate a task to a foreground subagent in its own context window; only the final result crosses back.

**Parameters:**
- `prompt` (string, required) — task prompt.
- `id` (string, optional) — resume a previous run, continuing its history. Rejects `model`, `thinking`, and `system`; keeps the original model and service tier if still available (else session model). `timeout_ms`, `idle_ms`, `output_limit`, and `token_budget` still apply.
- `model` (string, optional) — qualified query from `lofi.models()` (e.g. `anthropic/claude-haiku-4.5`); on a CLI backend, its configured `model`, one of `models`, or `default`. Keeps the session service tier when non-`auto` and declared by the target model; `@tier` suffix always wins. CLI backends inherit parent thinking only when supported.
- `thinking` (string, optional) — model-declared level (e.g. `off`, `low`, `medium`, `high`, `xhigh`, `max`); unsupported levels fail. Always overrides parent thinking.
- `system` (string, optional) — system prompt override.
- `timeout_ms` (number, optional, unset by default) — hard wall cap. For foreground `lofi.subagent`, clamped to the enclosing `exec`'s remaining `timeoutMs` (`requestedTimeoutMs` records the caller's value when clamped); if the `exec` clock cuts the child, it is cancelled immediately without wrap-up and spend is read via `lofi.subagentUsage`. On its own `timeout_ms`, allows one wrap-up turn (up to `min(60_000, timeout_ms)` + 10s wind-down). Child commands and jobs follow their own timeouts only. For work outliving one `exec`, use `subagentSpawn` + `subagentWait`.
- `idle_ms` (number, optional, default `300_000`, `0` rejected) — inactivity deadline reset on text deltas and tool start/end, paused while a tool call or confirmation prompt is in flight (only `timeout_ms` stops those). Child `notifyAt`/`notifyEvery` timers do not wake or reset idle; killing the run or replacing the session drops child timers and jobs.
- `output_limit` (number, optional, default `32768` bytes) — cap on returned `result` bytes. Retained result/error is capped at 32768 bytes regardless of `output_limit`.
- `token_budget` (number, optional) — total token cap across input, output, and cache; cancels and fails when crossed, keeping history for resume.

**Deadlines & wrap-up:** when `idle_ms` or `timeout_ms` fires, the run gets one short wrap-up turn and settles `completed` with `stopped: "idle" | "cap"` (`rounds`, `elapsed_ms`, `cap_ms`, and `last_tool` describe pre-wrap-up work). It settles `timed_out` if wrap-up fails, `failed` if wrap-up crosses `token_budget`, or `blocked` (with `stopped: "cap"`) if a confirmation prompt was open when `timeout_ms` fired. Stopped, killed, and budget-capped runs keep their history (closing any in-flight tool call as interrupted) and report the resuming `id` (or state that nothing was kept).

**Returns:** `{ ok, id, status, model, result?, error?, session_id?, truncated?, full_bytes?, usage?, rounds?, elapsed_ms?, last_tool?, stopped?, cap_ms?, requestedTimeoutMs? }`.
`status` is `completed`, `failed`, `cancelled`, `timed_out`, `blocked`, `running` (resuming an active run), or `unavailable`. `truncated` and `full_bytes` appear when `result` was cut to `output_limit`. Argument errors resolve with `{ ok: false, status: "failed", error }` instead of throwing.

**Limits & persistence:** max **8** concurrently running subagents (`MAX_RUNNING = 8`) and **64** retained entries (`MAX_ENTRIES = 64`; evicts oldest finished entry past 64). Runs inherit session shell policy and truncation config and persist transcripts (unless `--no-session` or print mode); restarts rehydrate entries (unsettled transcripts return `cancelled` with `"lofi exited before the run settled"`). Child subagents keep `subagentMailboxSend`/`Receive`/`List`, while all other `subagent*` ops and `lofi.models()` return `{ ok: false, status: "unavailable", error }`.

## lofi.subagentSpawn({ prompt, id?, model?, thinking?, system?, timeout_ms?, idle_ms?, token_budget? })

Start a background subagent and return immediately. Survives `exec` end, cancellation, and `exec` `timeoutMs`; bounded only by its own `timeout_ms` and `idle_ms`. Collect results with `lofi.subagentWait`.

**Parameters:** same as `lofi.subagent` except `output_limit`. `id` resumes a stopped run in the background. Subject to the 8-running / 64-entry caps.

**Returns:** `{ ok, id, status, session_id? }`. `status` is `running` on success, `failed` with `error` on rejection, or `running` with `ok: false` when resuming an active run.

## lofi.subagentStatus({ id })

Report one subagent run's state.

**Parameters:**
- `id` (string, required) — run id from `subagentSpawn` or `subagent`.

**Returns:** `{ ok, id, status, session_id?, usage?, error?, rounds?, elapsed_ms?, last_tool?, stopped?, cap_ms?, requestedTimeoutMs?, note? }`.
`status` is `running`, `completed`, `failed`, `cancelled`, `timed_out`, or `blocked`. `error` is set for every status except `completed` and `running`. In-process settled runs carry `rounds`, `elapsed_ms`, and `last_tool` (rehydrated entries keep only the settle marker and `stopped`). Unknown ids resolve with `ok: false`.

## lofi.subagentList({ state?, limit?, cursor? })

List this session's subagent runs, oldest first.

**Parameters:**
- `state` (string, optional) — `"running"` or `"terminal"`; omit for all.
- `limit` (number, optional, default `20`, max `100`) — page size.
- `cursor` (string, optional) — opaque cursor from a previous call.

**Returns:** `{ ok, entries: [{ id, status, session_id? }], cursor?, note? }`. `cursor` is present while more entries remain.

## lofi.subagentUsage({ ids? })

Fold token spend and cost across this session's subagent runs into one total.

**Parameters:**
- `ids` (array of string, optional) — runs to fold; omit to fold all session runs. Unknown or non-restored ids are listed in `missing` rather than failing. Evicted runs stay priced by `id` until the spawning `exec` ends (always counted when `ids` is omitted).

**Returns:** `{ ok, runs, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost, missing? }`.
`runs` counts runs that reported usage. Resumes accumulate into the entry's total; in-flight runs report spend so far; after a restart, spend is restored only if the child transcript ends with a settled run. Every `exec` that starts a subagent also attaches this fold as `subagents` on the `exec` result (excluding children cancelled by an `exec` cancel — read those here).

## lofi.subagentWait({ id, timeout_ms? })

Wait for a background subagent to reach a terminal state. A wait timeout never cancels the run.

**Parameters:**
- `id` (string, required) — run id.
- `timeout_ms` (number, optional) — wait limit, clamped to the enclosing `exec`'s remaining `timeoutMs`. Without one, waits until the run settles (or the `exec` ends); pass `timeout_ms` to poll an uncapped run that is inside a long tool call.

**Returns:** `{ ok, id, status, model, result?, error?, session_id?, truncated?, full_bytes?, usage?, rounds?, elapsed_ms?, last_tool?, stopped?, cap_ms?, requestedTimeoutMs? }`.
Returns the same shape as `lofi.subagent` once terminal, or `{ ok, id, status: "running" }` if the wait hit `timeout_ms` (the run keeps going and can be awaited again).

## lofi.subagentRead({ id, cursor?, limit?, types? })

Read a run's sequence-numbered events incrementally.

**Parameters:**
- `id` (string, required) — run id.
- `cursor` (number, optional) — starting sequence number. Omit to start from `0`; when provided, must be a positive integer (explicit `0` is rejected).
- `limit` (number, optional, default `50`, max `200`) — page size.
- `types` (array of string, optional) — event types to include (cursor still advances past filtered events).

**Returns:** `{ ok, id, events: [{ seq, type, ... }], cursor, dropped, done }`.
Event `type` is `prompt`, `text`, `tool_start`, `tool_end`, `usage`, `state`, or `compaction` (`{ seq, type: "compaction", summarized, kept }`). The retained buffer holds up to 512 events with an 8 KiB per-event text cap; `dropped` counts events evicted before `cursor`. `done` is `true` when terminal and all retained events have been read. After entry eviction, use the transcript (`session_id`).

## lofi.subagentKill({ id, reason? })

Cancel a running subagent along with its jobs and timers. Idempotent on terminal runs; preserves history for resume.

**Parameters:**
- `id` (string, required) — run id.
- `reason` (string, optional) — recorded in the terminal `state` event.

**Returns:** `{ ok, id, status }`.

## lofi.subagentNotify({ id, interval_ms?, enabled? })

Configure host notices for a run. `subagentSpawn` publishes a terminal notice by default; foreground `subagent` runs publish nothing.

**Parameters:**
- `id` (string, required) — run id.
- `interval_ms` (number, optional, min `5_000`) — periodic progress notice interval.
- `enabled` (boolean, optional) — `false` silences terminal and progress notices (a mailbox message to `parent` still wakes the session when the parent inbox transitions from empty to non-empty).

**Returns:** `{ ok, id }`.

## lofi.subagentMailboxSend({ to, body, reply_to?, key? })

Send a message to `parent` (from a subagent) or to a live run id (from the session). Available to both the session and child subagents; sender identity comes from caller capability, so subagents cannot address siblings.

**Parameters:**
- `to` (string, required) — `"parent"` from a subagent, or a live run id from the session.
- `body` (string, required) — message body, max 8 KiB. Inbox capacity is 64 messages (`QUEUE_CAP = 64`).
- `reply_to` (number, optional) — `seq` of the message being answered.
- `key` (string, optional) — idempotency key. Retrying with the same key and content returns `{ ok: true, seq, duplicate: true }` (even if the recipient ended since); same key with different content returns `status: "conflict"`.

**Returns:** `{ ok, seq, to }` (duplicate: `{ ok: true, seq, duplicate: true }`), or `{ ok: false, status, error }` where `status` is `failed`, `forbidden`, `sender_ended`, `unknown_recipient`, `recipient_ended`, `full`, `conflict`, `too_large`, or `persist_failed`.

**Parent wake rules:** sending to `parent` queues one bodyless wake notice (naming the oldest sender) only when the parent inbox transitions from empty to non-empty. Only a `subagentMailboxReceive` that drains the inbox re-arms the next wake (`List`, partial `Receive`, or a cancelled turn leave it disarmed). Wakes never interrupt an active turn; an active `Receive` wait takes messages directly. Replayed mail after a restart wakes once after the next turn unless already read. Wakes reach notice-subscribing hosts (TUI, not print mode).

## lofi.subagentMailboxReceive({ limit?, wait_ms? })

Take pending messages from the caller's inbox, oldest first (globally ordered by `seq`). Available to both the session and child subagents.

**Parameters:**
- `limit` (number, optional, default `20`) — max messages to take, clamped to `1..=100`.
- `wait_ms` (number, optional, default `0`) — wait for the first message, clamped to `<= 60_000` and `<=` the enclosing `exec`'s remaining time. Never blocks senders.

**Returns:** `{ ok, messages, empty?, timed_out?, closed? }`.
Each message is `{ seq, from, to, reply_to, body }`. Returns `empty: true` when nothing is pending (plus `timed_out: true` if `wait_ms` expired), or `closed: true` when the caller's run ended or the owning session was replaced. Unread messages for an ended run stay visible to the parent and deliver on resume; reads are recorded on hand-off.

## lofi.subagentMailboxList({ agent_id? })

List pending messages without consuming them. Available to both the session and child subagents (subagents may inspect only their own inbox).

**Parameters:**
- `agent_id` (string, optional) — run id to inspect (subagents may pass only their own id).

**Returns:** `{ ok, agent_id, messages }`, or `{ ok, messages, inboxes: [{ agent_id, pending }] }` for the session without `agent_id`. Unread messages belonging to an ended run carry `undelivered: <reason>` (the run's final status).

## lofi.models()

List the models available for `lofi.subagent` overrides.

**Returns:** `{ models: [{ model, name, thinking_levels, service_tiers }] }` (no `ok` field on success; `model` is the qualified `provider/id` query). Without a host registry or inside a child subagent, returns `{ ok: false, status: "unavailable", error }`.

## lofi.skills(search?)

List available skills, optionally filtered.

**Parameters:**
- `search` (string, optional) — case-insensitive substring matched against name and description. Omit to list all.

**Returns:** `{ ok, skills }` — sorted by `name`; each entry is `{ name, description, source, path }`. `source` is `"global"` (`<config_dir>/skills/`) or `"workspace"` (`<root>/.lofi/skills/`); workspace definitions override global ones with the same name. `path` is the skill directory's absolute path (a read root). Discovery caps: 500 skills, depth 8, 10,000 walked entries, 1 MiB `SKILL.md` cap.

## lofi.skill(name)

Resolve a skill's `SKILL.md` path and directory.

**Parameters:**
- `name` (string, required) — skill name (may contain `/` as namespace separator, e.g. `git-workflow/rebase`).

**Returns:** `{ ok, name, source, path, dir }`. `path` is the absolute path to `SKILL.md` and `dir` is the skill directory's absolute path. When both sources define the same name, the workspace version wins.

Skills are directories containing `SKILL.md` and optional companion files. Discover with `lofi.skills()`, resolve with `lofi.skill(name)`, then read `path` or companion files under `dir` with regular file tools (e.g. `lofi.read(s.path)`, `lofi.read(s.dir + "/examples/foo.md")`, `lofi.grep("pattern", s.dir)`). Symlinked skill directories and files are readable without a grant prompt and remain read-only.

## lofi.docs(name?)

Get the API reference index or a specific entry.

**Parameters:**
- `name` (string, optional) — entry name such as `lofi.read`. Omit for the full index.

**Returns (no arg):** `{ ok, entries: [{ name, summary, returns? }] }`.
**Returns (with name):** `{ ok, name, content }` — full markdown text for that entry, or `{ ok: false, error }` if not found.

## lofi.docsSearch(query)

Search the API reference by keyword.

**Parameters:**
- `query` (string, required) — search terms matched against entry names, headers, and bodies (name matches score higher).

**Returns:** `{ ok, results: [{ name, score, excerpt }] }` — sorted by score descending, top 10.

## Truncated results and filtering

Two kinds of "too much" are handled differently:

- **Content tools page.** `read` returns a window head-truncated to `[truncate]` caps with `truncated`, `total_lines`, `start_line`, and `next_offset`. Before calling `.filter`/`.map`/`.includes`/`.split` on `content`, check `.truncated`: if `true`, page with `next_offset` until `truncated` is `false`.
- **List tools throw.** `ls`, `find`, and `grep` never return partial sets (no `truncated` flag or `limit` parameter). Exceeding a safety ceiling throws with a "narrow the ..." message — narrow the query server-side and re-run rather than catching and filtering client-side.

Prefer narrowing queries server-side over filtering client-side when results may be large.

## Compacted sessions

When a session grows long, lofi folds older history into a structured summary injected as a single user message at the head of the kept tail (preamble, tagged sections, and compressed per-turn transcript). Treat the summary as accurate context and continue from it; use `lofi.recall` and `lofi.result` to inspect folded details. The full transcript stays on disk, so `/tree` can still roll back past compaction.
