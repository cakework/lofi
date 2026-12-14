# Development

Lofi uses a seven-crate Rust workspace with a strict one-way dependency graph. During development, run `just check` for format compliance, Clippy lints, and all workspace tests. When you only want the process-level binary tests, run `just e2e` instead (see [End-to-end testing](e2e.md)).

## Continuous integration

`.github/workflows/ci.yml` runs on every push to `main`, on every pull request, and on demand. The `lint` job runs once on `ubuntu-latest`, because a lint finding does not depend on the platform: `just fmt lint` runs `cargo fmt --all --check` and Clippy with warnings denied. The `test` job runs on `ubuntu-latest` and `macos-latest`: `just test` runs all workspace tests, then `just release` builds the release binary, installs it under `target/install-smoke`, and runs `--version` on the installed binary. Any failure blocks the run.

The workflow installs the latest stable Rust toolchain rather than a pinned version. As a result, a new Rust release can turn the `lint` job red without a code change. When that happens, fix the new lint instead of pinning the toolchain. Because the offline recipes need cached crates, the workflow runs `just fetch` in each job. To reproduce CI locally, run:

```sh
just fetch
just check
just release
```

The `just ci` recipe runs `just check` and `just release` in order. These recipes need `just`, a C compiler for the QuickJS bindings, and a stable Rust toolchain with Clippy and rustfmt. Running `nix develop` provides all three on Linux and macOS, while the GitHub workflow installs them directly without Nix.

GitHub branch protection rules for this repository live outside this workflow. The `main` branch must require the `lint` job and the `test (ubuntu-latest)` and `test (macos-latest)` jobs and must refuse direct pushes. Because the two `test` names come from the workflow matrix, renaming an OS label there renames a required job. Until those branch rules exist, a failing pull request reports an error without blocking a merge.

## Workspace architecture

At the base of the workspace, shared data structures and error types live in leaf crates so higher layers never form dependency cycles. Above that base, HTTP model transports (`lofi-providers`) and the TypeScript tool sandbox (`lofi-code`) stay independent and meet inside `lofi-core`. Inside `lofi-core`, the `Backend` trait unifies native HTTP provider turns (`Agent`) and external CLI turns (`ExternalBackend`) under one shared session loop (`turn_session`). At the top of the graph, `lofi-ui` and the `lofi` binary drive interactive TUI sessions, print runs, and CLI subcommands.

| Crate | Responsibility |
| --- | --- |
| `lofi-types` | Configuration structures, model metadata, conversation messages, streaming events, truncation limits, and session transcript schemas. |
| `lofi-error` | Workspace `Error` and `Result` types. |
| `lofi-providers` | Streaming HTTP transports (`IrProvider`) for OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, Google Generative AI, and the `systemone` decision API. |
| `lofi-code` | SWC TypeScript type stripping, the embedded QuickJS `exec` worker, built-in `lofi.*` host tools, shell policy parsing, and auto-mode rubrics. |
| `lofi-core` | `Backend` turn engine, `ToolExecutor`, subagent registry and watchdog, parent-child mailbox, JSONL session store, compaction, BM25 recall, and model discovery. |
| `lofi-ui` | `ratatui` terminal user interface, windowed Markdown and thinking rendering, `PickerList` modals, and terminal theme detection. |
| `lofi` | Command-line parser, print mode, `mcp serve` bridge, policy calibration CLI, and the `lofi/e2e/` test suite. |

## Code mode

Instead of advertising separate schemas for every tool, Lofi exposes a single `exec` tool to the model. Each `exec` call carries TypeScript source, a short intent description, optional string bindings, and an optional wall-clock timeout in milliseconds:

```json
{
  "code": "const list = await lofi.ls('src'); return list.entries;",
  "description": "List files under src",
  "strings": { "key": "value" },
  "timeoutMs": 30000
}
```

When an `exec` call arrives, `lofi-code` parses `code` as TypeScript and strips type annotations with SWC. It then wraps the body in an async function so top-level `await` and `return` work, and evaluates the script inside a fresh QuickJS runtime. If the call includes `strings`, the sandbox exposes that map on `lofi_strings` so large string literals do not need source escaping. Inside the sandbox, guest scripts call async methods on the global `lofi` object across six families:

