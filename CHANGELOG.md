# Changelog

## v7.0.0 - 2026-12-19

### Breaking changes

- GitHub Copilot support has been removed. Before upgrading, remove Copilot provider sections and nested options, then point affected model aliases at a supported provider. The CLI, TUI and server reject retired identifiers, including `github-copilot`. Existing login files and historical metrics remain on disk.
- Each inference request now runs independently. Identical concurrent requests can consume separate upstream quota. Configure the final upstream URL because generation requests no longer follow redirects.
- `GET /v1/models` now lists client routes in `supported_endpoints` and exposes upstream catalog paths in `upstream_endpoints`. Custom OpenAI-compatible gateways use Chat upstream by default.
- Unsupported explicit reasoning levels, incompatible tool constraints and content that cannot be translated are rejected before dispatch. Invalid or truncated output cannot complete as a successful tool call.

### Added

- Stateless JSON and SSE delivery for `/v1/responses` on OpenAI and ChatGPT. ChatGPT streams upstream and supports buffered clients. Responses include `x-aisub2api-output-limit: not-enforced` when the ChatGPT backend cannot honor the requested output budget.
- Per-request attempt counts in observability and SQLite, plus a separate `limits.max_retained_state_bytes` budget for protocol state and pending output.

### Changed

- A shared inference engine binds the account, model, upstream endpoint and reasoning policy before sending. HTTP, SSE and WebSocket recovery share one submission budget and honor explicit no-retry advice.
- Full histories are sent by default. Trusted WebSocket continuation requires an exact, representable history and successful delivery. Connection reuse remains independent of continuation.

### Fixed

- Preserve instructions, tool schemas, identities and arguments across Full and Lite requests. Reconcile final snapshots before reporting success and retain structured errors, late usage and ordered output.
- Reject stale credential bindings and requests queued across configuration changes. Account for cancellation once and release session ownership even when a request ends before the first upstream frame.

## v6.0.17 - 2026-12-12

### Added

- ChatGPT now supports GPT-6.3 Astra with an 872,000-token fallback window and the Full Responses lane by default. Explicit window and lane overrides take precedence. Ultra and Persistent presets map to Codex request values. Codex manages the Persistent task loop.

### Changed

- Native Responses forwards Codex stream field exclusions and additional upstream request IDs. Translated ChatGPT requests negotiate smaller streams over HTTP and WebSocket.
- After a transient WebSocket fallback, Auto mode retries with a fresh connection and full input after five minutes or a longer upstream `Retry-After`. An HTTP 426 upgrade rejection keeps the provider on SSE until reload.

### Fixed

- WebSocket uploads can surface early server rejections while writes are blocked. Size-limit fallback remains scoped to the affected request.
- Gateway spend limits stop retries and preserve the original HTTP 429, administrator guidance and supported quota headers on native Responses.

## v6.0.16 - 2026-12-07

### Fixed

- Long conversations sent by clients such as dsh can now exceed the previous 2 MiB request limit. Messages, Chat Completions, and Responses accept up to 16 MiB by default. Set `limits.max_request_body_bytes` to adjust the limit.
- Oversized inference requests return HTTP 413 with `request_too_large` and the configured byte limit. Authentication runs before the server buffers the request body.

## v6.0.15 - 2026-12-04

### Changed

- ChatGPT `gpt-6.2-sol` and `gpt-6.2-astra` now default to the Full Responses lane under `responses_lite = "auto"`, enabling parallel tool calls without per-model configuration while continuing to respect explicit client restrictions and user lane overrides.

## v6.0.14 - 2026-12-03

### Added

- `aisub2api update --check` checks the latest stable release without changing the installation. `aisub2api update` verifies the platform archive's SHA-256 before replacing the executable. A verified, running Linux `server start --daemon` instance is restarted and health-checked, with rollback attempted on failure. Other services are left for their operator to restart.
- Native Responses logs now include the wait for first content and the time spent on upstream HTTP retries.

### Changed

- The TUI quota card shows the percentage **remaining** in the five-hour and weekly windows. An unavailable window shows a dash rather than zero.

## v6.0.13 - 2026-12-03

### Changed

- The ten built-in ChatGPT subscription models now use an 872,000-token fallback window. Online discovery prefers the account catalog's `max_context_window` for these models. Explicit per-model overrides take precedence. Upgrading refreshes the seven GPT-6 series entries that could retain smaller windows in the v2 cache.

### Added

- Native ChatGPT Responses metrics now record time to first content and the encoded HTTP request bytes submitted across upstream attempts. Both metrics are available through the admin API.

### Fixed

- Config hot reload now picks up the latest TUI save across rapid edits and atomic file replacements. Log filters update on reload, and the TUI reports whether the running server applied the saved settings or requires a restart.

## v6.0.12 - 2026-12-02

### Fixed

- Wire `[log] raw_api_payloads` and `[log] raw_sse_events` into downstream request routes and upstream providers (ChatGPT, OpenAI, Anthropic, and Copilot), emitting compact JSON payloads and upstream SSE/WebSocket events only when explicitly enabled while never logging auth headers or bearer tokens.
- Default omitted or `null` `strict` to `false` on ChatGPT native Responses function tools (including `additional_tools` items) whose JSON schema contains optional properties, preventing the upstream backend from promoting optional parameters into `required` while preserving explicit `strict` values and all-required tools.

