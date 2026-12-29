# tgpi

> Telegram bridge for the Pi coding agent — Rust implementation

## Quick Reference

| What | Value |
|------|-------|
| Language | Rust (edition 2024) |
| Framework | tgbot 0.49 |
| Runtime | smol 2, with async-compat 0.2 for Tokio-based tgbot/reqwest |
| Package Manager | cargo |
| Entry Point | `src/main.rs` (binary), `src/lib.rs` (library) |
| Test Command | `cargo test` |
| Dev Command | `cargo run` |

## Overview

tgpi is a Rust binary that bridges Telegram messages to the Pi coding agent CLI. Users send messages to a Telegram bot, which maintains persistent `pi --mode rpc` sessions and returns formatted responses. Supports per-chat sessions, service installation (launchd on macOS), and voice transcription backends.

## Architecture Overview

Three-layer design: CLI entry (`main.rs`, `cli.rs`) → Bot layer (`bot/`) → Session layer (`pi/`). Bot layer handles Telegram updates, serializes each conversation through its actor, sends Telegram writes through typed per-chat outbox lanes, streams the answer, the reasoning and each tool call, and keeps one pinned status message per chat. Session layer abstracts Pi agent interactions via `PiSession` trait (backed by persistent RPC sessions; one-shot CLI remains for model catalog operations). Support modules provide TOML + env config loading, platform-aware path resolution, error handling, durable chat and session state in a Turso (pure-Rust SQLite) database, the pi status line, and platform-specific service installation.

## Key Modules

| Module | Path | Purpose |
|--------|------|---------|
| `bot/` | `src/bot/` | Update handler, commands, per-chat state, transport, progress stream, status message, forum topic titles |
| `bot/outbox.rs` | `src/bot/outbox.rs` | Typed per-chat Telegram outbox: functional and cosmetic lanes, coalescing, deadlines, retries |
| `pi/` | `src/pi/` | Pi agent session management (trait + RPC impl + registry + tree + notes) |
| `install/` | `src/install/` | Gateway service installation for launchd (macOS) |
| `voice/` | `src/voice/` | Voice message transcription (3 backends, only OpenAI wired) |
| `cli.rs` | `src/cli.rs` | CLI argument parsing (clap) |
| `config.rs` | `src/config.rs` | TOML + env config loading, validation |
| `store.rs` | `src/store.rs` | Durable state in `state.db` (Turso): `sessions` rows with last-use stamps and retention, `chats` rows binding a chat key to a session path, status message id, and topic title |
| `status.rs` | `src/status.rs` | The pi status line from a session file: token totals, cache hit, cost, context use |
| `title.rs` | `src/title.rs` | Names a session after its first prompt (`session_info` entry) |
| `version.rs` | `src/version.rs` | Version plus git commit, stamped by `build.rs` |
| `error.rs` | `src/error.rs` | `stacked_errors` result alias, root error types, friendly display |
| `format.rs` | `src/format.rs` | Markdown → Telegram HTML for every answer |
| `paths.rs` | `src/paths.rs` | Platform-aware path resolution |

## Tech Stack

| Category | Choice | Version |
|----------|--------|---------|
| Language | Rust | edition 2024 |
| Async Runtime | smol | 2 |
| Tokio bridge | async-compat | 0.2 |
| Telegram Bot | tgbot | 0.49 |
| HTTP Client | reqwest | 0.13 (json, multipart, socks, rustls) |
| CLI | clap | 4 (derive) |
| Error Handling | stacked_errors | 0.8 |
| Logging | log + env_logger | 0.4 + 0.11 |
| Config | dotenvy + toml | 0.15 + 0.8 |

Release profile: `panic = "abort"`, `opt-level = "z"`. Because a panic aborts the process instead of unwinding, Pi cleanup on that path cannot run in the dispose code; every Pi child instead carries a parent-death signal (`SIGTERM`) armed before exec — `PROC_PDEATHSIG_CTL` on FreeBSD, `PR_SET_PDEATHSIG` on Linux. Other platforms have no kernel equivalent and rely on the dispose path alone.

## Commands

```bash
# Build
cargo build --release

# Run
cargo run -- start      # Start the bot (default)
cargo run -- setup      # Print the config template
cargo run -- status     # Show installation status
cargo run -- gateway start|stop|restart

# Test
cargo test

# Environment
cp tgpi.toml ~/.pi/tgpi/config.toml  # TOML config (primary)
cp .env.example .env                     # Or use .env as fallback
```

## Conventions