- File and search: read, list, search, write, edit, and patch workspace or granted files (`lofi.read`, `lofi.grep`, `lofi.edit`, and related helpers).
- Foreground shell: run host commands governed by the shell policy through `lofi.bash`.
- Background jobs: spawn, inspect, send keys to, and stop piped or PTY jobs (`lofi.jobSpawn`, `lofi.jobRead`, `lofi.jobScreen`, and related helpers).
- Sleep and wake-up timers: pause or schedule one-shot and recurring wake-up notices (`lofi.sleep`, `lofi.notifyAt`, `lofi.notifyEvery`, and `lofi.notifyCancel`).
- Subagents and mail: run child agents, inspect their status and spend, and exchange mailbox messages (`lofi.subagent`, `lofi.subagentSpawn`, `lofi.subagentMailboxSend`, and related helpers).
- Context and metadata: read memory, recall history, list models or docs, resolve skill paths with `lofi.skill`, and obtain `lofi.tmpDir`.

Across background jobs, subagents, and timers, Lofi allocates handles from one per-session `IdSpace` of 13-character base-36 strings that sort in creation order. See `lofi docs` or `lofi-code/src/docs/api.md` for the complete method list, parameter types, return payloads, paging cursors, and safety ceilings.

### Path grants and shell execution

File tools resolve relative paths against the workspace root and reject `..` escapes or symlink leaves. For external paths, read-only tools also accept built-in read roots such as `lofi.tmpDir` and skill directories without prompting. In particular, `lofi.skill` resolves skill paths so file tools can read both regular skill files and symlinked skill targets. Writes under `lofi.tmpDir` need no prompt because the host writes logs there, while skill directories stay read-only. If a file tool targets an unapproved external path, Lofi prompts the user to grant read or write access to that directory. A later write inside a read-only granted directory prompts again to widen that grant, whereas `memory.md` and `lofi.tmpDir` remain the built-in write exceptions.

Unlike file tools, foreground `bash` and background jobs run on the host through `sh -c` with their working directory pinned to the workspace root. Before and during execution, the host enforces shell policy rules, environment stripping, secret redaction, cancellation, and process-group cleanup. Foreground `bash` also refuses bare `&` backgrounding and steers plain `sleep` or external agent CLI calls toward native tools unless the call sets `steer: false`. When output grows large, `bash` truncates inline text to `[truncate]` and links a temporary log, while `jobRead` pages background logs incrementally.

### Sandbox results and resource limits

Inside QuickJS, `print(...)` appends to a bounded in-memory log buffer rather than writing to host stdout. When the script finishes, `exec` returns an envelope with `ok`, `status` (`completed`, `failed`, `timed_out`, or `cancelled`), `value`, `logs`, `errors`, `subagents`, and `truncated`. The envelope includes `value` only when guest code runs `return`. Because of that rule, a script without `return` omits `value`, whereas an explicit `return null` preserves `value: null`.

QuickJS wraps every `lofi.*` call, both awaited and unawaited, and drains unawaited foreground promises before the worker exits. If any wrapped call rejects or returns `ok: false`, `exec` records it in `errors` and sets `ok: false` with `status: "failed"`. Throughout execution, QuickJS enforces hard bounds on heap size, stack depth, synchronous CPU time, converted value size, and log bytes. Awaited host tools run outside that guest CPU budget and enforce their own timeouts instead.

## Session transcripts

Lofi saves each persistent session as an append-only JSONL file under `$XDG_STATE_HOME/lofi/sessions/<label>-<uuid-v5>/` (or `$LOFI_STATE_HOME/lofi/sessions/<label>-<uuid-v5>/`). Deriving that directory from `workspace_key(cwd)` keeps workspaces with identical folder names separate. At startup, `--continue`, `--resume`, and workspace `sessions` read only that `workspace_key(cwd)` directory, whereas `sessions --all` walks every directory under the session store root. Passing `--no-session` disables persistence for that run.