## v6.0.11 - 2026-12-01

### Added

- Show the locally authorized account in the TUI dashboard and provider details: the ChatGPT email (or account ID) and the GitHub `@login` for Copilot. Shared logins are marked. In Providers, press `i` to read the full account on a narrow terminal. Viewing an account does not contact the provider, and a missing identity does not invalidate an existing login.

### Fixed

- Prefer `max_completion_tokens` when a Chat Completions request also specifies `max_tokens`.
- Use upstream token usage to calibrate ChatGPT context warnings, track tool-result sizes, preserve structured stream error attribution, and count downstream backpressure as a delivery failure.

## v6.0.10 - 2026-11-19

### Added

- Add GPT-6.2 Sol and Astra to the ChatGPT fallback catalog with active context windows of 500K and 272K. GPT-6.1 Sol now uses 500K. GPT-6.2 Ultra maps to `xhigh`, and per-model configuration takes precedence over the catalog's Responses Lite hint.

### Fixed

- Preserve upstream HTTP and SSE error codes, request IDs, and retry advice on native Responses. API key, project, and organization spend limits return HTTP 429 without replay. Ordinary rate limiting retains its retry policy.
- Bound ChatGPT upstream WebSocket frames to 1 MiB and honor the handshake message limit. Auto mode uses SSE for the individual oversized request if the peer limit is exceeded or the peer sends close code 1009 before its first text frame.
- Retry a ChatGPT SSE request once with the same JSON body and identity encoding when the upstream rejects its zstd body with a generic HTTP 400. This retry shares the request's existing retry budget.

### Validation

- Passed 694 workspace tests, 27 isolated protocol probes, formatting, and workspace Clippy with warnings denied. The protocol probes used synthetic upstreams and credentials.

## v6.0.9 - 2026-11-06

### Fixed

- Bound ChatGPT Messages WebSocket startup with an independent 30-second send/first-response budget and bounded metadata buffering, preventing long startup stalls and consumer-start deadlocks. Auto mode retains the existing pre-output SSE fallback; generation idle timeouts and continuation matching remain unchanged.
- Restore the documented `cargo install-local` shortcut with a repository Cargo alias, and clarify that it runs from the repository root.

### Added

- Add `aisub2api config claude` to synchronize Claude Code settings independently, and `--webfetch-preflight skip|check` to explicitly switch its domain check while preserving unrelated settings. Normal synchronization retains this choice and never opts out by default.
- Extend `config validate` with read-only Claude user-settings diagnostics for route/credential mismatches, task tools, tool search, misplaced WebFetch settings and known ineffective compatibility switches. Diagnostic output excludes credentials and configuration values.
- Add a repeatable local Claude compatibility script covering TaskCreate, Read, deferred MCP discovery/execution, and WebFetch failure, opt-out and restoration, plus evidence and troubleshooting documentation.

### Configuration

- WebSocket startup protection activates automatically. `chatgpt.websocket_startup_timeout_seconds` optionally overrides the budget with a positive value.
- Use `aisub2api config claude --webfetch-preflight skip` only when opting out of Anthropic's domain blocklist check; `check` restores it. WebFetch permission rules still apply. This option changes only the user's WebFetch setting, while the command without options synchronizes model routes and compatibility defaults.
- Claude configuration diagnostics inspect the user settings file only; project, managed, shell/CLI overrides and running sessions are outside their scope. Warnings preserve a successful exit; malformed Claude JSON or an invalid WebFetch boolean returns failure.

### Validation

- Passed all 682 local workspace/all-targets tests, workspace Clippy with warnings denied, formatting and version/lockfile consistency checks.
- Five real Claude Code 2.1.318 cases with isolated generated settings and synthetic Messages/MCP/HTTPS fixtures passed, including the expected WebFetch error and successful recovery. These fixtures do not establish real-model quality, account availability or production reliability.

## v6.0.8 - 2026-11-06

### Added

- Add a ChatGPT **Responses Lane** editor in provider details and a per-model **Responses** column with Default/Full/Lite choices. Show default, override and provider-forced sources, while catalog-dependent choices remain explicitly Auto.
- Share lane policy resolution with the provider, preserve capability overrides when clearing a model's lane, and apply edits to the canonical provider/model shared by aliases. Changes use the existing Ctrl+S save flow.

### Validation

- Passed all 670 workspace/all-targets tests, including six new TUI tests for keyboard editing, shared aliases, configuration round trips, global precedence and common terminal sizes. Workspace Clippy with warnings denied and formatting checks passed.
- An actual TUI pseudo-terminal smoke test saved per-model Lite, cleared it back to Default without deleting other capabilities, and saved provider Lite/Auto with Ctrl+S. XDG/Claude settings were isolated; live configuration remained unchanged.

## v6.0.7 - 2026-11-06

### Changed

