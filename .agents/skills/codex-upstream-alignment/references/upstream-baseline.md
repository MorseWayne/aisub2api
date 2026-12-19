# Reviewed Upstream Baseline

- Codex repository: `https://github.com/openai/codex.git`
- Reviewed commit: `8aedba0c4f5e0f52abb8e49388d9cc8b1f84ec1e` (official `openai/codex` main, read remotely).
- Reviewed at: `2026-12-19` (`Asia/Shanghai`). Previous reviewed commit: `af624ee136ac4320981eed98df146bd1242ed202`.
- Screened 430 commits between those revisions for ordinary clients of the proxy. Compared the bundled catalog at both ends and at `rust-v0.179.0`; all 15 model records matched.
- Applied to aisub2api `v6.0.17` (`983b696`) plus the working-tree changes. The local Codex checkout was not updated in this review; its last sync is recorded separately below.
- Previous review: [2026-12-12 Codex upstream alignment](../../../../docs/reviews/2026-12-12-codex-upstream-alignment.md).

## Checkout Synchronization

- Fetched target: `origin/main`, resolved to `af624ee136ac4320981eed98df146bd1242ed202`.
- Local checkout `before_sha`: `91424c4884a2e1ce5772602d39444d7501ab3c74`.
- Local checkout `after_sha`: `af624ee136ac4320981eed98df146bd1242ed202`.
- Last completed synchronization: `2026-12-12` (`Asia/Shanghai`).
- Ran `git reset --hard <fetched_sha>` and `git clean -fd` on the clean Codex reference checkout. HEAD matches the fetched target. Local edits and untracked files replaced: zero.

## Known Contract

- The inference engine accepts stateless JSON and SSE on `/v1/responses` for OpenAI and ChatGPT providers. ChatGPT still streams upstream. Downstream WebSocket probes return 426.
- OpenAI preserves native request fields. ChatGPT normalizes input, reasoning and Responses Lite and removes unsupported `temperature`, `top_p` and `max_output_tokens`.
- Native items preserve incremental tools, configuration updates, numeric reasoning, item IDs, image references, encrypted output, annotations, logprobs, client metadata and unknown fields.
- `/v1/models` exposes aisub2api capabilities. All eleven built-in ChatGPT models prefer the catalog maximum and default to 872K offline. GPT-6.3 Astra uses Full in Auto. The v4 cache migration drops its old v3 window entry. Explicit settings take precedence.
- Native Responses retains upstream HTTP error codes and request IDs and forwards terminal SSE `error` and `response.failed` events. Scoped and gateway spend limits are terminal HTTP 429 errors.
- Auto WebSocket fallback cools down for five minutes or longer server retry advice. Upgrade rejection with HTTP 426 lasts until provider reload.

## Implemented Alignment (2026-12-19)