Inside each transcript file, line one is a `meta` header with `version`, `created`, `cwd`, and `model` plus optional `subagent`, `parent`, and `run_id` fields. Every later line is a `SessionEvent` linked into a tree through `id` and `parent_id` fields. When you roll back with `/tree`, Lofi appends a new branch to an earlier node instead of deleting sibling turns. Append-only `cursor` records track the active leaf, so resume walks from that leaf to the root and excludes sibling branches from model context.

Two sidecar files sit outside the main `.jsonl` transcript. CLI backends save external session checkpoints in `<session>.backend.json` beside `<session>.jsonl` inside the workspace session directory. In contrast, subagent mail journals to `mailbox-<session>.jsonl` at the session store root (`$XDG_STATE_HOME/lofi/sessions/mailbox-<session>.jsonl`). The `SessionEventKind` enum in `lofi-types/src/session.rs` defines every event variant across four groups:

| Category | Event types | Role |
| --- | --- | --- |
| Conversation and timing | `message`, `context_reported`, `user_shell`, `native_tool`, `tool_timing`, `thinking_timing` | Messages, context fill (also reads legacy `backend_usage`), `!` and `!!` runs, nested `lofi.*` calls, and display timings. |
| Turn lifecycle and spend | `turn_started`, `turn_usage`, `turn_end`, `turn_failed`, `turn_cancelled`, `round_discarded` | Turn boundaries, per-round spend checkpoints, terminal outcomes, and loop or retry discards. |
| Tree and compaction | `cursor`, `compaction` | Active branch leaf pointer and compaction checkpoints with summaries and kept tails. |
| Background work and subagents | `job_started`, `job_finished`, `timer_state`, `subagent_usage`, `run_settled` | Background job reconciliation, persisted wake-up timers, subagent spend deltas, and subagent settlement state. |

During a turn, the recorder checkpoints each finished round with `turn_usage` and writes a terminal turn marker once the turn settles. The one exception is a hard context-limit stop, which omits the terminal marker because automatic compaction continues the same logical turn. On replay, discarded rounds and failed turns stay visible in the UI, while model context omits discarded turns and failed messages past `keep_context`. Canceled turns, by contrast, remain both visible and active in model context so the user can continue interrupted work.

At the file format layer, Lofi rejects transcripts whose header version is not `1`. Inside a version-1 transcript, unknown event types deserialize as ignored entries so newer markers stay forward-compatible. Files without `cursor` records fall back to the last non-cursor event. Likewise, if a crash leaves a truncated final line, Lofi skips that line so the committed prefix still loads.

## UI theme

In `lofi-ui`, `theme::ThemeManager` owns the selected mode, detected terminal appearance, and palette direction as a pure state machine. Rather than performing terminal I/O itself, it consumes typed `ThemeEvent` values and returns terminal query requests to the caller. Those queries request CSI 997 color-scheme reports, OSC 11 background luminance, and OSC 4 palette endpoints (indices 232, 255, 16, and 231). When appearance replies arrive, CSI 997 takes priority over OSC 11 background luminance, while forced `light` and `dark` modes override detection.

Terminal I/O lives in `tty_events`, which writes those queries and parses terminal replies through the shared input reader. As events arrive, `App::update_theme` updates the resolved `Theme` snapshot and clears cached rendered blocks only when resolved colors change. During rendering, view widgets read `Theme` from their render context instead of subscribing to theme updates directly. That `Theme` provides shared semantic styles for text emphasis, headings, key hints, markers, badges, and panel backgrounds, while layout attributes stay local to each widget.

## Lint rules

Every crate in the workspace inherits `[lints]` from the root `Cargo.toml`. That shared configuration sets `unsafe_code = "deny"` and `clippy::pedantic = "warn"`. Across library and binary targets, it also denies `unwrap_used`, `expect_used`, `todo`, `dbg_macro`, and `print_stdout`. As a result, production code propagates typed `Result` errors and writes CLI output through `std::io::Write`, while the TUI draws through `ratatui`. Narrow `#[allow(...)]` attributes document compile-time invariants where needed, and unit test modules allow `unwrap_used` and `expect_used` to keep assertions readable.