- Make Auto use Full by default for the verified `gpt-5.6-sol`, `gpt-6.1-sol` and `gpt-6-astra` models, while keeping `gpt-6-luna` on Lite. Users no longer need per-model opt-in for these defaults; other models retain their existing catalog-based behavior.
- Preserve global forced modes and explicit per-model lane overrides ahead of the default policy. The policy applies to Messages, native Responses and WebSocket requests without modifying stored configuration or the raw upstream catalog; logs identify it as `default_policy`.

### Validation

- Passed all 664 workspace/all-targets tests, including no-override defaults, contradictory upstream lane hints, user overrides and parallel-call restrictions. Eight isolated gateway smoke cases verified actual Messages/native Responses headers, JSON and completion; the upstream and credentials were local fixtures, and live/Claude Code configuration remained unchanged.

## v6.0.6 - 2026-11-06

### Fixed

- Recover explicit ChatGPT Messages SSE overloads before output is exposed, with a bounded startup window and a shared HTTP/SSE retry allowance. Text, thinking, tool calls and unknown events commit the stream; requests are not transparently replayed afterward. Native Responses and WebSocket recovery retain their existing behavior.
- Preserve Anthropic streaming error types, server retry advice and Codex request IDs, including HTTP request-ID fallback when an SSE error already carries metadata. Long Retry-After values are returned without early retry, and capacity-related HTTP 429 remains 429.
- Preserve upstream HTTP 403 responses and terminal retry guidance across downstream protocols instead of triggering invalid retries.

### Added

- Automatically synchronize Claude Code compatibility defaults after valid CLI/TUI configuration changes and server startup, preserving explicit tool-search choices, output budgets and model roles.
- Document and validate per-model Full-lane opt-in for Claude Code: GPT-5.6 Sol, GPT-6.1 Sol and Astra can use Full, while Luna retains Lite. Validation includes real Claude Code, deferred MCP tools, multi-turn history, cache accounting and WebSocket continuation.

### Configuration

- Recovery and diagnostic fixes activate on upgrade; no token migration is required.
- Parallel tools remain opt-in: keep `chatgpt.responses_lite = "auto"` and set `model_capabilities.<upstream model>.responses_lite` per model. Global `on/off` overrides model choices. Merge fields into existing tables and retain Lite for Luna; this policy also affects native Responses on the same provider.

### Validation

- Passed all 662 workspace/all-targets tests. The focused provider/server suite contains 566 tests; the final candidate also passed four isolated HTTP request-ID smoke cases. Workspace Clippy with warnings denied, formatting and release build checks passed.
- Real-model evidence covers multiple models and transports, including roughly 26K-token histories and on-wire high-effort parameters. These controlled samples do not establish production reliability, quota savings or high-effort reasoning quality; the detailed evidence report records versions and limits.

## v6.0.5 - 2026-11-05

### Fixed

- Include routing and upstream response-header waiting in successful streaming request latency, keeping persisted usage and average latency consistent with non-stream requests and total request observability. Stream duration remains a separate measurement; historical records are unchanged. Higher reported latency after upgrading reflects corrected accounting rather than slower requests.

### Added

- Expose the running server's package version as `server_version` in authenticated `/admin/metrics`, so diagnostics can distinguish installed binaries from running instances.
- Document a fixed-window comparison of proxy logs, metrics, and Claude Code sessions, including slow-generation analysis and the limits of version, transport, and cache conclusions.

### Validation

- Passed all 640 workspace/all-targets tests, workspace Clippy with warnings denied, formatting checks, and a release CLI build. A temporary isolated instance verified the version field without live inference; the preceding local build containing these fixes was restarted and its running image digest, health endpoint, and metrics version were verified.

## v6.0.4 - 2026-11-05

### Fixed

- Preserve Anthropic Messages beta/version negotiation headers and include them in inflight request identity, while keeping provider credentials isolated from client authentication.
- Recognize Claude Code's JSON-encoded conversation identity for ChatGPT continuation and prompt-cache scope, preserve `thinking.display`, and distinguish reasoning effort from structured-output capability checks.
- Preserve upstream HTTP 422 validation errors across Messages, Chat Completions, and Responses so Claude Code can recover by disabling rejected tool-search capabilities.
- Share native Messages SSE handling between Anthropic and Copilot, reject premature or empty stream completion, and finish on terminal events without treating later HTTP closure errors as failed replies.
- Report explicit adaptive `output_config.effort` accurately in request logs using the same field-reading rule as Responses conversion.

### Added

- Added community-derived regressions for tool-reference call/output pairing and reasoning-to-tool-call argument/block transitions.
- Added the reusable `agent-api-compatibility` skill and evidence reports covering official contracts, community feedback, client artifacts, controlled protocol probes, and validation limits.

### Validation

- Passed all 639 workspace/all-targets tests, formatting checks, and workspace Clippy with warnings denied. Client/protocol validation used isolated Claude Code sessions and local model/MCP fixtures; live model quality, cache hit rates, and production performance remain unmeasured.

## v6.0.3 - 2026-11-04

### Changed

- Replace the single cached ChatGPT WebSocket with a bounded pool sized from the existing per-provider concurrency limit, preserving reusable connections when models or conversations interleave.
- Prefer the connection that owns a continuation and isolate expiration, eviction, cancellation, and stale-response cleanup to the affected connection instead of discarding unrelated session state.

