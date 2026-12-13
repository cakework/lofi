# End-to-end testing

`lofi/Cargo.toml` declares the process-level test target, and `lofi/e2e/` implements it. Each test spawns the compiled `lofi` binary in print mode or inside a PTY. Every child process runs against temporary configuration, policy, state, and workspace directories paired with a local mock HTTP server. Because all model traffic stays on loopback, the suite needs no API keys and makes no external network calls.

## Run the suite

Run all end-to-end tests at once with `just`:

```sh
just e2e
```

To run one module or one test case, pass a Cargo name filter:

```sh
cargo test -p lofi --test e2e --offline providers::
cargo test -p lofi --test e2e --offline responses_stalled_body_times_out_and_retries
```

To list all registered test names without running them, pass `--list` to the test binary:

```sh
cargo test -p lofi --test e2e --offline -- --list
```

Before finishing a change, run `just check`. That recipe runs `cargo fmt --all --check`, Clippy with warnings denied, unit tests, and the E2E suite.

## Test design

Shared helpers in `lofi/e2e/support.rs` build isolated sandboxes for each child `lofi` process. By default, a test fixture serves OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, and Google Generative AI endpoints from one local server. At the same time, the fixture strips common provider API keys from child environments and points `LOFI_CONFIG`, `LOFI_POLICY`, and `LOFI_STATE_HOME` at temporary paths. Five helpers in `support.rs` drive most test cases:

- `Fixture` creates and cleans up isolated configuration, policy, state, and workspace directories.
- `MockServer` and `MockResponse` script ordered HTTP JSON and SSE replies.
- Print-mode helpers capture stdout, stderr, exit codes, recorded HTTP requests, and saved transcripts.
- `Tui` drives PTY keystrokes, screen assertions, window resizes, signals, and OSC escape replies.
- Bounded polling helpers wait for asynchronous process, transcript, and background-job state changes.

Using those helpers, tests assert public behavior at process boundaries. Typical assertions inspect HTTP request payloads, terminal output, exit codes, JSONL transcripts, process-group cleanup, and state after a restart. In contrast, wire-parser edge cases and QuickJS memory limits stay in crate unit tests where spawning a full binary adds no extra signal.

## Coverage map

Each module under `lofi/e2e/` owns a distinct user-visible workflow so failures point straight to the affected subsystem. Together, the nine modules cover subcommands, print runs, and interactive PTY sessions:

| Module | Main coverage |
| --- | --- |
| `agent` | Provider requests, retries, system prompts, `AGENTS.md`, skills index, thinking levels, loop recovery, shell permission allow and deny prompts, tool errors, cancellation, and durable partial rounds. |
| `backends` | Fake Claude CLI child processes (`fake_claude` subprocess helper), handshake rules, reported and aliased models, effort flags, session resume, compaction, cost deltas, jobs, subagents, backend switching, and CLI evaluators. |
| `cli` | Help and version flags, print mode, JSONL event stream, session directory, informational subcommands, `-e` environment injection, startup error handling, session listing and pruning, signals, reasoning replay, and Linux `/dev/full` write failures. |
| `configuration` | `[auto_mode]` evaluation, reserved `[[ask]]` rules, rejected legacy `mode` keys, resolved and redacted environment values, bash approval modes, refused-command counts, refused calls in the event stream, steering rules, model discovery cache fallback, and secret boundaries. |
| `native_tools` | File, search, shell, docs, skill, recall, result, image, and background-job APIs (piped and interactive PTY jobs with `jobType`, `jobKeyPress`, signals, dimensions, idle detection, wake-up notices, and shutdown cleanup), plus subagent execution, spend rollups, and eviction. |
| `providers` | All four chat protocols, fragmented SSE chunks, custom headers, `no_auth` providers, premature EOF, 31-second active Responses streams with no total-turn deadline, `body_idle_timeout_ms` stalled-stream retries, retry reset after progress, tiers, images, and signed reasoning. |
| `sessions` | Transcript creation, resume, `/tree` rollback, job reconciliation, failed and canceled turns, compaction checkpoints, truncated final lines, missing cursors, unsupported format versions, file permissions, temp leases, large replay, and Linux glibc heap release. |
| `tools` | End-to-end `exec` tool cycles across all four protocols, parallel and interleaved calls, malformed tool JSON, thinking signatures, Anthropic cache breakpoints, compaction, and resume. |
| `tui` | Detail expansion, slash commands, modals (`/policy`, `/tree`, `/model`, `/thinking`, `/service`, `/theme`, `/job`, `/session`, and `/help`), approval prompts, queued prompts, live `!` and `!!` user shell runs, visual selection, OSC 2, 7, 52, and 7501 escapes, Markdown resize, terminal mode cleanup, and Linux glibc heap release. |

The PTY harness answers OSC 11 queries at startup instead of asserting theme detection in a dedicated escape test. On Linux with glibc, the suite runs eight platform-gated tests that macOS skips. Seven `linux` + `gnu` tests across `sessions.rs` and `tui.rs` assert that freed heap memory returns to the operating system. One Linux test in `cli.rs` exercises writes to `/dev/full`. Separately, `backends.rs` defines a `fake_claude` subprocess helper test that backend cases invoke as a mock CLI child.

## Current boundaries

Some narrow or host-dependent behaviors belong in crate unit tests rather than full-process E2E tests. Outside those eight Linux-only tests, the rest of the E2E suite targets POSIX process and PTY semantics without Windows support. Crate-level tests cover the following areas directly:

- QuickJS heap, stack, synchronous CPU, log buffer, value conversion, and interrupt limits.
- Malformed UTF-8 SSE frames, oversized SSE event buffers, and detailed wire-parser permutations.
- Exhaustive configuration precedence matrices, corrupted discovery caches, JPEG quality sweeps, and token price arithmetic.
- Fine-grained Unicode display widths, focus events, and raw terminal escape permutations.
- Concurrent transcript writers and older synthetic transcript migration fixtures.

Alongside these crate and E2E tests, the CI check builds, installs, and runs the release binary on `ubuntu-latest` and `macos-latest` (see [Development](development.md)).

## Add a test

When you add a test, keep it deterministic and isolated from the host machine. That isolation lets Cargo run E2E tests in parallel without port collisions or shared state leaks. Follow these steps when you add a test:

1. Place the test in the `lofi/e2e/` module that owns the user-facing workflow.
2. Build the test environment with `Fixture`, `MockServer`, `MockResponse`, and `Tui`.
3. Keep all HTTP traffic on `127.0.0.1` and all files inside the fixture directories.
4. Wait for asynchronous state with the bounded polling helpers in `support.rs` instead of fixed `sleep` calls.
5. Assert process-visible outputs and saved files rather than internal Rust types.
6. Run the single test with `cargo test -p lofi --test e2e --offline <name>`.
7. Run the full suite with `just e2e`.
8. Update the coverage map on this page when module boundaries change.
