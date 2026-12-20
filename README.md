# Lofi

Lofi is a minimal coding-agent harness written in Rust for interactive terminal sessions and non-interactive print runs. Instead of exposing dozens of separate tool schemas, it gives the model a single `exec` tool that runs TypeScript in an embedded QuickJS sandbox. Inside that sandbox, guest scripts call built-in file, search, subagent, and shell helpers on the host. Every model-generated shell command then passes through a structural approval policy before it runs. This shared session, tool, and policy layer drives both direct HTTP model providers and external CLI agents such as Claude Code.

## Build and platform support

Lofi targets Unix-like systems that provide POSIX shell and process-group semantics. Linux is the primary tested platform, macOS and other Unix targets receive best-effort support, and Lofi does not support Windows.

Enter the Nix development shell from `flake.nix` for Rust, `rustfmt`, `clippy`, a C compiler, and `just`:

```sh
nix develop
```

Build the release binary with Cargo and start it inside your workspace directory:

```sh
cargo build --release
target/release/lofi
```

Install the binary into your Cargo bin directory:

```sh
cargo install --path lofi
```

## Test suite

Run `just check` to run `cargo fmt --all --check`, Clippy with warnings denied, and all unit and end-to-end tests:

```sh
just check
```

That recipe does not modify source files. To run only the process-level end-to-end suite, run `just e2e` instead. See [End-to-end testing](docs/e2e.md) for the test coverage map and [Development](docs/development.md) for workspace architecture notes.

## Command-line usage

Running `lofi` with no flags or subcommand opens the interactive TUI rooted at the current working directory. To run a single non-interactive turn instead, pass `-p` or `--print` to stream the assistant response to stdout and exit. In both modes, command-line flags override the model, backend, environment variables, and session behavior for that run.

### CLI flags

You can combine the flags below with interactive sessions or `--print` runs. Flags that apply only to print mode fail at startup if `--print` is missing. To pass multiple environment variables into configuration resolution and `lofi.bash` child processes, repeat `-e` or `--env`.

| Flag | Description |
| --- | --- |
| `-p`, `--print <PROMPT>` | Run one non-interactive turn and stream assistant text to stdout. |
| `--model <SPEC>` | Select the model as `provider/model[:level][@tier]`. |
| `--backend <NAME>` | Run on the named CLI agent backend from `config.toml`. |
| `-e`, `--env <NAME[=VALUE]>` | Set an environment variable for this process. A bare `NAME` forwards the value from the parent shell. |
| `-c`, `--continue` | Resume the most recent session for this workspace. |
| `--resume <ID>` | Resume a saved session by identifier prefix. |
| `--no-session` | Do not write a session transcript. |
| `--session` | With `--print`, save a transcript so a later run can resume it. |
| `--summary <FILE>` | With `--print`, write one JSON summary record of the run to `<FILE>`. |
| `--approval <MODE>` | With `--print`, set the bash approval mode to `ask`, `ask-auto`, `allow-all`, or `deny`. This flag overrides `[bash] approval`. |
| `--output-format <FORMAT>` | With `--print`, write stdout as `text` (the default, assistant text only) or `jsonl` (one JSON event per line). |
| `--session-dir <DIR>` | With `--print`, keep the session store under `<DIR>` instead of the state directory. This flag does not save a transcript by itself. |

### Subcommands

Subcommands inspect configured models, manage saved transcripts, query embedded API documentation, test shell policy rules, or serve the internal MCP bridge. Each informational subcommand writes to stdout and exits without starting a model turn. To view all flags for a subcommand, run `lofi <subcommand> --help`.