### Validation

- Passed all 622 workspace tests, formatting checks, and workspace Clippy with warnings denied. WebSocket validation used local mock servers; live continuation hit-rate improvements remain to be measured after rollout.

## v6.0.2 - 2026-11-03

### Fixed

- Allow `aisub2api config path` to print the platform configuration path before a configuration file exists, so fresh installations can trigger migration without failing.
- Make the installers skip immediate service startup when no configuration exists and direct the user to the TUI or provider setup first.

## v6.0.1 - 2026-11-03

### Fixed

- Make the TUI dashboard connect to wildcard-bound local servers through loopback and bypass inherited outbound proxy settings for `/admin/metrics` requests.
- Reject duplicate daemon starts before truncating daemon logs or replacing the active PID file.

### Migration

- Run legacy state migration during installation and remove the old `claude-proxy` binary from the installer-managed directory.
- When legacy and canonical state directories both exist, keep `aisub2api` authoritative and atomically archive the legacy state as `claude-proxy.legacy-backup*` so it cannot interfere with startup while remaining recoverable.

## v6.0.0 - 2026-11-03

### Breaking

- Removed the obsolete `chatgpt.websocket_prewarm` and `chatgpt.standalone_tools` configuration branches. ChatGPT now always uses the current Codex standalone/custom-tool request shape and no longer sends legacy `generate=false` prewarm requests.
- `chatgpt.responses_lite` now accepts only `"auto"`, `"on"`, or `"off"`; legacy boolean and alias spellings are no longer parsed.

### Added

- Added ChatGPT fallback capabilities for `gpt-6.1-terra`, following the Codex catalog's 500K active context, Responses Lite, image input, reasoning aliases, and priority tier metadata.

### Fixed

- Classify `model_not_found` consistently across HTTP 400/403/404, SSE, and WebSocket failures instead of retrying or returning a generic upstream error.
- Treat Codex audio validation failures as terminal invalid requests on every transport.
- Preserve `policy_capacity_unavailable` as a distinct retryable capacity failure, including upstream `Retry-After` advice and downstream 529 retry semantics.

### Changed

- Simplified automatic ChatGPT WebSocket fallback to a one-way transition: after a fallback-eligible WebSocket failure, the provider instance remains on HTTP/SSE until it is reloaded, matching current Codex session behavior without cooldown recovery state.

## v5.0.0 - 2026-11-02

### Breaking

- Renamed the product, repository, Rust crates, release artifacts, binary, CLI command, and runtime paths from `claude-proxy` to `aisub2api`.
- Moved the canonical configuration directory to `~/.config/aisub2api` and the model capability cache to the platform cache directory under `aisub2api`.

### Changed

- Repositioned the project around its primary job: exposing ChatGPT/Codex and GitHub Copilot subscriptions through Anthropic- and OpenAI-compatible APIs. Multi-provider routing remains available as a supporting capability.
- Updated the CLI help, TUI labels, installers, release workflow, diagnostics script, documentation, and architecture metadata to use the single canonical name `aisub2api`.

### Migration

- On first CLI startup, if the new state directory does not exist, `aisub2api` atomically moves the legacy configuration and cache directories to their new locations. OAuth tokens, metrics, logs, and cached model capabilities are retained.
- If old and new state directories both exist, `aisub2api` does not merge or overwrite either directory and prints a warning. Resolve the duplicate state explicitly before continuing.

## v4.0.3 - 2026-10-17

### Added

- Added ChatGPT fallback capabilities for GPT-6 Sol, GPT-6 Luna, and GPT-6.1 Sol, including Responses Lite, image input, reasoning aliases, and the Codex catalog's 272K default context.

### Fixed

- Preserve server retry advice in HTTP, Responses SSE, and WebSocket errors. HTTP delays over five seconds are returned to the caller without an early local retry.
- Classify throttling, credit/spend limits, and Flex capacity failures correctly. Explicit Flex configuration survives catalogs that omit it; capacity failures return HTTP 503 with `x-should-retry: false` before streaming starts.
- Report unknown incomplete-response reasons as errors on translated streams while preserving native terminal events and usage. Release terminal SSE connections without waiting for upstream socket closure.
- Share the scoped ChatGPT `__oailb` routing cookie between HTTP and secure WebSocket transports, including rejected handshakes.
- Partition WebSocket connections and continuations by credential ownership and routing configuration, preventing reuse across different owners with the same account identifier.

### Changed

- Aligned with Codex `e790ce271` and added coverage for incremental tool catalogs, numeric reasoning, image file references, partial answers, and encrypted output replay. Existing default model and implicit service-tier behavior remain unchanged.

### Validation

- Passed all 617 workspace tests, formatting checks, and Clippy with warnings denied. Provider validation used local mocks; real ChatGPT model access and Flex availability were not tested.

## v4.0.2 - 2026-09-09

### Added

- Added GPT-6 Astra capabilities and Responses routing for OpenAI Messages requests, including reasoning aliases and verbosity. ChatGPT's Astra fallback uses the Codex catalog's 272K default context and Responses Lite settings.
- Added per-client storage for the ChatGPT backend's `__oailb` routing cookie, restricted to known HTTPS ChatGPT hosts and normal cookie scope and expiration rules.