- **Config resolution**: `TGPI_CONFIG` env → `./tgpi.toml` → `~/.pi/tgpi/config.toml`; env vars override individual TOML fields
- **Validation**: run tests after code changes. Do not block large refactors on Clippy lints; CI or a later clean session handles them. Never claim Clippy is clean without a fresh run.
- **Error handling**: every fallible function returns `stacked_errors::Result` (`crate::error::Result`) and wraps errors with `.stack()`/`.stack_err()`; no custom error enums or plain `Result<_, E>` error variants. Unhandled errors propagate with the stack intact.
- **Session management**: per-topic actor-owned `SessionRegistry::fork`; root registry is control-only. Owner disposes before `Exited`; failed disposal retains the owner for retry. A panic is global by design (`panic = "abort"`) and is raised only when continuing is impossible — do not add per-actor panic recovery or `catch_unwind`. `pi::process::command` also arms a parent-death signal in the child, so a death without dispose (`panic = "abort"`, `SIGKILL`) still stops Pi: the signal reaches the direct child, and the child's stdin closes with the dead parent so it exits on EOF. Descendants are covered only as far as that shutdown and the dispose path reach; a descendant outside Pi's process group is not covered.
- **Default model**: Pi global `settings.json` is the only source for new processes. General `/model` writes it under the Pi-compatible lock with readback; topic `/model` remains session-only. Legacy tgpi startup `pi.model` / `PI_MODEL` override is ignored.
- **Conversation actors**: serialize updates per full chat/thread key; active text uses RPC steering. Session startup is payload-driven: restore for valid session-requiring updates, fresh-if-unbound for topic initialization, skip for control/invalid updates.
- **Outbox**: every Telegram write goes through `bot/outbox.rs`; producers enqueue without awaiting network I/O. Functional and cosmetic lanes each preserve per-chat ordering; cosmetic updates coalesce and have short deadlines, so they cannot delay functional messages.
- **Streaming**: `PiEvent` enum + mpsc channel; `TurnPrinter` sends rich turn messages through the outbox
- **Status message**: one pinned message per chat key, edited in place; `/clear` posts a fresh one
- **Proxy**: set on the shared `reqwest::Client` in `bot/mod.rs`, not via env vars

## Public Interfaces

### CLI Commands

| Command | Description |
|---------|-------------|
| `tgpi start` | Start the Telegram bot (default) |
| `tgpi setup` | Print the `tgpi.toml` template (interactive setup is not implemented) |
| `tgpi status` | Show version, config, service status |
| `tgpi gateway start/stop/restart` | Install and control the background service |

### Telegram Bot Commands

| Command | Description |
|---------|-------------|
| `/start` | Show the General command keyboard; ignored in topics |
| `/help` | Show the same static help in General and topics |
| `/new` | Create a new topic with a fresh session |
| `/clear` | Reset the current topic's session |
| `/sessions` | List and switch sessions |
| `/handback` | Resume session in terminal |
| `/abort` | Cancel running operation |
| `/retry` | Re-send last prompt |
| `/model [filter]` | General: global default picker; topics: session model picker |
| `/context` | Show session stats |
| `/tree` | View conversation tree |

## Gotchas

- **Dead code**: `commands/tree.rs` defines `cmd_branch` and `cmd_label` stubs not wired into the `Command` enum
- **Bootstrap path**: `PI_SESSION_PATH` is reserved by the first eligible topic. Failure releases the reservation; successful creation and persistence consume it. `/new` and `/clear` bypass it.
- **Unimplemented features**: voice Parakeet/Sherpa-ONNX backends are stubs, `stats()` returns zeros, `set_model()` is a no-op, `tgpi setup` only prints a template
- **Gateway status**: service running check is still a stub (`running: false`)
- **Tests**: 96 `#[test]` functions across 16 files (config, status, store, title, version, transport, keyboard, progress, model, tree, session file, note, format); no integration tests
- **Version stamping**: `build.rs` sets `TGPI_VERSION` = `<cargo version>+<short sha>[-dirty]`; `src/version.rs` re-exports it. The startup log line carries `commit=` and `dirty=`. Without `.git` the version falls back to the plain package version. A debug build reports `-dirty` until the tree is committed; `-dirty` also flips on untracked files.
- **Retries**: startup (webhook clear + command menu) retries forever with exponential backoff (4s, capped at 4^6); if `LongPoll::run` returns, the bot restarts polling up to 5× with a 3s delay — this covers a competing instance's 409 Conflict
- **Status message**: one pinned message per chat key, created on the first turn and edited after that; `/clear` forgets it and posts a fresh one for the new session, leaving the old message in the chat. `🌀` marks an active LLM run and `💤` idle; refreshes follow Pi turn/usage events and run completion, not tool steps. `update_every` and `TGPI_STATUS_EVERY` are deprecated compatibility settings. The text carries pi's footer numbers on the first line (a new idle session shows `💤 ↑0 ↓0 $0.000 ?/?`), the model and the 📊 session tag at the end of the second line, and every number in monospace. Pinning needs `can_pin_messages` in supergroups; a failed pin only logs, the message is still edited. There is no `/status` command; the message maintains itself.
- **smol → tokio bridge**: tgbot/reqwest need a Tokio reactor. Wrapping `bot::run` in `block_on(Compat::new(..))` is not enough — every `smol::spawn`ed future that touches them must also be wrapped: `smol::spawn(Compat::new(async move { .. }))`. Otherwise a smol worker thread panics with `there is no reactor running` in hyper-util's DNS resolver. Same pattern as rsstg and diggabot.
- **No Docker**: the Dockerfile and docker-compose.yml were removed; deploy with `cargo build --release` plus `tgpi gateway start`.

---

*Original analysis generated by /init-local on 2026-06-05; rewritten 2026-12-11 to match the smol + tgbot stack.*