- Chat now distinguishes refusal, truncated output and client-executed tools. Terminal text snapshots supply missing content, not duplicate deltas; upstream web searches do not require a local function result. Buffered Chat projects available URL citations; native Responses stays passthrough. See [Sub2API #9410](https://github.com/Wei-Shaw/sub2api/issues/9410) (the reverse direction) and [CLIProxyAPI #8066](https://github.com/router-for-me/CLIProxyAPI/issues/8066).
- Both OpenAI endpoints preserve scoped spend-limit codes. Chat distinguishes 403 or statusless stronger-sign-in failures from retryable upstream 503 errors, including midstream machine codes ([Codex #67964](https://github.com/openai/codex/pull/67964)). No retry budget was raised.
- OpenAI-family upstreams keep mid-conversation instructions in position. Messages-only upstreams retain their existing top-level system representation. Only native ChatGPT fills an absent cache key from an explicit client session header. The derived key is scoped to the local process, provider and caller credential; send an explicit key for continuity across restarts. No session can be resumed with the cache key. Related: [CLIProxyAPI #9081](https://github.com/router-for-me/CLIProxyAPI/issues/9081) and [Sub2API #9401](https://github.com/Wei-Shaw/sub2api/issues/9401).
- Following [Codex #68027](https://github.com/openai/codex/pull/68027), a successfully delivered HTTP/1.1 chunked Responses completion closes the application stream before bounded transport cleanup. A loopback test holds the final HTTP chunk until application EOF, then serves another request on the same TCP socket.
- Local evidence: 29 pre-change loopback requests and 22 post-change HTTP checks with isolated synthetic credentials. A separate old/new binary comparison delayed the final HTTP chunk by 50 ms: five sequential native Responses requests used five TCP connections before and one after. Two alternating session headers produced two stable derived keys in the new process. Workspace: 757 tests passed, one existing test ignored; formatting and strict Clippy passed. No production usage, cache-hit rate, latency or billing claim. Per-model ETag refresh, optional media bridges and private client metadata injection were not adopted; no model fallback or public endpoint was added.

## Implemented Alignment (2026-12-12)

- Added GPT-6.3 Astra, mapping Ultra to `xhigh` and Persistent to `disabled`. The offline recommendation remains GPT-5.6 Sol.
- Forwarded native field exclusions and request IDs. Translated ChatGPT requests negotiate stream exclusions and send the installation ID header on trusted ChatGPT destinations.
- Protected gateway spend-limit messages and rate-limit headers. Processed peer rejections during blocked uploads and isolated old connection pools during fallback.
- Verified GPT-6.3 Astra Full on one authorized subscription over native HTTP/SSE. One response returned two distinct tool calls. A high-repetition input received HTTP 400 with no code. A second, segmented input completed with 872,127 input tokens and three correct markers. The updated proxy reported 872K against the account catalog.
- Verified ten loopback probes with synthetic credentials using the 0.177.2 catalog and a simulated unavailable catalog. Cargo reported 747 passed and one ignored daemon update test. Formatting, strict Clippy and whitespace checks passed.

## Implemented Alignment (2026-11-19)

- Preserved structured native HTTP and SSE errors, including retry advice and the original native 400/403/429 status for the reviewed cases. Classified the six terminal codes from the November 15 review and scoped spend limits. An explicit 503 context error retains overload semantics, and statusless context errors retain existing recovery behavior.
- Added the two GPT-6.2 fallback entries and updated GPT-6.1 Sol. GPT-6.2 Ultra resolves to `xhigh`. The fallback uses the catalog's Lite hints, with explicit user overrides taking precedence. The existing fallback recommendation remains GPT-5.6 Sol.
- Added 1 MiB upstream WebSocket fragmentation and respected message limits carried with cached connections. Auto fallback for size applies per request before any server text on a 1009. Forced WebSocket surfaces the size error directly.
- Passed 27 local protocol probes on the newly built executable. All 694 Cargo tests passed, including the existing zstd retry behavior and new HTTP, SSE, and WebSocket regressions. Formatting and Clippy with `-D warnings` passed.

## Pre-Implementation Findings (2026-11-19)

- Ran 22 isolated loopback probes using the installed aisub2api `6.0.9` binary. Used synthetic credentials, separate config and cache directories, and local fixtures. No real provider or production deployment was used. This review updates documentation and the baseline. Existing uncommitted runtime changes were outside the runtime test scope.
- Confirmed published-catalog parsing for GPT-6.2 Sol (500K), GPT-6.2 Astra (272K), and GPT-6.1 Sol (500K), using a loopback server with the upstream bundled catalog. The built-in proxy fallback omits both GPT-6.2 models and reports GPT-6.1 Sol at 272K.
- Confirmed GPT-6.2 Sol native requests forward `reasoning.effort=ultra` with both remote and fallback discovery. The bundled Codex catalog resolves Ultra to `xhigh` at request construction. Online discovery enables the Lite-specific `reasoning.context=all_turns`; the fallback probe omits it.
- Confirmed body-only spend limits for API key, project, and organization each made three requests when OpenAI HTTP 429 retries were enabled. The API key code was mapped to retryable generic 429; project and organization 429s became generic HTTP 400.
- Confirmed native SSE `error` was re-encoded as `upstream_stream_error`, while `response.failed` preserved the error object and nested retry advice. Both terminated before a subsequent synthetic completion. This includes the newly recognized statusless policy errors and scoped spend limit errors.
- Confirmed the OpenAI and ChatGPT native request paths preserve synthetic Apps result fields. Codex supplies private result bodies only to authorized ChatGPT destinations. Real-provider acceptance and entitlement are unverified.

## Verification and Findings (2026-11-15)

- Review-only update: no aisub2api runtime source changes, commits, pushes, deployment updates, or real-provider calls in this review.
- Ran 22 isolated loopback protocol probes against the existing `bd71858` release build with synthetic credentials and independent config/cache/Claude settings directories. The temporary fixture processes were stopped after use.
- Confirmed gaps: six new terminal codes become generic translated errors; native `error` loses its original code while native `response.failed` preserves it; three HTTP 403 codes and HTTP 400 `context_length_exceeded` lose JSON machine codes; a streamed context error carrying status 503 is incorrectly classified as request-too-large.
- Confirmed native preservation of prompt-cache TTL, explicit null request-country, access programs, mixed incremental input, allocated item IDs, file-backed audio references, numeric reasoning, and hosted tool declarations. This proves passthrough, not private-backend entitlement or acceptance.
- Static gaps: upstream WS requests need bounded framing and handshake message-limit handling; optional reasoning-removal statistics are absent. Existing early-close Auto fallback partially covers size failures.
- No bundled `models.json` changes occurred in the reviewed range. Current incremental-tools routing was checked at the target revision rather than inferred from the initial PR defaults.
- Documentation diff checks passed. No runtime code changed, so the full Cargo suite was not rerun for this review. The test counts below belong to the earlier implementation.

## Implemented Alignment (2026-11-03)

- Added `gpt-6.1-terra` fallback metadata: 500K context, image input, Responses Lite, low through ultra reasoning aliases, and priority service-tier capability.
- Recognize `model_not_found` in HTTP 400/403/404 and statusless streamed/WebSocket errors while preserving the provider message.
- Recognize six audio validation codes as terminal invalid requests across all transports.
- Added `PolicyCapacityUnavailable`, preserving `Retry-After`, telemetry attribution, and retryable downstream 529 behavior without changing the requested model or service tier.
- Removed the default-off WebSocket prewarm path, standalone-tool rollback mode, provider-level boolean Responses Lite parsing, and timed WebSocket recovery state. ChatGPT requests now use one current tool shape and one-way automatic HTTP fallback.

## Historical Verification (2026-11-03)

- `cargo fmt --all` and `git diff --check` passed.
- `cargo test --locked --workspace --all-targets -- --quiet`: 618 passed (43 CLI, 32 config, 11 core, 401 provider, 112 server unit, 19 server integration tests).
- `cargo clippy --locked --workspace --all-targets -- -D warnings` passed.
- Local tests used loopback mocks and synthetic errors. No real-provider tests were performed.

## Remaining Verification Boundaries

- P3 is optional: count reasoning removals from `input_transformations` without storing encrypted contents or making diagnostic parsing fatal. Actual private-backend availability remains unverified.
- Real-provider entitlement, model lane and service-tier behavior, policy capacity failures, model-not-found variants, audio validation errors, and private Apps result acceptance remain unverified.
- Codex scopes transport cooldown to a session. The proxy shares it per provider and keeps message-size fallback request-local. The idle pool uses on-demand reads. WebSocket handshake ETags do not trigger background catalog refresh.
- The first high-repetition rejection remains unexplained. GPT-6.3 Astra WebSocket and Persistent task execution were not tested live. Persistent turn deadlines and prompts belong to the client.
- Active upstream interruption on Lite cancellation is a disabled Codex runtime feature and is not exposed by aisub2api.
- Guardian, gateway/workspace orchestration, model-owned prompt/tool templates, voice/WebRTC, image generation/file upload endpoints, remote exec-server, and app-server APIs remain outside the public proxy scope.

## Updating This File

Advance this baseline only after reviewing relevant upstream changes and verifying requested implementation. Keep synchronization separate from review completion and preserve unresolved verification boundaries.