### Fixed

- Close idle upstream Responses connections when the last consumer disconnects, while preserving streams still used by other consumers of a shared request.
- Bind model caches to provider and authentication identity, reject stale refresh results after identity changes or provider replacement, and preserve cache reuse across known-owner token rotation.
- Reconstruct native Responses output from streamed deltas when terminal output is empty.

### Changed

- Upgraded persisted context capability caches to format v2. Older entries are refreshed automatically; the authentication token storage format is unchanged.
- Updated the Codex upstream alignment skill to synchronize its reference checkout with the remote as the source of truth.

### Validation

- Passed all 602 workspace tests, formatting checks, and Clippy with warnings denied. Provider validation used local mocks.

## v4.0.1 - 2026-09-04

### Added

- Added provider-scoped Responses capability details to `/v1/models`, including streaming, state, storage, input-shape, Structured Outputs, and unsupported-parameter declarations.
- Added `provider` and `qualified_id` to model-list entries so clients can select the advertised provider contract explicitly.

### Fixed

- Normalized public string `input` requests and Responses Lite invariants before forwarding native Responses requests to the ChatGPT/Codex backend.
- Removed the unsupported `max_output_tokens` field only on the ChatGPT native Responses path while preserving it for native OpenAI providers.
- Verified ChatGPT Structured Outputs end to end and added regression coverage for JSON Schema request passthrough and provider-specific normalization.

## v4.0.0 - 2026-09-04

### Breaking

- Changed `POST /v1/responses` into a native, streaming-only Codex Responses endpoint. It now requires `stream: true`, routes only to OpenAI or ChatGPT provider types, and no longer translates requests through the Anthropic Messages representation.
- Removed non-streaming and non-native provider compatibility from `/v1/responses`; use `/v1/chat/completions` or `/v1/messages` for those workflows.

### Added

- Preserved Responses Lite items, durable configuration updates, namespaced tool output, V2 compaction controls, unknown future request fields, native SSE failure events, and selected Codex response headers end to end.
- Added `GET /v1/responses` with HTTP 426 so Codex can immediately fall back from its optional WebSocket transport to HTTP streaming.

## v3.0.6 - 2026-08-19

### Changed in v3.0.6

- Defaulted GPT-5.6 ChatGPT/Codex model capabilities to the Codex catalog's 872K supported context window.
- Prefer `max_context_window` for GPT-5.6 remote model metadata while preserving explicit capability overrides and the active-window behavior for other models.
- Updated virtual-context preflight thresholds and ChatGPT capability documentation for the 872K default.

## v3.0.5 - 2026-08-13

### Fixed in v3.0.5

- Reconstructed non-streaming OpenAI Chat Completions and Responses output from accumulated deltas when an upstream terminal Responses event omits its `output`, while preserving native response metadata.
- Normalized Responses web-search domain filters across compatible request shapes.
- Queued local concurrency without retry storms when all provider capacity is busy.
- Bounded proxy stream frames and non-streaming response memory, with explicit idle, overall, and unfinished-tool safeguards.

## v3.0.4 - 2026-08-12

### Added in v3.0.4

- Added a source-preserving provider event envelope so upstream Responses events can retain their native protocol semantics alongside the normalized Anthropic view.
- Added native Codex Responses encoders for OpenAI Responses and Chat Completions, including parallel tool calls, delayed tool metadata recovery, reasoning content, web search, and exact usage details.

### Changed in v3.0.4

- Removed the lossy Codex Responses to Anthropic to OpenAI conversion path for OpenAI-compatible downstream endpoints.
- Preserved native Responses output items, identifiers, statuses, sequence numbers, encrypted reasoning, custom tools, and web-search sources for both streaming and non-streaming clients.
- Restored request-side tool names and call identifiers recursively in native upstream response events.

## v3.0.3 - 2026-08-10

### Added in v3.0.3

- Added OpenAI client setup examples and exposed the client-ready OpenAI Base URL plus compatible endpoints in the TUI server settings page.
- Added canonical Codex turn metadata and routing hints to ChatGPT HTTP and WebSocket requests, including distinct prewarm and compaction request kinds.
- Added configurable connection-specific retry limits and exponential backoff (`connection_max_attempts`, `connection_base_delay_ms`, and `connection_max_delay_ms`).

### Changed in v3.0.3

- Aligned Responses Lite requests with the latest Codex wire format by moving instructions and direct tools into `input`, using `additional_tools`, and grouping function/custom tools under the `functions` namespace.
- Extended the ChatGPT model catalog contract with parallel-tool, auto-compaction, and effective-context-window capabilities, and now uses those limits for request shaping and virtual-context preflight.
- Separated connection-establishment retries from ordinary request retries so transient connect failures no longer consume the normal retry budget.

## v2.0.10 - 2026-06-26

### Fixed in v2.0.10

- Disabled ChatGPT/Codex Responses Lite by default for `gpt-5.5` so requests no longer send the unsupported internal Responses Lite header unless explicitly forced by configuration.

## v2.0.9 - 2026-06-18