| Command | Description |
| --- | --- |
| `models` | Print configured models with their provider identifier and display name, then exit. |
| `sessions` | Print saved sessions for this workspace and exit. Pass `--all` to list every workspace with its directory. |
| `sessions prune` | Delete session transcripts older than `--delete-older-than <AGE>` (default `7d`). Pass `--dry-run` to preview or `--all` for all workspaces. |
| `docs` | Print the embedded `lofi` sandbox API reference index. |
| `docs search <QUERY>` | Search the embedded `lofi` sandbox API reference by keyword. |
| `policy explain <COMMAND>` | Evaluate a shell command against `policy.toml` without running it. |
| `policy calibrate` | Replay, probe, or sweep thresholds for the `[auto_mode]` decision gate. See [Automatic approval](docs/configuration.md#automatic-approval). |
| `mcp serve` | Speak the internal `exec` bridge protocol on stdio for a spawned CLI backend. |

### Print-mode sessions

By default, `--print` runs in memory and writes no session transcript to disk. To save a new transcript, pass `--session`. To resume one, pass `--continue` for the latest workspace transcript or `--resume <ID>` by prefix. If no workspace transcript exists, `--print --continue` starts a fresh session. Combining `--no-session` with any of those three flags fails at startup so print mode never ignores an explicit session flag.

When a print run uses a session, Lofi writes `session: <ID>` to stderr before the first round so callers can capture the identifier. After each round finishes, Lofi checkpoints token usage and cost to that transcript. If a run stops mid-turn, resuming the session later keeps both the unfinished conversation history and the spend already recorded:

```sh
lofi --print "Fix the failing test" --session
lofi --print "Now add a regression test" --resume 3f9a2c
```

By default, Lofi resolves the transcript directory from `$LOFI_STATE_HOME/lofi/sessions`, then `$XDG_STATE_HOME/lofi/sessions`, and finally `~/.local/state/lofi/sessions`. Because container runs lose local state directories, pass `--session-dir <DIR>` with `--session`, `--continue`, or `--resume` to store transcripts elsewhere. Under `--session-dir`, `--continue` and `--resume` look for sessions only in `<DIR>`. If `<DIR>` does not exist, Lofi creates it with mode `0700`. Point it at a directory that holds only transcripts.

### Run summary

Passing `--summary <FILE>` with `--print` writes one JSON summary object to `<FILE>` when the run ends and leaves stdout unchanged. Lofi writes this record even if setup fails before the first model round, so batch runners can account for every invocation. In contrast, if `SIGINT` or `SIGTERM` terminates the process, Lofi exits by that signal without writing a summary record. If a signal kills the run, do not read `<FILE>`. The file can be missing, truncated, or left over from a previous run.

```sh
lofi --print "Fix the failing test" --summary /tmp/run.json
```

| Field | Description |
| --- | --- |
| `ok` | `true` when `status` is `completed`, and `false` otherwise. |
| `status` | Run outcome: `completed`, `failed`, `cancelled`, or `incomplete`. |
| `session` | Session identifier written or resumed by the run, or `null` when the run saves no transcript. |
| `model` | Object with `provider`, `id`, `selected`, `thinking`, and `service_tier`, or `null` if setup fails early. |
| `rounds` | Number of model rounds executed in the turn. |
| `tool_calls` | Number of `exec` tool calls executed in the turn. |
| `retries` | Number of transport retries performed during the turn. |
| `usage` | Accumulated `input_tokens`, `output_tokens`, `cache_read_tokens`, and `cache_write_tokens` across rounds. |
| `cost` | Accumulated USD cost for the parent turn. Add `subagents.cost` for total run spend. |
| `subagents` | Subagent token totals plus `cost` in USD. |
| `refused_commands` | Number of `bash` calls that the shell policy refused, together with calls inside subagents. |
| `stop_reason` | Final provider stop reason when the provider reports one. |
| `duration_ms` | Wall-clock run duration in milliseconds from process start to exit. |
| `error` | Error message when the run failed, or `null` on completion. |

### Event stream

Passing `--output-format jsonl` with `--print` writes JSONL events to stdout and nothing else. Warnings, errors, tool markers, the session identifier, and the count of refused commands still go to stderr. Each line is a JSON object with a `type` field:

| Type | Fields |
| --- | --- |
| `text`, `thinking` | `text`, one streamed chunk of the answer or the reasoning. |
| `tool_start` | `id` and `name` of the tool call. |
| `tool_input` | `id`, `code`, and `label` of the call. |
| `tool_end` | `id`, `status` (`ok`, `error`, or `refused`), `result`, and `elapsed_ms`. |
| `native_tool_start` | `parent`, `id`, `name`, and `args` of a `lofi.*` call inside a tool call. |
| `native_tool_end` | `parent`, `id`, `result`, and `is_error` of that call. |
| `round` | `usage` of the model round and the turn `cost` so far. |
| `turn_end` | `model`, `usage` of the final round, `cost`, `stop_reason`, and `duration_ms`. |
| `turn_failed` | `model`, `error`, `cost`, and `duration_ms`. |
| `turn_cancelled` | `model`, `cost`, and `duration_ms`. |
| `retry` | `attempt`, `max_attempts`, `delay_ms`, and `error` of a transport retry. |
| `error`, `notice` | `message`. |
| `todo` | `items`, the updated session task checklist (`id`, `title`, `status`, and optional `note`). |

The `model` and `usage` objects match the run summary shape, and every `cost` value is in USD. If the shell policy refuses a `bash` command inside a tool call, `tool_end` reports `status` as `refused`. That status does not depend on the script return value. If a refused call also fails, `tool_end` still reports `refused`, and the failure appears only in `result`. A refusal inside a subagent does not mark the parent call, so `refused_commands` can exceed the count of `refused` calls.

In contrast, a `[[steer]]` rule is not a policy refusal. When a `[[steer]]` rule blocks a command, `lofi.bash` returns `ok: false`, and `exec` records that failure in `errors`. That entry flips `exec` to `ok: false` and `status: "failed"` and emits `tool_end` with `status: "error"`. Inside `result`, the blocked command still carries `"status":"blocked"`. If the run fails, the last line is an `error` object:

```sh
lofi --print "Clean the build" --approval deny --output-format jsonl > run.jsonl
```

```json
{"id":"call_1","name":"exec","type":"tool_start"}
{"code":"return await lofi.bash({ cmd: \"rm -rf build\" });","id":"call_1","label":"Remove the build directory","type":"tool_input"}
{"elapsed_ms":38,"id":"call_1","result":"{\"ok\":false,\"status\":\"failed\",\"value\":{\"code\":null,\"command\":\"rm -rf build\",\"directory\":\"/work/app\",\"duration_ms\":0,\"ok\":false,\"output\":\"blocked by session policy: deny all commands\",\"signal\":null,\"status\":\"blocked\"},\"errors\":[{\"tool\":\"bash\",\"error\":\"blocked by session policy: deny all commands\"}]}","status":"refused","type":"tool_end"}
{"cost":0.0123,"type":"round","usage":{"cache_read_tokens":0,"cache_write_tokens":0,"input_tokens":1840,"output_tokens":96}}
{"text":"The shell policy refused the command.","type":"text"}
{"cost":0.0123,"duration_ms":5321,"model":{"id":"claude-sonnet-4-5","provider":"anthropic","selected":"claude-sonnet-4-5","service_tier":"auto","thinking":"medium"},"stop_reason":"end_turn","type":"turn_end","usage":{"cache_read_tokens":0,"cache_write_tokens":0,"input_tokens":1840,"output_tokens":96}}
```

## Interactive TUI

The TUI splits interaction between prompt editing in Input mode and transcript browsing in Navigate and Select modes. During a session, model-generated shell commands run on the host through `sh -c`, because QuickJS isolation does not sandbox native child processes. By default, the shell policy asks for approval before running any model-generated command. Read [Shell policy](docs/configuration.md#shell-policy) before enabling a broader approval policy.

### Input keys and user shell commands

Input mode focuses the prompt editor at the bottom of the terminal. The editor supports standard readline keys (`Ctrl+A`, `Ctrl+E`, `Ctrl+K`, `Ctrl+U`, `Ctrl+W`, `Ctrl+Y`, `Alt+B`, `Alt+F`, `Alt+D`, and `Alt+Backspace`). Prefixing a line with `!` runs the command through `sh -c` in the workspace and attaches its output to later model context. To run a shell command without sending its output to the model, prefix the line with `!!`. Both `!` and `!!` commands run without a wall-clock timeout, persist in the session transcript, and stop when you press `Ctrl+C`.

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt, or queue it during an active turn. In the slash-command menu, accept the selected completion without running it (press `Enter` again to run). |
| `Alt+Enter` / `Ctrl+J` | Insert a newline in the prompt. |
| `Alt+Up` | Restore the latest queued prompt into the editor. |
| `Up` / `Down` | Move between prompt lines, or recall input history at the top or bottom edge. |
| `PageUp` / `PageDown` | Scroll the transcript by one page. |
| `Tab` / `Shift+Tab` | Switch from Input mode to Navigate mode. In the slash-command menu, cycle through candidates when multiple matches exist, or accept when one match remains. In the `@` file menu, accept the selected path. |
| `Esc` | Cancel the active run, or clear the prompt when idle. |
| `Ctrl+C` | Clear the prompt, cancel the active run, or quit on a second press when idle and empty. |
| `Ctrl+D` | Delete the character under the cursor, or quit when the prompt is empty (and cancel any active run on exit). |
| `Ctrl+B` | Open the background work dialog when the prompt is empty. |

### Navigate and Select keys

Press `Tab` in Input mode to enter Navigate mode, then press `v` to enter Select mode:

| Key | Action |
| --- | --- |
| `j` / `k` or `Up` / `Down` | Scroll or move by line in the transcript or focused detail view. |
| `h` / `l` or `Left` / `Right` | Move left or right by column. |
| `0` / `^` / `$` | Jump to line start, first non-blank character, or line end. |
| `w` / `b` / `e` and `W` / `B` / `E` | Move forward or backward by word or WORD. |
| `g` / `G` | Jump to the top or bottom of the transcript. |
| `[` / `]` | Jump to the previous or next turn. |
| `PageUp` / `PageDown` | Move the cursor by one page. |
| `Enter` / `Space` | Open or focus an expandable detail block (`Exec`, `ExecResult`, `NativeTool`, or `UserShell`). Thinking blocks stay inline. On other lines in Navigate or Select mode, `Enter` copies to the clipboard. |
| `v` | Start visual selection in Select mode. |
| `y` | Copy the current line (Navigate) or selection (Select) to the system clipboard over OSC 52. This returns to Input mode without inserting text. |
| `i` | Return to Input mode from Navigate mode (no-op in Select mode). |
| `Tab` / `Esc` | Collapse a focused detail first, return from Select mode to Navigate mode, and return from Navigate mode to Input mode. |
| `Ctrl+C` | Jump straight from Navigate or Select mode to Input mode pinned to the latest output. |

### Slash commands

Typing `/` at the start of an empty prompt opens the slash-command completion menu. Move through candidates with `Up`, `Down`, `Tab`, or `Shift+Tab`. Press `Enter` to insert the selected command, then press `Enter` again to run it.

Typing `@` at the start of the prompt or after a space opens a file path menu for the workspace. Keep typing to narrow the list; the query matches path characters in order, so `@tm` finds `src/tui/mod.rs`. Move through candidates with `Up` or `Down`. `Tab` or `Enter` replaces the `@` token with the same `@` and the workspace-relative path, plus a trailing space. A path that contains a space is wrapped in double quotes, as in `@"foo with space.txt"`. `Esc` closes the menu and keeps the typed text. Ignored and hidden paths are not listed.

| Command | Action |
| --- | --- |
| `/help` | Show keybindings and slash commands. |
| `/clear` | Clear the visible transcript log. |
| `/compact` | Fold older conversation history into a summary. |
| `/debug` | Toggle resource diagnostics. |
| `/recall [query]` | Search session history and compacted turns. |
| `/new` | Start a new session. |
| `/resume` | Open the saved-session picker. |
| `/tree` | Open the session tree picker to roll back to an earlier turn. |
| `/session` | Show active session details. |
| `/model` | Open the model picker. |
| `/thinking` | Switch the thinking effort level. |
| `/service` | Switch the provider service tier. |
| `/policy` | Switch the shell approval mode for this session. |
| `/paths` | View and edit allowed external directories for file tools. |
| `/theme` | Switch the color scheme (`auto`, `light`, or `dark`) for this session. |
| `/job` or `/jobs` | Open the background dialog on shell jobs. |
| `/subagent` or `/subagents` | Open the background dialog on subagents. |
| `/timer` or `/timers` | Open the background dialog on pending wake-up timers, with each row naming the run that owns it. |
| `/todo` or `/todos` | Open the task checklist dialog to inspect items, change statuses, toggle compact display, or clear the list. |
| `/quit` or `/exit` | Exit Lofi. |

Inside the background dialog (`/job`, `/subagent`, and `/timer`), `x` stops the selected item and `X` stops all items on the active tab. Both keys work across all three tabs and ask you to press `y` or `Y` first.

## Configuration and paths

Lofi keeps user-edited configuration files separate from runtime state managed by the harness. At runtime, the configuration directory stays read-only, while Lofi creates subdirectories under the state directory on demand only when a session writes data. Read [Configuration](docs/configuration.md) for provider setup, Claude Code backends, context compaction, allowed paths, and shell policy rules.

| Path or variable | Purpose |
| --- | --- |
| `$XDG_CONFIG_HOME/lofi/config.toml` | Main configuration file (defaults to `~/.config/lofi/config.toml`). Override the file path with `$LOFI_CONFIG`. |
| `$XDG_CONFIG_HOME/lofi/policy.toml` | Shell approval rules and `[auto_mode]` configuration. Override the file path with `$LOFI_POLICY`. |
| `$XDG_CONFIG_HOME/lofi/AGENTS.md` | Global agent instructions loaded alongside workspace `AGENTS.md` files. |
| `$XDG_CONFIG_HOME/lofi/skills/` | Global skill directories loaded alongside workspace `.lofi/skills/` directories. |
| `$XDG_STATE_HOME/lofi/` | Session transcripts, workspace memory, directory grants, and discovery cache (defaults to `~/.local/state/lofi/`). Override the base state root with `$LOFI_STATE_HOME` so Lofi uses `$LOFI_STATE_HOME/lofi/`. |
| `LOFI__KEY` or `LOFI__SECTION__KEY` | Per-invocation TOML configuration override, such as `LOFI__DEFAULT_MODEL=claude/opus` or `LOFI__BASH__APPROVAL=ask`. |

## Acknowledgments

Lofi builds on ideas explored in three earlier coding-agent projects. Its single-tool TypeScript sandbox, branching session transcripts, and terminal workflow grow directly out of those designs:

- [pi](https://github.com/earendil-works/pi)
- [pi-fabric](https://github.com/monotykamary/pi-fabric)
- [pi-vcc](https://github.com/monotykamary/pi-vcc)
