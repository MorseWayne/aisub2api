# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build / Test / Lint

```bash
cargo build --release          # Release binary at target/release/aisub2api
cargo run -- <subcommand>      # Run the CLI
cargo test                     # All tests
cargo test -p aisub2api-server  # Single crate
cargo clippy -- -D warnings   # Lint (CI gate)
cargo fmt --check              # Format check
```

## Architecture

The Rust 2024 workspace builds one binary from seven crates.

- **aisub2api-core** defines model capabilities, marker settings and API error envelopes.
- **aisub2api-protocol** owns native Messages, Chat and Responses documents, direct request projections, native frames, lifecycle checks and output encoding. It has no network dependency.
- **aisub2api-engine** binds the provider, endpoint and model with an ExecutionPlan. It owns the Provider interface, retry decisions, timeouts and request-scoped projections.
- **aisub2api-config** loads and validates TOML configuration, aliases and runtime policies.
- **aisub2api-providers** implements the engine ports for ChatGPT, Anthropic and OpenAI-compatible endpoints. It owns authentication, provider-specific wire policy and transport pools.
- **aisub2api-server** handles Axum admission, streaming delivery, management routes, hot reload, metrics and SQLite persistence.
- **aisub2api-cli** provides the CLI, updater, service manager and TUI.

## Data flow

The three inference routes enter `routes::execute`. Each request has separate permits and an independent upstream stream. The plan selects the endpoint before translating. A frame has a single protocol representation. The execution engine checks the upstream lifecycle before projection and the HTTP adapter accounts for delivery exactly once. Keep prompt-cache routing and WebSocket continuation identity separate.

Run `cargo test --locked --workspace --all-targets` and `cargo clippy --locked --workspace --all-targets -- -D warnings`. The synthetic SDK and WebSocket checks run via `python3 scripts/inference-contracts.py target/release/aisub2api` after a release build. They require aiohttp, httpx, openai and zstandard.

## Project Workflow

- Classify work by the global Level 0–3 risk model.
- Level 2 work uses a short session todo; Level 3 work plans first and includes a focused review. Do not use or maintain Workflow Ledger or `.claude/WORKFLOW.md`.
- After code changes, provide a structured summary covering changed files, validation performed, known gaps, and commit status.
- Do not create a Git commit until the user has reviewed the completed and validated changes and explicitly confirms the commit.
- Preserve unrelated user changes in the working tree and keep validation proportional to the touched behavior.

## Code Intelligence

- Use CodeGraph when it materially improves understanding of unfamiliar code, execution flows, dependencies, or change impact.
- CodeGraph is optional rather than a pre-edit or pre-commit gate. If it is unavailable, stale, or unhelpful, continue with LSP, direct file reads, and targeted source search.
- Before changing central or high-risk behavior, inspect relevant callers, callees, tests, and request flows using the most effective available tools, then report material risk to the user.
- Use symbol-aware tooling for non-trivial renames; avoid blind repository-wide replacement.