### Added in v2.0.9

- Added ChatGPT/Codex prompt-cache and stable-conversation-id observability fields, persisted in request observability history without storing raw cache keys or conversation IDs.
- Added upstream `retry-after-ms` support for OpenAI-compatible retry delays and upstream error metadata.

### Changed in v2.0.9

- Updated Codex-family OpenAI-compatible model metadata to advertise a 272k context window instead of the GPT-5 default.
- Treat OpenAI Chat Completions and Responses streams that end before a terminal finish event as upstream network failures instead of successful truncated streams.
- Avoid retrying quota, billing, hard-limit, and payment-related 429 responses while preserving retries for ordinary transient rate limits.
- Respect Copilot `thinking.type = "disabled"` by omitting thinking metadata even when an extra output effort hint is present.

## v2.0.8 - 2026-06-09

### Added in v2.0.8

- Added ChatGPT/Codex Responses Lite observability, persistence, and dashboard counters for Responses Lite requests, WebSocket usage, continuation usage, and continuation saved bytes.
- Added default-on ChatGPT/Codex standalone Bash tool conversion with `chatgpt.standalone_tools` rollback support.

### Changed in v2.0.8

- Changed ChatGPT/Codex Responses Lite from a provider-wide boolean to a capability-driven `auto` / `on` / `off` policy with backward-compatible legacy bool parsing and per-model capability overrides.
- Aligned Responses Lite request contracts with Codex behavior by applying Lite HTTP/WebSocket markers, `reasoning.context = "all_turns"`, and `parallel_tool_calls = false` only when the effective Lite decision is enabled.

## v2.0.7 - 2026-06-07

### Changed in v2.0.7

- Updated the ChatGPT/Codex model catalog to match Pi 0.78.1 `openai-codex` availability: `gpt-5.5`, `gpt-5.4`, `gpt-5.4-mini`, and `gpt-5.3-codex-spark` remain selectable, while removed backend models `gpt-5.3-codex` and `gpt-5.2` are no longer offered.
- Changed the ChatGPT provider fallback/default example model from `gpt-5.3-codex` to `gpt-5.5`.

## v2.0.6 - 2026-06-02

### Added in v2.0.6

- Added ChatGPT/Codex Fast Mode support via `chatgpt.fast_mode`, sending Codex `service_tier = "priority"` when no explicit runtime or request-level service tier is configured.
- Added an experimental, default-off `chatgpt.websocket_prewarm` option for native Codex-style WebSocket prewarm: the provider sends a `generate=false` warmup request, caches the completed warmup response id, and lets the first matching real WebSocket request reuse it with empty `input`.

### Changed in v2.0.6

- Exposed a ChatGPT-only `Codex Fast Mode` toggle in the TUI provider detail pane.
- Preserved safe fallback behavior for ChatGPT Auto transport when WebSocket prewarm fails before a real response starts, falling back to SSE without leaking transport-only prewarm fields.

## v2.0.5 - 2026-05-30

### Fixed in v2.0.5

- Normalized Anthropic `messages[]` entries with `role: "system"` into the top-level `system` field so newer Claude Code clients no longer fail with deserialization 422/400 errors.

## v2.0.4 - 2026-05-29

### Changed in v2.0.4

- Improved TUI model selection for Anthropic-compatible and custom providers by always offering manual model entry and falling back to manual entry when dynamic model discovery fails.
- Changed Anthropic-compatible provider tests to use a minimal chat probe with the configured provider model instead of relying on model-list auth verification.

## v2.0.3 - 2026-05-29

### Fixed in v2.0.3

- Fixed Windows TUI input pasting for provider API keys and other edit fields by handling `Ctrl+V`, `Shift+Insert`, and right-click paste through the system clipboard when bracketed paste events are not emitted.

## v2.0.2 - 2026-05-29

### Changed in v2.0.2

- Simplified TUI custom provider creation to a single Custom option instead of separate OpenAI-compatible and Anthropic-compatible entries.
- Custom providers now get unique default names (`custom`, `custom-2`, ...), can be renamed from the provider detail pane, and can switch compatibility between OpenAI-compatible and Anthropic-compatible after creation.

## v2.0.1 - 2026-05-29

### Fixed in v2.0.1

- Fixed pasting into Windows TUI edit inputs, including provider API key/base URL/proxy fields, by enabling bracketed paste handling and inserting paste payloads into the active input overlay.

## v2.0.0 - 2026-05-28

### Fixed in v2.0.0

- Surface ChatGPT `context_length_exceeded` SSE/WebSocket error frames as request-too-large failures, returning HTTP 413 for non-stream aggregate requests instead of retry-amplifying them as generic 502 Bad Gateway responses.
- Treat Responses `type: "error"` stream frames as provider errors so upstream prompt/context failures do not get converted into malformed successful streams.
- Reduce false `prefix_mismatch` WebSocket continuation misses by allowing safe delta inference when clients omit or reformat cached assistant/function-call output while preserving the cached user/tool-input prefix check.
- Shorten cached ChatGPT WebSocket connection idle reuse from 300s to 60s to avoid stale connection reuse and Broken pipe fallback after longer idle gaps.

