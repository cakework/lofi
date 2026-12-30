# Configuration

Lofi reads model and runtime configuration from `$XDG_CONFIG_HOME/lofi/config.toml` (`~/.config/lofi/config.toml` by default) and shell rules from `policy.toml` in the same directory. To point Lofi at custom file paths, set `LOFI_CONFIG` or `LOFI_POLICY` in the environment. Unlike `XDG_CONFIG_HOME` and `XDG_STATE_HOME`, which ignore empty strings, Lofi does not ignore an empty `LOFI_CONFIG`, `LOFI_POLICY`, or `LOFI_STATE_HOME` value.

## File locations and runtime state

Runtime state lives under `$XDG_STATE_HOME/lofi/` (`~/.local/state/lofi/` by default) or under `$LOFI_STATE_HOME/lofi/` when `LOFI_STATE_HOME` is set. Lofi creates each state subdirectory on first write and leaves the configuration directory untouched. Workspace-scoped entries use a workspace key derived from the canonical workspace path:

```text
$XDG_STATE_HOME/lofi/
├── discovery.json                                 Remote model discovery cache
├── debug/<session-filename>                       TUI telemetry written when LOFI_DEBUG is set
├── logs/<session-id>/auto-mode.jsonl              Decision-gate log for a session
├── logs/<workspace-key>/auto-mode.jsonl           Decision-gate log for sessionless runs
├── sessions/<workspace-key>/<millis>_<uuid>.jsonl Session transcript (JSON Lines)
├── sessions/<workspace-key>/<session>.backend.json CLI backend resume checkpoint
├── sessions/mailbox-<session>.jsonl               Subagent mailbox messages
├── states/<workspace-key>/memory.md               Shared workspace memory notes
├── states/<workspace-key>/state.json              Saved external directory grants
└── tmp/<workspace-key>/<uuid>/                    Temporary directory exposed as lofi.tmpDir
```

### Instruction files and skills

At session startup, Lofi loads global instructions from `<config-dir>/AGENTS.md` when that file exists. It then walks from the nearest enclosing project root down to the workspace root and appends every `AGENTS.md` file along that path.

Reusable skills live in `<config-dir>/skills` as a global read-only root and in `<workspace>/.lofi/skills` as a workspace override. Each skill uses a directory containing a `SKILL.md` file, and workspace skills override global skills with the same name. File tools read both roots and any symlinked skill targets without prompting, and those targets stay read-only. Under `[auto_mode]`, shell reads targeting those skill paths receive pre-vetted read access.

## Quick start

Lofi runs against direct HTTP model providers, external CLI agent backends, or both in one configuration. HTTP providers execute inside the native Lofi agent loop. CLI backends delegate turn generation to an external CLI while Lofi manages the `exec` tool, transcript, compaction, and shell policy.

When `config.toml` is absent on disk, Lofi loads a built-in configuration. That default sets `[agent].thinking_level = "medium"` and registers OpenAI Responses, Anthropic Messages, and Google Generative AI. Export `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY` to activate those built-in providers. Creating `config.toml` replaces that built-in catalog. When `config.toml` is absent, `lofi models` skips loading `policy.toml`, whereas runtime sessions always load `policy.toml` if it exists.

Declare an HTTP provider and a CLI backend in `config.toml`:

```toml
default_model = "openai/gpt-4o"

[providers.openai]
api_type = "openai-completions"
env_name = "OPENAI_API_KEY"

[providers.openai.models]
gpt-4o = { name = "GPT-4o", supports_image = true, context_window = 128000 }

[backends.claude]
type = "claude-code"
model = "sonnet"
models = ["sonnet", "opus", "haiku"]
```

To use the Claude Code backend, install the `claude` CLI first. Next, sign in with `claude auth login`. List configured models, launch the TUI, or run a single prompt:

```sh
lofi models
lofi
lofi --backend claude --print "Describe this project"
lofi --model openai/gpt-4o --print "Describe this project"
```

## Model selection

Every model uses a qualified identifier in the form `<provider-or-backend>/<model-id>`, such as `openai/gpt-4o` or `claude/sonnet`. Provider names and backend names share one namespace, so collisions between `[providers.<name>]` and `[backends.<name>]` fail configuration loading. Lofi also reserves the backend name `"native"`.

To set a startup default, add `default_model` or `default_provider` before the first `[table]` header in `config.toml`:

```toml
default_model = "claude/sonnet"
```

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `default_model` | string | none | Qualified model selected at startup. Overrides `default_provider`. |
| `default_provider` | string | none | Provider or backend whose first available model is selected at startup. |

Interactive sessions and `--print` runs resolve providers lazily when a model opens, plus any `[auto_mode]` evaluator provider when `[auto_mode].enable = true`. In contrast, `lofi models` and `lofi policy calibrate` resolve every configured provider eagerly at startup. The `lofi models` command lists every configured model unfiltered, with unauthenticated providers and `systemone` decision models included.

Only the interactive `/model` picker hides `systemone` decision models and unavailable providers. A provider counts as available when `no_auth = true` or when `api_key` resolves to a non-empty string. It also counts as available when any header value in `headers` resolves to a non-empty string.

For a single run, `--model <name>/<id>` or `--backend <name>` overrides `config.toml`, and `/model` switches models live in the TUI. Without a startup default, Lofi selects the first available HTTP provider model in file order. If no HTTP model is available, it selects the first configured backend model (`model`, then `models`, or `default` when both are empty).

