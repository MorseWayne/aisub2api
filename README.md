# aisub2api

**Turn ChatGPT/Codex subscriptions into compatible APIs.**

> Turn the AI subscriptions you already pay for into local Anthropic- and OpenAI-compatible APIs.

[![CI](https://github.com/MorseWayne/aisub2api/actions/workflows/ci.yml/badge.svg)](https://github.com/MorseWayne/aisub2api/actions/workflows/ci.yml)
[![Release](https://github.com/MorseWayne/aisub2api/actions/workflows/release.yml/badge.svg)](https://github.com/MorseWayne/aisub2api/actions/workflows/release.yml)
[![GitHub Release](https://img.shields.io/github/v/release/MorseWayne/aisub2api?display_name=tag)](https://github.com/MorseWayne/aisub2api/releases/latest)
[![Rust](https://img.shields.io/badge/built_with-Rust-dca282.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](#license)

[中文](README_ZH.md) · [Install](#install) · [Quick Start](#quick-start) · [Configuration](#configuration)

`aisub2api` is a local subscription-to-API tool. It signs in to ChatGPT/Codex with OAuth and exposes Anthropic Messages, OpenAI Chat Completions, and Responses APIs with JSON or streaming output. API-key providers and multi-model routing remain available as supporting capabilities. It ships as one native Rust binary with zero runtime dependencies.

## Why aisub2api

- **Convert subscriptions into APIs**: Use existing ChatGPT/Codex subscriptions through OAuth without maintaining another API key for the same access.
- **Preserve agent protocol semantics**: Handle Anthropic Messages, OpenAI Chat Completions/Responses, tool calls, thinking, streaming events, and Codex request behavior instead of merely forwarding HTTP.
- **Route across providers**: The same endpoint can also use OpenAI, Anthropic, OpenRouter, Google, and private compatible services.
- **Extend Claude Code context**: Eligible ChatGPT models get virtual 1M projection, model-specific fallback windows, local context preflight, and automatic compaction signals.
- **Respect model capabilities**: Model aliases and reasoning-effort choices follow real capability metadata instead of sending unsupported values.
- **Operate with confidence**: Built-in TUI dashboard, persistent SQLite metrics, rate limits, concurrency controls, hot reload, daemon mode, and isolated generation requests.
- **Deploy one file**: A native Rust binary for both local workstations and shared team gateways.

## Install

Linux / macOS:

```bash
curl -fsSL https://github.com/MorseWayne/aisub2api/releases/latest/download/install.sh | bash
```

Windows PowerShell:

```powershell
irm https://github.com/MorseWayne/aisub2api/releases/latest/download/install.ps1 | iex
```

Or download from [GitHub Releases](https://github.com/MorseWayne/aisub2api/releases). On Linux x86_64, the installer downloads the statically linked `x86_64-unknown-linux-musl` build by default; the `x86_64-unknown-linux-gnu` build remains available for manual download from Releases.

### Upgrading from the old name

The installer migrates legacy state immediately after replacing the binary and removes the legacy `claude-proxy` executable from the install directory. If the new directory does not exist, legacy configuration, OAuth tokens, metrics, logs, and model capability caches are moved atomically to `aisub2api`. If both directories exist, the `aisub2api` directory remains authoritative and the legacy directory is atomically archived as `claude-proxy.legacy-backup*`, keeping it recoverable without affecting startup. Deployments that do not use the installer perform the same migration on the first run of the new binary. Stop the old daemon before upgrading.

### Upgrading from a Copilot configuration

GitHub Copilot is offline. Remove the old provider section, including its nested options, and point every affected alias at a supported provider before upgrading. The loader rejects retired provider IDs and types, including `github-copilot`, to prevent accidental forwarding to a custom gateway. Existing login files and historical metrics are left untouched.

## Quick Start

```bash
# Add a provider (auto-fetches available models for default selection)
aisub2api provider add openai

# Add ChatGPT (OAuth with a ChatGPT Pro/Plus account)
aisub2api provider add chatgpt

# Start the server
aisub2api server start

# Point Claude Code at the proxy
export ANTHROPIC_BASE_URL=http://127.0.0.1:8082
export ANTHROPIC_API_KEY=freecc
```

For model aliases, tool availability, context sizing, and provider-specific limits, see the [Claude Code + third-party provider guide](docs/guides/claude-code-third-party.md).

## CLI Commands

### Provider Management

```bash
aisub2api provider list              # List configured providers
aisub2api provider current           # Show current default model
aisub2api provider add [id]          # Add a provider (interactive if ID omitted)
aisub2api provider edit <id>         # Edit provider config
aisub2api provider delete <id>       # Delete a provider
aisub2api provider switch <id>       # Set default model
aisub2api provider test <id>         # Test API key
aisub2api provider speedtest <id>    # Latency test
aisub2api provider fetch-models <id> # Fetch and cache model list
```

### Configuration

```bash
aisub2api config show                # Show config (keys masked)
aisub2api config edit                # Open config in $EDITOR
aisub2api config validate            # Validate config
aisub2api config path                # Print config file path
aisub2api config export [path]       # Export config (stdout if no path)
aisub2api config import <path>       # Import config from file
```

### Server

```bash
aisub2api server start               # Start proxy server (foreground)
aisub2api server start --daemon      # Start as daemon (Unix only)
aisub2api server stop                # Stop daemon (Unix only)
aisub2api server restart             # Graceful config reload via SIGUSR1 (Unix only)
aisub2api server status              # Check if daemon is running
```

After a TUI save, the server confirms which configuration it applied. The log level and raw logging switches update live. Disabling raw logging also suppresses subsequent events from active streams. An explicit `RUST_LOG` retains precedence over `log.level`. Changes to `server.host`, `server.port`, `log.file`, or `log.with_stdout` require stopping and starting the server process.

### Local Maintenance

```bash
aisub2api update --check             # Compare installed and latest stable versions; make no changes
aisub2api update                     # Verify and install the official release for this executable
aisub2api logs                       # Stream the active log file in real time
aisub2api logs --file /path/app.log  # Stream a specific log file
aisub2api clean --yes                # Clear local logs and metrics.db (stop the server first, or pass --force)
```

Update checks GitHub Releases, never downgrades, and verifies the archive against the release's SHA-256 manifest before replacing the executable you invoked. Run the **installed** binary, not `cargo run`, to update an installation. The install directory must be writable. If an older CLI doesn't recognize `update`, install a release containing this command once using your usual installer.

Only a healthy, identifiable Linux `server start --daemon` instance of **this installation** is automatically stopped and started again. If the new daemon fails its health check, the updater attempts to restore the old executable and service and reports the outcome. A stopped service stays stopped. For foreground servers, external service managers, macOS/Windows, or a daemon whose ownership cannot be verified, restart it yourself; reopen any running TUI. No credentials, configuration, or usage database are included in the update.

### TUI Configuration

```bash
aisub2api tui                        # Launch interactive terminal UI config interface
```

Dashboard and Providers → Detail show the saved ChatGPT email address or the full account ID when no email address is available. If the dashboard shortens a long value, select the provider and press `i` to see the complete account. The account display never shows API keys or tokens.

Configurations of the same provider type share one login. An older grant with only a masked email and no other identity information shows `identity unknown`. This doesn't mean you need to sign in again. Press `t` in Providers to test the connection.

![TUI Model Selection](images/tui-chatgpt-model-aliases.svg)

## Configuration

Config file: `~/.config/aisub2api/config.toml`

```toml
[providers.openai]
api_key = "sk-..."
base_url = "https://api.openai.com/v1"
proxy = ""                              # Optional HTTP proxy

# ChatGPT provider (OAuth auto-authentication, no api_key needed)
[providers.chatgpt]
base_url = "https://chatgpt.com/backend-api/codex"

[providers.chatgpt.chatgpt]
# Default User-Agent uses local `codex --version` when available, then this fallback.
# originator = "codex_cli_rs"
# user_agent = "codex_cli_rs/1.0.0 (aisub2api)"
# transport = "auto"       # "auto", "websocket", or "sse"
# websocket_startup_timeout_seconds = 30 # Total send/first-response budget; generation uses its existing idle timeout.
# responses_lite = "auto"  # "auto", "on", or "off"
# trusted_session_continuation = false  # Only for an isolated, single-caller deployment

# Optional: override ChatGPT/Codex model capabilities when upstream changes ahead of a release.
# Set context_window to override the account catalog and the 872K built-in fallback.
[providers.chatgpt.chatgpt.model_capabilities."gpt-5.6-sol"]
context_window = 872000
image_input = true
reasoning_effort_levels = ["low", "medium", "high", "xhigh", "max", "ultra"]
# responses_lite = true                 # Optional explicit Lite override

[model]
default = "openai/gpt-4.1"
reasoning = "openai/o4-mini"                    # Optional, synced as ANTHROPIC_REASONING_MODEL
opus = "anthropic/claude-opus-4-20250514"      # Optional model aliases
sonnet = "anthropic/claude-sonnet-4-20250514"
haiku = "anthropic/claude-haiku-4-5-20251001"

[server]
host = "127.0.0.1"
port = 8082
auth_token = "freecc"                   # API key required from clients
sse_heartbeat_interval_seconds = 15     # Downstream SSE keepalive interval
stream_idle_timeout_seconds = 300       # Upstream stream idle timeout
stream_overall_timeout_seconds = 600    # Per streaming request overall timeout
tool_use_terminal_timeout_seconds = 120 # Timeout waiting for message_stop after tool_use starts

[admin]
auth_token = ""                         # Admin API token (empty = fallback to server.auth_token)

[limits]
rate_limit = 240                        # Max requests per window
rate_window = 60                        # Window in seconds
max_concurrency = 5                     # Max concurrent requests
max_concurrency_queue = 32              # Requests allowed to wait for global concurrency
provider_max_concurrency = 4            # Max concurrent upstream requests per provider
provider_max_concurrency_queue = 16     # Requests allowed to wait per provider
max_request_body_bytes = 16777216       # Maximum incoming JSON size for inference requests (16 MiB)
max_non_stream_response_bytes = 33554432 # Buffered response budget (32 MiB)
max_retained_state_bytes = 33554432      # Protocol state and deferred frames (32 MiB)

[http]
read_timeout = 300                      # Upstream read timeout (seconds)
write_timeout = 60                      # Upstream write timeout (seconds)
connect_timeout = 60                    # Upstream connect timeout (seconds)
max_response_body_bytes = 16777216      # Max successful non-SSE upstream body (16 MiB)
max_sse_frame_bytes = 1048576           # Max incomplete upstream SSE frame (1 MiB)

[log]
level = "info"                          # Log level (trace/debug/info/warn/error)
file = ""                               # Optional, log file path (defaults to config_dir/aisub2api.log)
with_stdout = true                      # Also emit to stderr (foreground server and CLI)
raw_api_payloads = false                # Log raw request payloads
raw_sse_events = false                  # Log raw SSE events
```

Response limits are enabled by default and measured in bytes. Oversized non-streaming
responses return a `502` before the server commits response headers. An oversized
SSE frame ends a running stream with a protocol error. The buffered budget applies
only to JSON delivery. A separate logical byte limit bounds retained item state
and pending output. Neither setting measures allocator usage or process RSS.

`xhigh` remains supported for older configs; when newer Codex/ChatGPT upstreams advertise native `max`, you can use `max` in model capabilities or alias `reasoning_effort`.

### Model Routing

The `default` model field uses `provider_id/upstream_model` format. For example, `openai/gpt-4.1` routes to the `openai` provider and sends `gpt-4.1` as the model name upstream.

Claude model names (e.g., `claude-opus-4-20250514`) are automatically resolved through the `[model]` aliases. If no alias matches, the request model is used as-is with the default provider.

## HTTP API

### Proxy Endpoints

[Inference engine migration and test results (Chinese)](docs/reviews/2026-12-19-inference-final-validation.md)

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/health` | Health check |
| `POST` | `/v1/messages` | Anthropic Messages API proxy |
| `POST` | `/v1/chat/completions` | OpenAI Chat Completions-compatible proxy |
| `POST` | `/v1/responses` | Stateless Responses with JSON or SSE output |
| `GET` | `/v1/responses` | Returns `426` so Codex falls back from WebSocket to HTTP |
| `GET` | `/v1/models` | List available models |

Chat Completions and Responses return JSON by default. Set `stream: true` for SSE.
The public Responses endpoint is available on native OpenAI and ChatGPT providers.
ChatGPT always streams upstream. For a JSON client the proxy aggregates the result
within the configured response budget. Native output items retain their identity,
annotations and extensions. An interrupted stream or malformed result is an error.

Chat can use a native Chat upstream or a direct mapping to Responses or Messages.
For a Responses upstream, Chat `response_format` and Messages `output_config.format`
map to `text.format`. The explicit function schema, strictness and tool choice travel
with the request. A tool named Bash remains a function when declared as one.

The Responses endpoint remains stateless. `store: true`, `background: true`,
`previous_response_id`, and `conversation` are rejected. Downstream Responses
WebSocket transport is not exposed; its GET probe returns `426 Upgrade
Required` so Codex immediately retries over HTTP.

`GET /v1/models` exposes provider-scoped Responses constraints under
`capabilities.responses`, including streaming availability, stateless and
storage behavior, accepted input shapes, Structured Outputs support, and
unsupported parameters. Each model also includes `provider` and a routable
`qualified_id`, so clients do not have to infer provider-specific behavior from
an unqualified model name. `supported_endpoints` lists client routes selected by
the same planner used at dispatch. `upstream_endpoints` lists model catalog paths.
Custom Chat-compatible providers use Chat upstream by default. A Chat request
translated to Messages without an output budget defaults to 4,096 tokens or
the catalog ceiling if lower. The proxy rejects unsupported explicit effort,
unrepresentable content and incompatible tool definitions before sending.

For the ChatGPT provider, string `input` is normalized to an input-item list.
When Lite is selected, its requirements (`reasoning.context=all_turns` and
`parallel_tool_calls=false`) are applied automatically. The Codex backend does
not accept `max_output_tokens`, `temperature`, or `top_p`; the proxy advertises
them in `unsupported_parameters` and removes them before forwarding, including
`temperature: 0`. Native OpenAI providers receive these fields unchanged.
When ChatGPT cannot enforce a requested token limit, the response includes
`x-aisub2api-output-limit: not-enforced`. Use an enforcing upstream for hard limits.
An explicit request for parallel tools on a lane that disables them returns 400.

If a zstd-compressed ChatGPT HTTP request receives exactly
`400 {"detail":"Bad Request"}`, the proxy retries the same JSON once without
compression, within the existing retry budget. This covers Messages and native
Responses, including tool auto-review requests. Other validation errors retain
their normal behavior.

`openai/gpt-6-astra` advertises Responses and reasoning capabilities, including
the public API's 1,050,000-token context and 128,000-token output limit. Messages
requests for this model also use Responses.

The ChatGPT subscription provider advertises the account catalog's
`max_context_window` for all eleven built-in models and other GPT-5.6 variants.
It uses `context_window` when the catalog omits a valid maximum. A per-model
`model_capabilities` override takes precedence. Without the online catalog,
all eleven models default to **872,000 tokens**.

On December 3, 2026, native Responses requests through a ChatGPT subscription
processed at least 872,059 input tokens on each of the first ten models and returned
random markers from the start, middle, and end of each input. This establishes
a working input size for that account. Claude Code's virtual 1M mode also
reserves room for compaction and applies the account catalog's input thresholds.

On December 12, GPT-6.3 Astra processed 872,127 input tokens on the Full lane
and returned all three markers in order. A separate request returned two
independent function calls in one response. [Verification details](docs/reviews/2026-12-12-codex-upstream-alignment.md)

Both GPT-6.2 models and GPT-6.3 Astra default to Full under `responses_lite = "auto"`
and map Ultra to `xhigh`. For GPT-6.3 Astra, Codex manages Persistent task
instructions and deadlines across tool calls. The ChatGPT adapter maps the
Persistent preset to `disabled` for the wire request. The client runs the task loop.

Service tiers are sent only when requested or configured; an explicit `flex`
tier is retained even when the catalog omits it. Flex capacity failures return
503 with `x-should-retry: false` before streaming begins.

A generation shares `providers.<id>.runtime.retry.max_attempts` across HTTP and
WebSocket submissions, stale-parent recovery, authentication and compression
fallback. `x-should-retry: false` prevents replay. HTTP 408, 409, 500, 502 and
504 require affirmative retry advice. An exhausted retry budget keeps the
current login intact. When request observability is enabled, `upstream_attempts`
records the actual attempt count. A reload that changes the configuration
generation while a request waits for capacity returns 503 before dispatch.

Use the final upstream URL. Generation requests do not follow redirects. Streaming and HTTP failures share replay rules. In particular, a generic server error before the first output does not authorize another generation. Credentials are checked at binding and dispatch. If they change in between, the request fails before submission.

Responses failures retain server retry advice and request IDs. HTTP retry delays
over five seconds are returned to the caller. Unknown incomplete-response reasons
are errors on translated Messages/Chat streams. Native Responses preserves the
original terminal event and structured error codes. API key, project, organization
and gateway spend limits keep HTTP 429 and skip retries. Gateway errors retain
the `usage_limit_reached` type, `spend_limit_reached` code and administrator guidance.
Native requests forward `x-codex-exclude` and `x-codex-exclude-stream-fields`.
Translated ChatGPT requests use Codex's stream exclusions on SSE and WebSocket.
Token-limit and
content-filter finish reasons retain their existing mappings. Terminal SSE events
close the upstream read without waiting for the server to close its socket.
Model-not-found and audio-validation failures are terminal across HTTP, SSE,
and WebSocket transports. Policy-restricted capacity remains retryable and is
returned as 529 with the upstream `Retry-After` advice.

ChatGPT upstream WebSocket requests use frames of up to 1 MiB and honor the
peer's advertised message size. In Auto mode, requests over the peer limit or
closed with code 1009 before the first server text frame use SSE for that request.

Messages translation over ChatGPT SSE briefly stages known initialization events
before exposing output for up to five seconds, committing when 64 events or
256 KiB are reached. An explicit
overload during this window can retry within the configured HTTP retry budget;
HTTP failures and stream failures share the attempt allowance. Text, thinking,
tool calls, unknown events, or a staging limit commit the stream and stop
transparent recovery. Native Responses and WebSocket requests retain their
existing behavior. Streamed Anthropic errors preserve provider error classes,
including `overloaded_error` and `rate_limit_error`.

Responses Lite can be selected per model with `responses_lite = "auto"` and
`model_capabilities` overrides. The policy also applies to native Responses.
See the [multi-model Claude Code validation and rollout boundaries](docs/reviews/2026-11-06-codex-claude-code-parallel-recovery.md)
before enabling Full for particular models.

Upgrading enables startup recovery and error diagnostics automatically; no token
migration or Claude Code environment changes are required for these fixes.
With the default `responses_lite = "auto"`, `gpt-5.6-sol`, `gpt-6.1-sol`,
`gpt-6-astra`, `gpt-6.2-sol`, `gpt-6.2-astra`, and `gpt-6.3-astra` use Full, while `gpt-6-luna`
uses Lite. No per-model configuration
is required for these defaults. Other models retain their catalog-based lane
selection. Full permits parallel tools while respecting the model's parallel
capability and explicit client restrictions; it does not force the model to batch.

Explicit user settings take precedence. For example, to keep Astra on Lite:

```toml
[providers.chatgpt.chatgpt]
responses_lite = "auto"

[providers.chatgpt.chatgpt.model_capabilities."gpt-6-astra"]
responses_lite = true
```

Merge overrides into existing tables and preserve other capabilities. Priority is:
global `"on"`/`"off"`, per-model `responses_lite`, the defaults above, then the
remote/fallback catalog. Existing explicit Lite settings remain effective after
upgrading. The policy also affects native Responses on the same provider; model
access and Full availability still depend on the upstream account.

The TUI supports these settings directly. In **Providers**, select a ChatGPT
provider, open its details, and edit **Responses Lane** (`Auto`, global `Full`,
or global `Lite`). In **Model**, move right to the **Responses** column and press
Enter or `e` to choose `Default`, `Full`, or `Lite`, then Ctrl+S to save.
`Default` removes the model's lane override while preserving other capabilities.
Values identify their source as `default`, `override`, or `provider`; `Auto
(catalog)` means the provider must resolve the lane from its catalog. Overrides
are shared by every alias pointing to the same provider/model, including native
Responses requests.

Each generation has its own upstream execution, deadline and cancellation.
Identical simultaneous requests can now consume separate upstream quota.
The proxy preserves long histories and tool results within configured resource
limits. Ultra selects a catalog-based effort. The client controls delegation.

WebSocket connection pooling is independent of history reuse. The default
`trusted_session_continuation = false` sends full histories. Enable it only for
a single trusted caller that owns the session IDs. Edited history, missing
items, uncertain identity or a different connection require full input.
Only a validated response successfully handed to the HTTP layer can seed
continuation. The connection pool can reuse a socket even if a response has
unrepresentable attributes. Check `continuation_cache_outcome` for the actual decision. Server-side enqueue does not confirm the client read the bytes.
A prompt cache key alone cannot authorize continuation. The proxy does not
replay an ambiguous generation after an upload or first-event timeout.

ChatGPT clients retain only the
upstream `__oailb` routing cookie on known HTTPS/WSS ChatGPT hosts, shared between
the provider's HTTP and WebSocket transports. WebSocket connections and
continuations are isolated by credential ownership and routing configuration. Model caches are
invalidated when their provider or authentication scope changes. The proxy refreshes
GPT-6 series entries from v2 capability caches and the GPT-6.3 Astra entry from
v3 caches to pick up the expanded window.
With `transport = "auto"`, eligible WebSocket handshake failures switch the provider to
HTTP/SSE for five minutes or a longer upstream `Retry-After`. The next request
after that delay opens a fresh WebSocket with full input. An HTTP 426 upgrade
rejection keeps the provider on SSE until reload. Size limits apply per request.

WebSocket startup has a 30-second total budget for sending the request and
receiving its first response event; ping/pong and prelude metadata do not extend
it. Active generation keeps its existing idle timeout. The optional positive
`chatgpt.websocket_startup_timeout_seconds` overrides this budget. Startup metadata
is limited to 64 events and 256 KiB of serialized metadata before a response starts.

### OpenAI Client Setup

Use the proxy's `/v1` URL as the OpenAI base URL and `server.auth_token` as the
API key. Model names may use the explicit `provider_id/model_name` form shown
below, or one of the aliases configured in `[model]`.

```bash
export OPENAI_BASE_URL=http://127.0.0.1:8082/v1
export OPENAI_API_KEY=your-server-auth-token
```

Chat Completions:

```bash
curl "$OPENAI_BASE_URL/chat/completions" \
  -H "Authorization: Bearer $OPENAI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "openai/gpt-4.1",
    "messages": [{"role": "user", "content": "Hello"}],
    "stream": false
  }'
```

Responses:

```bash
curl -N "$OPENAI_BASE_URL/responses" \
  -H "Authorization: Bearer $OPENAI_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "openai/gpt-4.1",
    "input": "Hello",
    "stream": true
  }'
```

Python SDK:

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8082/v1",
    api_key="your-server-auth-token",
)

response = client.chat.completions.create(
    model="openai/gpt-4.1",
    messages=[{"role": "user", "content": "Hello"}],
)
print(response.choices[0].message.content)

result = client.responses.create(model="chatgpt/gpt-6-astra", input="Hello")
print(result.output_text)
```

JavaScript SDK:

```javascript
import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "http://127.0.0.1:8082/v1",
  apiKey: "your-server-auth-token",
});

const stream = await client.responses.create({
  model: "openai/gpt-4.1",
  input: "Hello",
  stream: true,
});
for await (const event of stream) {
  console.log(event);
}
```

### Admin Endpoints

All admin endpoints require `Authorization: Bearer <admin_token>`. Falls back to `server.auth_token` if admin_token is not set.

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/admin/config` | Get current config (keys masked) |
| `PUT` | `/admin/config` | Update config (`{"config": "<toml>"}`) |
| `POST` | `/admin/restart` | Reload config from disk |
| `GET` | `/admin/metrics` | Get request metrics (including all-time history) |

`GET /admin/metrics` response format:

```json
{
  "requests_total": 42,
  "errors_total": 1,
  "avg_latency_ms": 320,
  "models": {
    "openai/gpt-4.1": {
      "requests": 30,
      "input_tokens": 15000,
      "output_tokens": 8000,
      "cache_creation_input_tokens": 0,
      "cache_read_input_tokens": 2000
    }
  },
  "stored": {
    "requests_total": 1500,
    "errors_total": 12,
    "avg_latency_ms": 305,
    "models": { ... }
  }
}
```

- Top-level fields: current process session statistics
- For native ChatGPT `POST /v1/responses`, `observability.recent` and `observability.stored.recent` include `first_content_ms` (route entry until the first text, refusal, or tool content is queued for the client) and `upstream_submitted_body_bytes` (encoded request body bytes submitted across all upstream attempts, including retries). No queued content yields `null`; a measured request with no submission yields zero bytes. Older rows and other routes have `null` for both fields.
- With request observability enabled, a delay over 3 seconds between the first event and first queued content emits one INFO entry named `Slow native Responses first content`. Search for the metrics row UUID as `proxy_request_id` to find the first content type and the longest event gap (`max_gap_from`, `max_gap_to`, `max_gap_ms`). ChatGPT Responses HTTP retries share the provider `request_id`. Each `attempt_elapsed_ms` measures a single send until response headers or a transport error. Raw logging can stay off.
- `observability.recent` reports tool-result payload bytes, including the total, the bytes that precede the latest user input, and the largest single result. SQLite rows collected before these fields were added have no values for them.
- `active_streams`: currently open streaming requests with request/provider/model/age/last event diagnostics only (no prompt content), useful for debugging long-session stalls
- `stored` field: all-time cumulative data persisted in SQLite (survives restarts)
- Dashboard automatically merges both layers to show totals

## Features

- **Subscription-to-API**: Exposes ChatGPT/Codex subscriptions through compatible local APIs
- **Agent Protocol Compatibility**: Handles Anthropic Messages, OpenAI Chat Completions/Responses, tools, thinking, and streaming semantics
- **Multi-Provider**: OpenAI, Anthropic, ChatGPT, OpenRouter, Google, and custom compatible APIs
- **Auto Model Discovery**: Fetches available models when adding a provider, interactive default model selection
- **TUI Config Interface**: Built-in terminal UI with keyboard navigation for config and provider management
- **Rate Limiting**: Per-API-key rate limiting using token bucket algorithm
- **Concurrency Control**: Semaphore-based concurrency limiting with timeout
- **Config Hot-Reload**: Config file watcher + SIGUSR1 signal for live reload
- **Daemon Mode**: Background process with PID file management (Unix)
- **Model Cache Warmup**: Pre-fetches model lists from all providers on startup
- **Token Usage Metrics**: Per-model input/output/cache token usage tracking with real-time session data and persistent all-time history
- **Persistent Storage**: Usage data automatically stored in SQLite (`~/.config/aisub2api/metrics.db`), survives restarts
- **TUI Dashboard**: Terminal dashboard showing live request count, error rate, latency, and per-model token usage
- **Rename Migration**: Atomically migrates legacy configuration, OAuth tokens, metrics, logs, and model caches on first startup
- **Graceful Shutdown**: Handles SIGINT and SIGTERM for clean exit

## Screenshots

### ChatGPT subscription setup
![ChatGPT subscription setup](images/tui-chatgpt-add-provider.svg)

### ChatGPT OAuth
![ChatGPT OAuth](images/tui-chatgpt-oauth.svg)

## Build from Source

From the repository root, build an optimized binary and install it locally in one command:

```bash
cargo install-local
```

Cargo installs `aisub2api` to `$CARGO_HOME/bin` (usually `~/.cargo/bin`). To
use another installation root, for example `~/.local/bin`, run:

```bash
CARGO_INSTALL_ROOT="$HOME/.local" cargo install-local
```

The shortcut is equivalent to
`cargo install --path crates/aisub2api-cli --locked --force`; Cargo's
install command builds the release profile by default, while the committed
lockfile keeps local installs reproducible.

To build without installing:

```bash
cargo build --release
# binary at target/release/aisub2api
```

Build the Linux musl statically linked version:

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
# binary at target/x86_64-unknown-linux-musl/release/aisub2api
```

## License

MIT