### Changed in v2.0.0

- ChatGPT continuation diagnostics should now remain near small delta payloads after reconnect/redeploy, with full-history fallback reserved for true prefix/body/account/model mismatches.
- Request observability for overlong ChatGPT prompts records provider/request-too-large failures instead of stream/network failures where the upstream error is classifiable.

## v1.3.10 - 2026-05-28

### Fixed in v1.3.10

- Bound ChatGPT WebSocket continuation state to concrete cached connection IDs to prevent stale `previous_response_id` reuse under concurrent sessions.
- Invalidated continuation state when reused WebSocket connections fail, abort, or cannot be re-cached.
- Disabled delta continuation on new WebSocket connections and improved continuation/cache diagnostics with connection IDs.

### Changed in v1.3.10

- Raised default stream idle timeout from 120s to 300s for long `gpt-5.5` high-reasoning turns.
- Raised default tool-use terminal timeout from 30s to 120s.
- Added ChatGPT upstream/downstream thinking stream diagnostics and request IDs on stream watchdog logs.

## v1.3.9 - 2026-05-28

### Changed in v1.3.9

- Added ChatGPT stable synthetic session fallback so WebSocket continuation and prompt cache keys are present even when clients omit explicit session metadata.
- Improved ChatGPT WebSocket continuation caching for reasoning responses and terminal events without output payloads, allowing follow-up turns to send `previous_response_id` plus delta input instead of full history.
- Added continuation send-body byte diagnostics to show the actual upstream WebSocket payload size after delta compaction.

## v1.3.8 - 2026-05-28

### Changed in v1.3.8

- Updated ChatGPT/Codex Spark metadata to use its observed 128k context window.
- Made ChatGPT SSE response-header waits shorter and disabled default ChatGPT 429 retries to avoid hiding account/quota limit responses behind provider retries.

## v1.3.7 - 2026-05-28

### Changed in v1.3.7

- Removed the ChatGPT SSE/HTTP `previous_response_id` continuation reuse added in v1.3.6; continuation remains limited to the WebSocket transport.
- Removed proactive pre-send ChatGPT request compaction; prompt-too-long shrinking now only happens after an upstream prompt-too-long response.
- Relaxed ChatGPT model capability metadata for sampling and stop-sequence parameters so clients are not rejected before provider-side request normalization.

## v1.3.6 - 2026-05-27

### Added in v1.3.6

- Added a ChatGPT tool-schema budget guard that fails fast with an actionable ToolSearch hint before oversized tool catalogs are sent upstream.

### Changed in v1.3.6

- ChatGPT SSE/HTTP requests can now reuse safe `previous_response_id` continuation state and send only delta input when WebSocket transport is unavailable.
- ChatGPT request bodies that approach the known model context window are proactively compacted before the first upstream send, reducing avoidable prompt-too-long retries.

## v1.3.5 - 2026-05-27

### Added in v1.3.5

- Added prompt-content-free ChatGPT/OpenAI request payload diagnostics for tool count, total tool schema bytes, largest tool schema, and top tool schema contributors.

### Changed in v1.3.5

- Claude Code settings sync now defaults `ENABLE_TOOL_SEARCH=true` for proxy-backed sessions, including during `aisub2api server start`, while preserving an explicit user override.
- Improved Anthropic streaming correctness by decoding complete SSE frames before forwarding events.
- Added anti-buffering headers to SSE responses to discourage intermediary response buffering.

## v1.3.4 - 2026-05-27

### Added in v1.3.4

- Added configurable SSE stream safeguards for Claude Code long sessions, including heartbeat, idle timeout, overall timeout, and conservative unfinished `tool_use` timeout handling.
- Added prompt-content-free active stream diagnostics in `/admin/metrics` for currently open streams.

### Changed in v1.3.4

- Improved Anthropic and Copilot provider streaming idle handling so stalled upstream streams fail with explicit timeouts instead of hanging indefinitely.

## v1.3.3 - 2026-05-27

### Removed in v1.3.3

- Removed the `aisub2api completions` command and shell-completion documentation.

## v1.3.2 - 2026-05-27

### Added in v1.3.2

- Added `aisub2api clean` to remove local log files and the persisted `metrics.db` SQLite database files, with daemon-running protection by default.
- Added `aisub2api logs` to stream the active or explicitly selected log file in real time from the terminal.

## v1.3.1 - 2026-05-27

### Fixed in v1.3.1

- ChatGPT WebSocket connections now honor `HTTPS_PROXY` / `ALL_PROXY` when no provider proxy is configured, while preserving provider proxy priority and `NO_PROXY` bypass behavior.

## v1.3.0 - 2026-05-26

### Added in v1.3.0

- Added dedicated ChatGPT/Codex model capability metadata and richer Responses request options for Codex-style requests.
- Added configurable ChatGPT transport selection with Responses WebSocket support, automatic SSE fallback before the first upstream event, and completed WebSocket connection reuse.
- Added WebSocket-only ChatGPT continuation support using safe `previous_response_id` delta input when the request body, account, model, and stable client conversation key all match.
- Added continuation regression coverage for prefix/body/account mismatches, terminal failures, downstream aborts, same-key busy overlaps, auto-transport fallback, and function-call/tool-result deltas.