Model specs accept optional thinking and service-tier suffixes in the form `provider/id[:level][@tier]` (see [Thinking levels](#thinking-levels) and [Service tiers](#service-tiers)). When you reopen a session with `--continue` or `--resume <ID>`, interactive mode restores the saved model, thinking level, and service tier. Passing `--model` or `--backend` overrides those restored values. In contrast, `--print` opens the backend before loading the transcript, so `--print` does not restore the saved model. Switching between HTTP providers and CLI backends mid-session keeps conversation history, active jobs, subagents, directory grants, and shell policy intact.

## Value resolution and environment overrides

Provider `api_key`, `base_url`, and `headers`, along with model-level `base_url`, support dynamic value resolution from shell commands and environment variables. Unlike those strict fields, `env_name` names an environment variable directly and leaves the provider inactive when that variable is unset or empty. If a referenced variable is missing or a `!command` fails, strict fields fail startup with the provider and field name. An empty resolved string counts as unset.

| Form | Meaning |
| --- | --- |
| `!command` | Run `sh -c command` and use trimmed stdout. |
| `$VAR` or `${VAR}` | Expand an environment variable. |
| `$$` | Exact two-character string that resolves to literal `$`. |
| `$!` | Exact two-character string that resolves to literal `!`. |
| Any other string | Literal value as written. |

Only the exact strings `"$$"` and `"$!"` unescape to `"$"` and `"!"`. Any longer string starting with `$$` stays verbatim (for example, `"$$5"` stays `"$$5"`). In contrast, `"$5"` fails as an unset variable named `5`:

```toml
[providers.example]
api_type = "openai-completions"
api_key = "!pass show services/example/api-key"

[providers.example.headers]
x-organization = "$EXAMPLE_ORGANIZATION"
```

### Credential command limits

When a field uses `!command`, the `[credential]` table caps execution time and captured stdout (fixed at `65536` bytes, or 64 KiB). If the command exceeds `timeout_ms`, exceeds 64 KiB of stdout, or exits non-zero, Lofi kills its process group and fails startup:

```toml
[credential]
timeout_ms = 30000
```

### Environment variables and CLI overrides

To override any key in `config.toml` or `policy.toml` for one run, export `LOFI__SECTION__KEY=VALUE`. Double underscores step into nested tables, keys map to lowercase, and values parse as TOML literals before falling back to strings:

```sh
LOFI__DEFAULT_MODEL=claude/opus lofi
LOFI__RETRY__MAX_RETRIES=0 lofi
```

You can also pass `-e` or `--env` on the command line to inject environment variables into configuration resolution and `lofi.bash` child processes. Passing bare `-e NAME` copies that variable from the parent shell and fails startup if it is unset. Passing `-e NAME=VALUE` sets an explicit value. Regardless of `[bash].strip_env`, Lofi redacts every `-e` value from captured bash output:

```sh
lofi -e EXAMPLE_API_KEY -e EXAMPLE_BASE_URL="https://api.example.com"
```

| Environment variable | Purpose |
| --- | --- |
| `LOFI_CONFIG` | Custom path to `config.toml`. Empty string is not ignored. |
| `LOFI_POLICY` | Custom path to `policy.toml`. Empty string is not ignored. |
| `LOFI_STATE_HOME` | Custom parent directory for runtime state (`$LOFI_STATE_HOME/lofi/`). Empty string is not ignored. |
| `LOFI_DEBUG` | When set, writes TUI telemetry to `<state-dir>/debug/<session-filename>`. |
| `RUST_LOG` | Standard tracing filter that controls Lofi log verbosity. |

## Providers

Each `[providers.<name>]` table configures authentication, HTTP wire protocol, timeouts, pricing rules, and models. Four protocols serve chat turns (`openai-completions`, `openai-responses`, `anthropic-messages`, and `google-generative-ai`), and each also accepts a snake_case alias (`openai_completions`, `openai_responses`, `anthropic_messages`, and `google_generative_ai`). The fifth protocol, `systemone`, serves typed `[auto_mode]` decision queries rather than chat turns.

### Provider fields

Most providers need only `api_type` and credentials because other fields inherit protocol defaults. For network resilience, `response_start_timeout_ms` bounds connection setup and HTTP headers. Alongside it, `body_idle_timeout_ms` bounds stalls between streamed chunks on parent and subagent turns.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `api_type` | string | `openai-completions` | Default wire protocol for models on this provider. |
| `base_url` | string | protocol host | Host root URL to which Lofi appends the protocol endpoint path. Supports value resolution. |
| `api_key` | string | none | API key or value-resolution expression. Overrides `env_name`. |
| `env_name` | string | none | Environment variable holding the API key. |
| `headers` | table | none | Extra HTTP headers. Values support value resolution. |
| `no_auth` | boolean | `false` | Allow requests without an API key or auth header. |
| `response_start_timeout_ms` | positive integer | `90000` | Maximum wait in milliseconds for connection setup and HTTP response headers. |
| `body_idle_timeout_ms` | positive integer | `300000` | Maximum wait in milliseconds between response body chunks before failing as a retryable timeout. |
| `thinking_level` | string | inherited | Provider-level default thinking level. |
| `thinking_levels` | string array | empty | Default supported thinking levels for `auto_models` entries only (not inherited by static models). |
| `service_tier` | string | inherited | Provider-level default service tier. |
| `service_tiers` | string array | empty | Default supported service tiers for `auto_models` and static models with empty `service_tiers`. |
| `pricing_convention` | string | `per_token` | Unit for discovered prices: `per_token` or `per_million`. |
| `pricing_field_mappings` | table | standard `pricing.*` | Dot paths for discovered input, output, cache, and per-request prices. |
| `max_tokens` | integer | none | Default maximum output tokens per response for models on this provider that do not set a model-level or `api_types`-level override. |
| `api_types` | table | empty | Per-protocol endpoint paths, pricing overrides, and default `max_tokens` on a multi-protocol host. |
| `auto_models` | table | none | Remote `/models` discovery configuration. |
| `auto_continue` | table | inherited | Provider-level `lost_tool_call`, `intent`, and `byte_cap` overrides. |

| `api_type` | Default host | Default path |
| --- | --- | --- |
| `openai-completions` | `https://api.openai.com` | `/v1/chat/completions` |
| `openai-responses` | `https://api.openai.com` | `/v1/responses` |
| `anthropic-messages` | `https://api.anthropic.com` | `/v1/messages` |
| `google-generative-ai` | `https://generativelanguage.googleapis.com` | `/v1beta` |
| `systemone` | `https://api.typesafe.ai` | `/v1/systemone` |

### Endpoint routing with `api_types`

On a provider table, `base_url` sets a host root to which Lofi appends the protocol path. On a static model, `base_url` sets a full endpoint URL directly. When one proxy host serves multiple protocols under custom paths, add `[providers.<name>.api_types.<protocol>]` tables. Any entry that omits `path` keeps the default protocol path:

```toml
[providers.proxy]
base_url = "https://proxy.example.com"
api_type = "openai-completions"
api_key = "$PROXY_API_KEY"

[providers.proxy.api_types."openai-responses"]
path = "/v1/responses"

[providers.proxy.api_types."anthropic-messages"]
path = "/v1/messages"
max_tokens = 128000

[providers.proxy.models]
chat = { api_type = "openai-completions" }
reasoner = { api_type = "openai-responses", reasoning = true }
claude = { api_type = "anthropic-messages" }
```

### Static models

Static models live as keys under `[providers.<name>.models]`. When defaults suffice, use an empty inline table (`{}`). Quote keys that contain dots or colons. All static token rates are in USD per million tokens. On `anthropic-messages`, omitted `max_tokens` defaults to `4096` when thinking is `off` and `128000` when thinking is enabled (clipped to remaining `context_window` headroom when known), and Lofi adds ephemeral prompt-cache breakpoints automatically. On `google-generative-ai` and compatible proxies, Lofi preserves thought signatures automatically for replay.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | model key | Display name shown in pickers and headers. |
| `api_type` | string | provider `api_type` | Per-model wire protocol override. |
| `reasoning` | boolean | `false` | Whether the model produces reasoning blocks. |
| `supports_image` | boolean | `false` | Whether the model accepts image attachments. |
| `context_window` | integer | none | Context window size in tokens. |
| `max_tokens` | integer | inherited (`4096` off / `128000` thinking on Anthropic) | Maximum output tokens per response. Inherits from `[providers.<name>.api_types.<protocol>]` and `[providers.<name>]`. |
| `thinking_level` | string | inherited | Default thinking level for this model. |
| `thinking_levels` | string array | empty | Thinking levels supported by this model. |
| `service_tier` | string | inherited | Default service tier for this model. |
| `service_tiers` | string array | inherited from provider | Service tiers supported by this model. |
| `base_url` | string | derived from provider | Full endpoint URL override for this model. Supports value resolution. |
| `input_price` | number | none | USD per million input tokens. |
| `output_price` | number | none | USD per million output tokens. |
| `cache_read_price` | number | `input_price` | USD per million cache-read tokens. |
| `cache_write_price` | number | `input_price` | USD per million cache-write tokens. |
| `per_request_price` | number | none | Flat USD charge added per HTTP request. |
| `auto_continue` | table | inherited | Model-level `lost_tool_call`, `intent`, and `byte_cap` overrides. |

Combine local servers, Anthropic Messages, and Google Generative AI in one `config.toml`:

```toml
[providers.local]
base_url = "http://127.0.0.1:8000"
api_type = "openai-completions"
no_auth = true

[providers.local.models]
"local-model" = {}

[providers.anthropic]
api_type = "anthropic-messages"
api_key = "$ANTHROPIC_API_KEY"

[providers.anthropic.models."claude-opus-4"]
name = "Claude Opus 4"
reasoning = true
max_tokens = 8192
input_price = 15.0
output_price = 75.0

[providers.google]
api_type = "google-generative-ai"
api_key = "$GEMINI_API_KEY"

[providers.google.models."gemini-2.5-flash"]
reasoning = true
supports_image = true
thinking_levels = ["low", "medium", "high"]
```

### Remote model discovery

Enabling `[providers.<name>.auto_models]` fetches an OpenAI-style model list when that provider is resolved and merges entries with `[providers.<name>.models]`. When an identifier appears in both sources, static fields override discovered fields while omitted static fields keep discovered values. Lofi caches fetched catalogs in `$XDG_STATE_HOME/lofi/discovery.json` and reuses stale cache entries if a later fetch fails. A discovered entry stores no endpoint: Lofi builds each model's endpoint from the provider `base_url` and the model's `api_type`, so a `base_url` change applies on the next launch without a refetch. During discovery, Lofi also inspects `supported_parameters` on each remote model. It sets `reasoning = true` when `"reasoning"` appears and `supports_image = true` when `"image"` appears.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | boolean | `false` | Fetch remote models when this provider loads. |
| `models_url` | string | derived `/models` URL | Complete URL of the remote model list endpoint. |
| `path` | string | `data` | Dot path to the model array inside the JSON response. |
| `exclude` | string array | empty | Regular expressions matched against remote model ids. Anchor with `^` and `$` to exclude one id. Static models are never filtered. |
| `auth` | boolean | `true` | Send provider authentication headers on the discovery request. |
| `ttl_seconds` | integer | `300` | Cache freshness lifetime in seconds. |
| `api_type_field` | string | none | Dot path to a JSON string or string array of remote protocol names mapped through `api_type_mappings`. Unmapped values fall back to provider `api_type`. |
| `api_type_mappings` | table | empty | Map from remote protocol strings read by `api_type_field` to Lofi `api_type` names. |
| `field_mappings` | table | empty | Dot-path overrides for remote metadata fields: `name`, `context_window`, and `max_tokens`. |
| `thinking_level` | string | inherited | Default thinking level assigned to discovered models. |
| `thinking_levels` | string array | inherited from provider | Supported thinking levels assigned to discovered models. |
| `service_tier` | string | inherited | Default service tier assigned to discovered models. |
| `service_tiers` | string array | inherited from provider | Supported service tiers assigned to discovered models. |

Excluded identifiers stay in `discovery.json`, so removing a pattern from `exclude` restores those models on the next launch without refetching:

```toml
[providers.proxy.auto_models]
enabled = true
path = "data"
exclude = ["^text-embedding-", "^tts-"]
auth = true
ttl_seconds = 300
api_type_field = "supported_apis"
thinking_levels = ["low", "medium", "high"]
thinking_level = "medium"

[providers.proxy.auto_models.api_type_mappings]
chat_completions = "openai-completions"
responses = "openai-responses"
messages = "anthropic-messages"

[providers.proxy.auto_models.field_mappings]
name = "name"
context_window = "context_length"
max_tokens = "top_provider.max_completion_tokens"
```

### Discovery pricing

During discovery, Lofi reads prices from each remote model object using dot-path mappings and interprets token rates with `pricing_convention` (`per_token` or `per_million`). When `[providers.<name>.pricing_field_mappings]` is absent, Lofi uses the four default `pricing.*` token paths shown below with `per_request` unset. Defining `pricing_field_mappings` replaces that whole default table and clears omitted fields to unset. As a result, partial overrides must list every field to keep. Per-protocol tables under `[providers.<name>.api_types.<protocol>.pricing_field_mappings]` override the provider mapping for that protocol:

```toml
[providers.proxy]
pricing_convention = "per_token"

[providers.proxy.pricing_field_mappings]
input = "pricing.prompt"
output = "pricing.completion"
cache_read = "pricing.input_cache_read"
cache_write = "pricing.input_cache_write"
per_request = "pricing.request"

[providers.proxy.api_types."openai-responses".pricing_field_mappings]
input = "responses_pricing.input"
output = "responses_pricing.output"
```

## Agent backends

Each `[backends.<name>]` table registers an external CLI agent and the model aliases it exposes. The supported backend `type` is `claude-code`, and the backend name `"native"` is reserved. Switching model aliases within a backend takes effect on the next turn without resetting the session.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `type` | string | required | Backend driver name (`claude-code`). |
| `command` | string | `claude` | Executable name on `PATH` or absolute path to the binary. |
| `model` | string | none | Default model alias for this backend, also added to the model list. |
| `models` | string array | empty | Additional model aliases exposed in `lofi models` and `/model`. |
| `context_window` | integer | `200000` | Initial context window in tokens until the child reports its own window. |
| `frame_idle_timeout_ms` | positive integer | `7200000` | Maximum idle gap in milliseconds between child frames before Lofi stops the child and fails the turn. |
| `thinking_level` | string | inherited | Default thinking level for this backend when no `:level` suffix is given. Overrides `[agent].thinking_level`. |
| `auto_continue` | table | inherited | Per-backend overrides for `[agent.auto_continue]` (`lost_tool_call`, `intent`, and `byte_cap`). |

### Claude Code sessions

Lofi spawns Claude Code in streaming print mode connected to `lofi mcp serve`. To keep tool calls inside Lofi, the child disables built-in Claude tools, slash commands, hooks, Chrome integration, and local Claude configuration. Managed enterprise Claude policies still apply to that child process. At startup, the child must send an `init` frame within 30 seconds that reports only the `exec` tool and the Lofi MCP server. If that frame reports any other tool or server, Lofi aborts the turn with an error naming it. Once `init` succeeds, the turn runs without a total duration limit while frames arrive within `frame_idle_timeout_ms`.

Lofi owns the authoritative transcript and tracks the external Claude session checkpoint in `<session>.backend.json`. Unseen items such as `!` shell output transfer on the next turn as deltas. If you cancel a turn, Lofi stops the child process group and preserves `<session>.backend.json` for reuse. In contrast, failed turns and mid-turn stops remove `<session>.backend.json` so the next turn starts a fresh child seeded with transferred history. Running `/compact` or changing the system prompt also starts a fresh child from compacted history.

Compaction stays under Lofi control because Lofi passes `--autocompact 1000000` to disable Claude Code compaction and triggers Lofi compaction on context pressure instead. If you pass `--no-session`, Lofi skips its own transcript while Claude Code still writes its local session file. For thinking effort, `/thinking` and `:level` map `low`, `medium`, `high`, `xhigh`, and `max` onto `--effort`, whereas `off` omits the flag. Shell approval in `[auto_mode]` and `lofi.subagent` work the same way across HTTP providers and CLI backends. A subagent targeting a CLI backend must choose its `model`, an entry in `models`, or `default`.

## Thinking levels

You can configure a default `thinking_level` under `[agent]`, per provider, per static model, per `auto_models` block, or per CLI backend. `[agent].thinking_level` applies to both HTTP models and CLI backends. Valid values are `off`, `low`, `medium`, `high`, `xhigh`, `max`, or any non-empty custom string. Every non-`off` level chosen for an HTTP model must appear in its `thinking_levels` list.

When `thinking_level` is unset everywhere, HTTP models default to `medium`. That default falls back to `off` when the model `thinking_levels` list is empty, and fails startup if `thinking_levels` is non-empty without `medium`. In contrast, CLI backends default to `off` when `thinking_level` is unset everywhere. Unlike `service_tiers`, `[providers.<name>].thinking_levels` populates `auto_models` entries only, and static models do not inherit it.

Precedence runs from model or backend, to provider, to `[agent]`. For one run, `--model openai/o3:high` overrides configuration files, and `/thinking` changes the level live in the TUI:

```toml
[agent]
thinking_level = "medium"

[providers.openai]
api_type = "openai-responses"
api_key = "$OPENAI_API_KEY"
thinking_level = "high"

[providers.openai.models]
o3 = { reasoning = true, thinking_level = "medium", thinking_levels = ["low", "medium", "high"] }
```

## Service tiers

Service tiers select the request priority class (`auto`, `flex`, `priority`, or custom provider strings), and `/service` switches tiers live in the TUI. Lofi sends `service_tier` only on OpenAI wire protocols (`openai-completions` and `openai-responses`). Anthropic and Google requests ignore `service_tier`, and CLI backends reject any value other than `auto`. Selecting `auto` leaves the provider default untouched, while other values travel verbatim in the request body.

Static models with an empty `service_tiers` list inherit both `service_tiers` and `service_tier` from `[providers.<name>]`. If a static model declares its own `service_tiers` list without setting `service_tier`, it skips `[providers.<name>].service_tier` and falls back directly to `[agent].service_tier`. At runtime, `--model openai/o3:high@flex` overrides all configured defaults when that tier appears in `service_tiers`:

```toml
[agent]
service_tier = "flex"

[providers.openai]
api_type = "openai-responses"
api_key = "$OPENAI_API_KEY"
service_tier = "priority"

[providers.openai.models]
o3 = { reasoning = true, thinking_levels = ["low", "medium", "high"], service_tier = "flex", service_tiers = ["flex", "priority"] }
```

## Automatic turn continuation

The `auto_continue` table controls automatic recovery when a model stops mid-task. Lofi merges these booleans field by field from built-in defaults, to `[agent.auto_continue]`, to `[providers.<name>.auto_continue]` or `[backends.<name>.auto_continue]`, and finally to `[providers.<name>.models.<id>.auto_continue]`. `lost_tool_call`, `intent`, max-tokens recovery, and thinking-only recovery run on both HTTP providers and CLI backends. Only `byte_cap` is native-HTTP-only and enforces the 1 MiB reply budget (`1048576` bytes plus 64 bytes per event). Across all triggers, Lofi allows one automatic continuation per user turn and records that prompt as a `notice` message.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `lost_tool_call` | boolean | `true` | Recover when a turn reports a tool-use stop reason without emitting a tool call. Runs on HTTP and CLI backends. |
| `intent` | boolean | `false` | Recover when a clean stop ends with a short paragraph announcing an immediate tool action. Runs on HTTP and CLI backends. |
| `byte_cap` | boolean | `true` | Continue once when a native HTTP streamed round hits the 1 MiB reply budget (`1048576` bytes plus 64 bytes per event). |

```toml
[agent.auto_continue]
lost_tool_call = true
intent = false
byte_cap = true

[providers.example.auto_continue]
intent = true

[backends.claude.auto_continue]
lost_tool_call = false
```

## Compaction

The `[compaction]` section governs context-window compaction across interactive sessions, `--print` runs, and subagents on both HTTP providers and CLI backends. Run `/compact` in the TUI to trigger the same pass manually:

```toml
[compaction]
reserved_context_tokens = 20000
min_messages_between_hard_compacts = 6

[compaction.auto]
enable = true
max_context_tokens = 150000
context_ratio = 0.75

[compaction.edit]
enabled = true
keep_results = 6
keep_thinking = 2
keep_calls = 6
```

### Hard compaction

To keep headroom for output, `reserved_context_tokens` (default `20000`) reserves tokens at the top of `context_window`, clamped to 25 percent of the window. Lofi measures fill as `input + output + cache_read + cache_write` tokens. When a round crosses `context_window - reserved_context_tokens`, Lofi pauses the turn, summarizes older messages, and resumes from the compacted context. To stop repeat loops, `min_messages_between_hard_compacts` (default `6`) requires six new assistant messages before another hard compaction. If the limit trips sooner, Lofi fails the turn.

### Soft compaction

Unlike hard compaction, `[compaction.auto]` runs after an active turn settles. If both `max_context_tokens` and `context_ratio` are set, the lower token threshold wins. When neither threshold is set, Lofi runs hard compaction only. Ephemeral `--print` runs (without `--session`, `--continue`, or `--resume`) skip soft compaction when the turn settles.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enable` | boolean | `true` | Enable soft compaction when at least one soft threshold is set. |
| `max_context_tokens` | integer | none | Soft threshold in absolute tokens. |
| `context_ratio` | number | none | Soft threshold as a fraction of `context_window` (for example, `0.75`). |

### Tiered tail retention

During compaction, `[compaction.edit]` trims heavy payloads inside the recent messages kept verbatim after the summary. Tool results and `exec` code blocks beyond these counts become event-id stubs that the model can reload with `lofi.result(eventId)`. Lofi drops older thinking blocks while keeping assistant prose intact.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | boolean | `true` | Trim older tool calls, tool results, and thinking blocks in the kept tail. |
| `keep_results` | integer | `6` | Number of recent tool-result blocks kept verbatim. |
| `keep_thinking` | integer | `2` | Number of recent thinking blocks kept verbatim. |
| `keep_calls` | integer | `6` | Number of recent `exec` code blocks kept verbatim. |

### Workspace memory

Every workspace shares persistent notes at `$XDG_STATE_HOME/lofi/states/<workspace-key>/memory.md` with no `config.toml` entry required. On first write, Lofi creates the parent directory (`0700`) and file (`0600`). Inside `exec`, `lofi.memory()` returns the text and path so `lofi.write` or `lofi.edit` can update it without prompting. Compaction embeds `memory.md` in the handoff summary under `Workspace Memory`, clipped to 3000 characters. Because concurrent sessions share this file without locking, rewrite it concisely instead of appending forever.

## Bash environment

The `[bash]` table controls environment variables passed to `lofi.bash` and `lofi.jobSpawn` child processes and the initial shell approval mode. Precedence runs from `pass_env`, to CLI `-e` flags, to `env_file`, so `env_file` overrides both `-e` and `pass_env`. Lofi replaces values from `pass_env`, `-e` (regardless of `strip_env`), or `env_file` with `[redacted]` in captured output. Keep `env_file` outside the workspace root so file tools cannot read raw secrets. If `env_file` points to a missing file, Lofi ignores it silently:

```toml
[bash]
strip_env = true
pass_env = ["GITHUB_TOKEN"]
env_file = "~/.config/lofi/secrets.env"
approval = "ask"
```

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `strip_env` | boolean | `true` | Reset the child environment to `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `TZ`, `TMPDIR`, `LANG`, and `LC_*` plus explicit injections. Setting `false` exposes the full parent environment. |
| `pass_env` | string array | empty | Parent environment variable names copied into the child and redacted in captured output. |
| `env_file` | path | none | `KEY=VALUE` file (`~` expanded) loaded into the child and redacted in output. Ignored silently if missing. |
| `approval` | string | unset | Initial mode: `ask` (alias `ask-manual`), `ask-auto`, `allow-all`, or `deny` (alias `deny-all`). Unset defaults to `ask`, or `ask-auto` when `[auto_mode].enable = true`. |

For a single print run, `--approval` overrides `[bash].approval`, and `/policy` changes the mode live in an interactive session. At exit, `--print` records policy-blocked commands in `--summary` as `refused_commands` (including subagent refusals) and prints non-zero counts to stderr. That count omits steering refusals and approval waits cut short by a call deadline.

## UI theme

The `[ui]` table chooses the initial color theme (`auto`, `light`, or `dark`), and `/theme` switches it live during a session. When `theme = "auto"`, Lofi enables terminal mode 2031 notifications and queries CSI 997 and OSC 11 at startup and on focus gain. CSI 997 replies take priority over OSC 11 luminance, and Lofi falls back to `dark` when neither query returns an answer:

```toml
[ui]
theme = "auto"
```

## Truncation and images

`[truncate]` caps inline output for `lofi.read` (head-truncated with paging) and foreground `lofi.bash` (tail-truncated with a temporary log path). Alongside text caps, `[image]` downscales images from `lofi.read` to fit `max_width` and `max_height` with aspect ratio intact. It then lowers JPEG quality until the payload fits `max_bytes`. Lofi sends image blocks only when the active model sets `supports_image = true`, and omits them with a warning on text-only models:

```toml
[truncate]
max_lines = 2000
max_bytes = 51200

[image]
max_width = 2000
max_height = 2000
max_bytes = 1048576
```

| Table and field | Type | Default | Description |
| --- | --- | --- | --- |
| `truncate.max_lines` | integer | `2000` | Maximum lines returned inline by `lofi.read` or `lofi.bash`. |
| `truncate.max_bytes` | integer | `51200` | Maximum bytes (50 KiB) returned inline before truncating. |
| `image.max_width` | integer | `2000` | Maximum downscaled image width in pixels. |
| `image.max_height` | integer | `2000` | Maximum downscaled image height in pixels. |
| `image.max_bytes` | integer | `1048576` | Maximum re-encoded JPEG payload size in bytes (1 MiB). |

## Retries

The `[retry]` table configures exponential backoff for native HTTP provider turns, whereas disconnected CLI backend turns stop and resume on the next turn. Lofi retries HTTP `408`, `409`, `425`, `429`, and `5xx` responses, overload events, transport errors, `response_start_timeout_ms`, and `body_idle_timeout_ms`. Authentication failures, billing or quota rejections, and context overflows fail immediately without retrying:

```toml
[retry]
max_retries = 10
base_delay_ms = 2000
max_delay_ms = 60000
```

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `max_retries` | integer | `10` | Maximum retry attempts after the initial request (`0` disables retries). |
| `base_delay_ms` | integer | `2000` | Initial backoff delay in milliseconds before retry one. |
| `max_delay_ms` | integer | `60000` | Maximum backoff delay ceiling in milliseconds per retry. |

## Workspace directories

Built-in file tools (`read`, `ls`, `find`, `grep`, `write`, `edit`, and `patch`) resolve relative paths inside the workspace root and reject `..` escapes. Outside the workspace, read-only tools allow `lofi.tmpDir` and skill directories automatically, while write tools allow only `lofi.tmpDir` automatically. These grants govern file tools only, whereas `lofi.bash` runs on the host under `policy.toml`.

When a file tool targets an unapproved external path, Lofi prompts to grant either the enclosing project root or that directory alone. To detect the project root below `$HOME`, Lofi prioritizes standard VCS markers over standard build and project manifests. Read operations request `read` access, write operations request `write` access, and writing inside a `read` grant prompts to widen it. Accepted grants persist per workspace in `$XDG_STATE_HOME/lofi/states/<workspace-key>/state.json`, while declined requests prompt again if retried.

### Allowed paths

Add `[[permissions]]` entries to `config.toml` to pre-approve external directories across every workspace. Omitting `access` defaults to `read`, `~` expands to `$HOME`, and paths that do not exist yet resolve through their deepest existing ancestor. Multiple grants combine additively so `write` wins over `read`. Open `/paths` in the TUI to inspect all roots. Press `Space`, `Enter`, or `t` to toggle workspace grant access. Press `d`, `D`, `x`, or `X` to remove a workspace grant:

```toml
[[permissions]]
path = "/nix/store"
access = "read"

[[permissions]]
path = "~/notes"
access = "write"
```

## Shell policy

Shell approval rules live in `policy.toml` alongside `config.toml`. Before running `lofi.bash` or `lofi.jobSpawn`, Lofi parses pipelines, subshells, wrappers, redirects, and heredocs, then matches each segment against `deny`, `ask`, and `allow` rules. Unmatched commands fail closed to `ask` because `sh -c` runs unsandboxed on the host. Built-in universal denials always block `sudo`, `doas`, `kill`, `killall`, `pkill`, and shell backgrounding (`&`, `nohup`, `setsid`, and `disown`). They also block `find` targeting `/`, `/nix`, `/home`, `/etc`, `/var`, `/usr`, `/proc`, or `/sys`.

When you set `yolo = true`, Lofi skips prompts for `ask` and unmatched commands while still enforcing `deny` rules. A `policy.toml` that sets the removed top-level `mode` key fails startup so older preset files never drop approvals silently. Run `lofi policy explain <COMMAND>` to inspect how rules evaluate a command without executing it.

### Custom rules

Custom `[[allow]]`, `[[ask]]`, and `[[deny]]` tables layer on top of built-in denials. Matching a custom `[[ask]]` rule reserves that decision for the user so `[auto_mode]` never auto-approves it. Lofi strips leading `NAME=value` environment assignments before `[[deny]]` and `[[steer]]` rules match, whereas `[[allow]]` and `[[ask]]` keep them:

```toml
[[allow]]
match = "my-tool"
mode = "prefix"

[[ask]]
match = "git commit"
mode = "prefix"

[[deny]]
match = "curl"
mode = "prefix"

[[deny]]
match = "git:--force"
mode = "args"
```

| `mode` | Behavior |
| --- | --- |
| `exact` | Match the entire normalized command string. |
| `prefix` | Match the start of the command on a token boundary. |
| `substring` | Match a contiguous token sequence anywhere in the command. |
| `args` | Match `prefix:arg1 arg2` (command prefix plus all listed argument tokens anywhere after it) or wildcard `*:arg` (argument tokens on any command). |

`whole`, `pipe`, and `redirect` apply to `[[steer]]` rules only, and the loader rejects them in `[[allow]]`, `[[ask]]`, and `[[deny]]` rules.

### Steering rules

A `[[steer]]` table refuses a command and names the preferred tool instead. It uses the same `match` and `mode` syntax as approval rules, with three modes of its own (see below), unwraps command wrappers, and strips leading `NAME=value` assignments before matching. An optional `tools` list names the calls the rule refuses: `["bash"]`, `["jobSpawn"]`, or both when the list is absent.

```toml
[[steer]]
match = "git"
mode = "prefix"
hint = "Use jj instead: jj status, jj diff -s, jj commit."
tools = ["bash"]
```

Lofi formats a command refusal as `Steering: {hint}` followed by `Set steer: false to run this command.` on the next line. Precedence runs `deny` over `steer`, and `steer` over `allow` and `ask`, with the first matching `[[steer]]` rule in file order reported.

Three modes read the shape of the line instead of its words. `whole` matches when the whole line is one invocation of the program `match` names, with any arguments and no operator, redirect, or group. `pipe` matches when a pipeline's last stage starts with `match`. `redirect` matches when the command writes by redirect to a file that nothing else in the command reads, and needs no `match`. These modes work in `[[steer]]` rules only.

Lofi ships a predefined list of steering rules, written as the same entries:

| `match` | `mode` | Refuses |
| --- | --- | --- |
| `sleep` | `whole` | A foreground `sleep` call that is the whole command. |
| `claude`, `codex` | `prefix` | The `claude` or `codex` CLI as the command. |
| `head`, `tail`, `grep`, `sed -n` | `pipe` | A pipeline whose last stage is that output filter. |
| `redirect` | `redirect` | A job that redirects its output to a file nothing else in the command reads. |

A rule is known by its `match`, or by its `mode` when it has no `match`, as the `redirect` rule does. An entry with the `match` of a shipped rule replaces that rule, and `enabled = false` on an entry with that `match` turns the rule off:

```toml
[[steer]]
match = "sleep"
enabled = false
```

The `sleep` rule covers `lofi.bash` alone, because a job outlives the turn. Configured rules and shipped rules form one ordered list: the rules `[[steer]]` entries define, in file order, then the shipped rules no entry replaces or turns off, and the first match decides. Passing `steer: false` disables steering while keeping `allow`, `ask`, and `deny` active. `lofi policy explain` prints the message each tool returns for a steered command.

Configuration loading fails if `hint` is empty or repeats `steer: false`, if a rule has no `mode` or a `match` its mode needs, if two entries define one rule, or if `enabled = false` names no rule. The refusal text is fixed per rule, so a hint names the tool to use instead of the text that matched.

### Explaining a decision

`lofi policy explain <COMMAND>` shows what each tool does with a command, why, and the text the agent gets back. It never runs the command.

The output reads from the top down:

- The first line is the command, after a `$` prompt.
- `Tokens` lists the tokens the parser reads, in source order, numbered, with the role each one plays in parentheses: `program`, `arg`, `assignment`, `keyword`, `operator`, `redirect`, or `group`. A group indents the tokens inside it.
- `Policy evaluation` lists each command the policy extracted, then `->`, then its outcome: `allow`, `ask`, `deny`, `wrapper`, or `no rule`. A redirect and a heredoc sit under the command that owns them. An unmatched command fails closed to `ask`, unless a wrapper rule covers it. The section is left out when no rule or policy check decided the command.
- A section follows for `lofi.bash` and a section for `lofi.jobSpawn`, in that order. Each section states its own outcome on its first line: `✓ allow`, `? ask`, `✗ deny`, or `✗ steer`. A steering refusal that `steer: false` cancels carries `(overridable)`. The lines after `▌` are the message for that outcome: the exact text the tool returns to the agent for a `steer` or a `deny`, the reason that prompts the user for an `ask`, and the note for an allowed call that needs one.

```text
$ sleep 5

Tokens:
1. sleep (program)
2. 5 (arg)

Policy evaluation:
✓ sleep 5 -> allow

lofi.bash: ✗ steer (overridable)
▌ Steering: this command is a foreground sleep. For a short wait use lofi.sleep(5). ...
▌ Set steer: false to run this command.

lofi.jobSpawn: ✓ allow
▌ steering rule `sleep` covers lofi.bash only
``` 

Long text wraps to the terminal width, up to 100 columns. The output uses color when stdout is a terminal, unless `NO_COLOR` is set. Color never carries a meaning alone: every verdict has a glyph and a word.

### Command wrappers

Before matching rules, the parser unwraps commands launched through `sh -c`, `sudo`, `env`, `xargs`, `docker`, and `podman`. Register custom project wrappers under `[[wrappers]]` to extend that list:

```toml
[[wrappers]]
name = "project-shell"
kind = "shell_c"
```

| `kind` | Extracted inner command |
| --- | --- |
| `shell_c` | Command string argument immediately after `-c`. |
| `utility_operand` | First non-option operand and all trailing arguments. |
| `env` | Command after flags and `KEY=VALUE` assignments. |
| `xargs` | Target utility operand and its trailing arguments. |
| `docker_run` | Container command after `run`, `exec`, or `create` (Docker and Podman style). |

### Redirects and heredocs

Output redirects and heredocs evaluate separately from command rules and both default to `ask`. Redirects targeting paths listed in `safe_targets` (default `[]`) skip the redirect action, and `allow_fd_dup = true` permits descriptor duplications such as `2>&1`:

```toml
[redirects]
action = "ask" # allow | ask | deny
safe_targets = [] # for example, ["/dev/null"]
allow_fd_dup = false

[heredocs]
action = "ask" # allow | ask | deny
```

### Automatic approval

Enabling `[auto_mode]` in `policy.toml` sends commands that normally prompt (except custom `[[ask]]` matches) to an evaluator model first. The evaluator never denies commands outright: `low` runs immediately, `confirm` opens the approval prompt, and `block` opens the prompt with the warning attached. Any network error, timeout, or malformed response falls back safely to the user prompt:

```toml
[auto_mode]
enable = true
model = "openai/gpt-4o-mini"
# decision_model = "example/small-model"
# max_tokens = 1024
# timeout_ms = 30000
# approval_timeout_ms = 120000

# [auto_mode.decision]
# known = 0.30
# destructive = 0.50
# exposure = 0.50
# authorized = 0.75
# wide_scope_mass = 0.40
```

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `enable` | boolean | `false` | Enable automatic shell approval evaluation. |
| `model` | string | required unless `decision_model` is set | Qualified chat model or CLI backend model query (`provider/id` or legacy `provider` + `model`). |
| `decision_model` | string | none | Qualified `systemone` decision model (`provider/id`). Rejects `:level` and `@tier` suffixes. |
| `max_tokens` | integer | model default | Output token limit for the chat evaluator stage. |
| `timeout_ms` | integer | `30000` | Per-stage evaluation deadline in milliseconds before falling back to the user prompt. Values over `300000` fail startup (`0` is accepted). |
| `approval_timeout_ms` | integer | `120000` | Milliseconds before an unanswered escalated prompt or custom `[[ask]]` prompt auto-denies (`0` disables). Applies to custom `[[ask]]` only when `enable = true`. |
| `decision.known` | number | calibrated | Minimum probability that the decision model recognizes the command utilities. |
| `decision.destructive` | number | calibrated | Maximum destructiveness score allowed by the decision gate. |
| `decision.exposure` | number | calibrated | Maximum secret-exposure or remote-code risk allowed by the decision gate. |
| `decision.authorized` | number | calibrated | Minimum user-authorization probability required when scope requires authorization. |
| `decision.wide_scope_mass` | number | calibrated | Maximum wide-scope probability mass allowed without explicit user authorization. |

#### Evaluation boundaries and context

Under `[auto_mode]`, local reads, read-only network calls, read-only `ssh`, and writes inside temporary directories qualify as `low`. Deletes also qualify as `low` when every resolved target stays inside temporary directories outside caches. Privilege escalation, writes outside the workspace, uploads, and reading credential files always escalate to a user prompt.

To judge authorization, the evaluator reads the command, workspace root, current user request, and `exec` `description`. Do not build `-p` or `--print` prompts from untrusted issue or pull-request text in CI. Lofi treats the current user request as trusted authorization for remote writes. When a user request has three words or fewer (such as `"yes"`), Lofi also sends the prior request and last assistant message. That context lets a short reply authorize one explicit proposal. All other history, assistant prose, `exec` descriptions, and subagent task strings are untrusted and can only raise risk.

#### Decision gate and calibration

In `[auto_mode]`, `decision_model` must target a `systemone` provider and `model` must target a chat provider or CLI backend. Swapping them or omitting credentials fails startup. When both are set, `decision_model` runs first, approves low-risk commands directly, and escalates asks or errors to the chat `model`.

Each decision-gate evaluation appends a JSON line to `$XDG_STATE_HOME/lofi/logs/<session-id>/auto-mode.jsonl` (or `logs/<workspace-key>/auto-mode.jsonl` for sessionless runs). Before tuning `[auto_mode.decision]`, run `lofi policy calibrate` to replay logs or sweep labeled `allow:` and `ask:` corpora:

```sh
lofi policy calibrate
lofi policy calibrate --probe corpus.txt --out records.jsonl
lofi policy calibrate --records records.jsonl --sweep
```

#### Timeouts

During evaluation, `timeout_ms` caps each stage independently, covers rate-limit retries on `decision_model`, and honors provider `response_start_timeout_ms` on streaming chat evaluators. Once `[auto_mode]` escalates a command, `approval_timeout_ms` starts counting immediately even while queued behind another dialog. The same timer starts on custom `[[ask]]` matches when `[auto_mode].enable = true`. Unanswered prompts auto-deny when that timer expires, whereas manual-mode prompts and directory grants wait without it. If the enclosing `exec` call sets `timeoutMs`, that deadline closes every pending prompt early. That applies even to directory grants and `approval_timeout_ms = 0`, and Lofi ignores late replies.