### Changed in v1.3.0

- Improved ChatGPT/Codex prompt cache key generation to avoid unsafe shared thread-id fallbacks and prefer stable request-scoped sources.
- Improved cached-token usage accounting so cache reads and writes are reflected consistently in provider metrics, admin totals, and the TUI.
- Improved ChatGPT WebSocket startup behavior to honor configured HTTP proxies and extra CA certificates where supported.

## v1.2.1 - 2026-05-24

### Added in v1.2.1

- Added canonical model capability contract metadata for internal routing and compatibility validation.

### Changed in v1.2.1

- Updated local tooling ignore rules to keep CI/build outputs out of version control and simplify release preparation.

## v1.2.0 - 2026-05-22

### Added in v1.2.0

- Added provider runtime policy controls for OpenAI/ChatGPT upstream retries, timeouts, extra request configuration, and OpenAI request options while preserving prior defaults.
- Added provider-side streaming metadata capture so OpenAI Chat Completions, OpenAI Responses, and ChatGPT Responses final usage/model/request metadata can be recorded without changing Anthropic-compatible SSE output.
- Added safe upstream diagnostics for provider errors, including upstream status, request id, retry-after, and provider health metadata.
- Added explicit ChatGPT/Copilot provider login flow and non-interactive server-mode auth-needed errors when ChatGPT tokens are missing.
- Added provider-aware model cache status to admin metrics and `POST /admin/models/refresh` for explicit cache refreshes.
- Added OpenAI Responses request alignment for safe `service_tier`, `prompt_cache_key`, boolean `parallel_tool_calls`, and supported `text.verbosity` options.

### Changed in v1.2.0

- Improved OpenAI/ChatGPT streaming token accounting so persisted usage can include final provider usage metadata.
- Improved ChatGPT request-size diagnostics near known context limits without blocking requests solely on estimation.
- Improved non-streaming Responses conversion coverage for reasoning summaries, refusal content, and incomplete `max_tokens` stop reasons.

## v1.1.2 - 2026-05-21

### Changed in v1.1.2

- ChatGPT/Codex and Copilot `/responses` requests now omit `max_output_tokens` by default so only public OpenAI Responses requests keep that field.
- Removed the ChatGPT/Codex retry fallback for upstream `Unsupported parameter: max_output_tokens` responses; output limits are now handled by not sending that unsupported field on backends that do not use it.

## v1.1.1 - 2026-05-21

### Fixed in v1.1.1

- ChatGPT/Codex requests now retry once without `max_output_tokens` when the upstream backend responds with `Unsupported parameter: max_output_tokens`. Backends that support the field still receive it on the first request, preserving output-budget control where available.
- ChatGPT upstream error mapping now reads top-level `detail` messages in addition to OpenAI-style `error.message`, so unsupported-parameter failures surface as clearer client errors if retry fallback cannot recover.

## v1.1.0 - 2026-05-21

This release focuses on ChatGPT/Codex compatibility, output-budget resilience, and safer production diagnostics. It is backward compatible with v1.0.5.

### Added in v1.1.0

- ChatGPT/Codex request metadata parity for `/responses` requests: Codex-style `originator`, `User-Agent`, `session-id`, `thread-id`, `x-codex-window-id`, optional `ChatGPT-Account-Id`, and native `client_metadata`.
- ChatGPT requests now default to Codex-style `originator` and `User-Agent`, using local `codex --version` when available and a nonzero fallback otherwise; `originator` and `user_agent` remain available as explicit overrides under `[providers.<name>.chatgpt]`.
- Responses custom tool-call parity: `custom_tool_call` output items and `response.custom_tool_call_input.delta` / `.done` stream events are converted into Anthropic-compatible `tool_use` events.
- Native-shape ChatGPT/Codex fixtures for request bodies, headers, successful SSE, incomplete SSE, failed SSE, rate-limit SSE, function tool-call SSE, and custom tool-call SSE.
- Prompt-content-free ChatGPT upstream observability logs for request identity, upstream request/response ids, upstream model headers, terminal SSE stop reasons, rate-limit summaries, request body size, and requested/effective output-token budgets.
- Advanced Codex parity decision notes for turn-state replay, Responses WebSocket transport, FedRAMP/residency routing, and account-specific routing.

### Changed in v1.1.0

- Fresh oversized tool results are now bounded with head/tail retention before being forwarded to Responses, reducing the chance that one large tool output breaks a Claude Code turn.
- ChatGPT Responses `max_output_tokens` is clamped against known model output limits, including the common `gpt-5.4-mini` 16,384-token ceiling.
- ChatGPT upstream output-limit failures are normalized into clearer Anthropic-compatible `max_tokens` guidance while preserving the correct 400/413 response classes.
- Workspace package metadata now points to the actual repository, `https://github.com/MorseWayne/aisub2api`.

### Notes

- Responses WebSocket transport is intentionally not enabled in this release. The audited Codex implementation treats WebSocket as a separate provider capability, so this release keeps the HTTP SSE path stable.
- No private FedRAMP or residency headers are invented. Residency routing will be added only after an upstream contract is known.
