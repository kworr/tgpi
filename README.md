# tgpi

[![Crates.io](https://img.shields.io/crates/v/tgpi?style=flat-square&logo=rust)](https://crates.io/crates/tgpi)
[![Rust](https://img.shields.io/badge/rust-1.85+-ed8225?style=flat-square&logo=rust&logoColor=white)](https://rust-lang.org)
[![License](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-macOS%20·%20Linux-8B5CF6?style=flat-square)]()

**Telegram bridge for the Pi coding agent.** Send messages to a Telegram bot, get streamed responses from `pi` CLI. Built on smol + tgbot. Supports per-topic sessions, voice transcription, image processing, and background service management.

[🔧 Quick Start](#quick-start) · [📡 Commands](#commands) · [⚙️ Configuration](#configuration) · [🏗️ Architecture](#architecture) · [🔧 Building](#building)

## Quick Start

```bash
# Install from crates.io
cargo install tgpi

# Create config
mkdir -p ~/.pi/tgpi
cat > ~/.pi/tgpi/config.toml << 'EOF'
[telegram]
bot_token = "your-bot-token"
allowed_user_ids = [your-user-id]

[pi]
tool_verbosity = "summary"
EOF

# Run
tgpi start
```

### Telegram setup

tgpi answers in a **forum supergroup** (Topics enabled) and in **private chats**.
In a private chat with Telegram topic mode enabled, each topic has its own session; without topic mode, the whole private chat shares one session.
A group without Topics gets a reply naming both requirements.

1. Create or convert a group to a supergroup and enable **Topics**.
2. Add the bot and grant it **Manage topics** (`can_manage_topics`).
3. Send `/new` in **General**: General is control-only, a plain prompt there is ignored.
4. Send prompts in the topic that `/new` created.

Or run as a background service:

```bash
tgpi gateway start    # Install and start
tgpi gateway stop     # Stop
tgpi gateway restart  # Restart
```

## Commands

### CLI

| Command | Description |
|---------|-------------|
| `tgpi start` | Start the Telegram bot (default) |
| `tgpi gateway start` | Install and start as background service |
| `tgpi gateway stop` | Stop the background service |
| `tgpi gateway restart` | Restart the background service |
| `tgpi status` | Show version, config, service status |
| `tgpi setup` | Show config template |

### Telegram Bot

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
| `/model` | General: set global default model; topics: set session model |
| `/context` | Show session stats |
| `/tree` | View conversation tree |

## Configuration

tgpi loads config from (in order of priority):

1. `TGPI_CONFIG` environment variable
2. `./tgpi.toml` (current directory)
3. `~/.pi/tgpi/config.toml`

Environment variables override individual TOML fields.

```toml
# HTTP proxy for Telegram API (http/https/socks5)
proxy = "http://127.0.0.1:7890"

# Log level: trace, debug, info, warn, error
log_level = "info"

[telegram]
bot_token = "your-bot-token"
allowed_user_ids = [123456789]

[pi]
# What the streaming message says about tool calls:
#   all         tool, its argument, duration, and the last output lines
#   summary     tool and its argument, plus the output of a failure
#   errors-only failed calls only
#   none        no tool lines at all
tool_verbosity = "summary"
# Compact the session after a turn once its context passes this many tokens.
# 0 disables it; Pi keeps its own emergency compaction near the model window.
compact_threshold_tokens = 400000

[voice]
backend = "openai-whisper"  # openai-whisper, parakeet, sherpa-onnx

[status]
# One pinned message per chat mirrors pi's status line:
# ↑input ↓output R/W cache · CH cache hit · session cost · context use;
# the model and 📊 session tag sit on the second line.
enabled = true
# Pin the message when it is created (needs admin rights in groups).
pin = true

[state]
# Forget sessions unused for this many days and no longer bound to a chat.
# The session file and its directory go with it. 0 keeps them.
retention_days = 365
```

### Status message

The status message is created on the first turn of a chat and pinned, so it stays at the
top of the topic. Later turns edit that one message instead of pinning more. `🌀` marks
an active LLM run and `💤` marks idle. Refreshes follow Pi turn/usage events and run
completion. `update_every` and `TGPI_STATUS_EVERY` remain accepted for old configurations
but no longer control refresh timing. The text is read from the pi session file: the model
the session runs, token totals, cache hit rate,
session cost and context use. The model and the 📊 session tag are printed at the end of
a second line, and every number is monospaced. The context percentage is marked `~` because pi estimates the
projected context more precisely than tgpi's latest-response approximation.

`/new` starts a fresh status message: the old one stays in the chat, the new one is posted
and pinned for the new session, so `/clear` answers with the fresh status line instead of a
separate confirmation. A session that has not answered yet still renders its counters
(`💤 ↑0 ↓0 $0.000 ?/?`); before the session file names a model, pi's default model from
`settings.json` is shown.

Chat bindings, topic names, and status message ids live in a SQLite database,
`state.db`, in the platform data directory (e.g. `~/.local/share/tgpi/state.db`).
One table lists every session tgpi knows with its last use, another binds chat keys
to sessions.

## Architecture

```
┌─────────────────────────────────────────────┐
│                  Telegram                    │
└──────────────────┬──────────────────────────┘
                   │
┌──────────────────▼──────────────────────────┐
│               Bot Layer                      │
│  commands/  handler  state  transport        │
│  progress/  status  topic                    │
└──────────────────┬──────────────────────────┘
                   │  PiSession trait
┌──────────────────▼──────────────────────────┐
│              Session Layer                    │
│  RpcSession (persistent RPC process)         │
│  SessionRegistry (per-context isolation)     │
└──────────────────┬──────────────────────────┘
                   │
┌──────────────────▼──────────────────────────┐
│            Support Modules                    │
│  config  paths  error  install  voice  format│
│  store  status.rs  title  version            │
└─────────────────────────────────────────────┘
```

Three-layer design: **CLI entry** → **Bot layer** (Telegram handling) → **Session layer** (Pi agent abstraction). The `PiSession` trait enables swapping implementations without touching the bot layer.

## Building

- **Rust** ≥ 1.85 (edition 2024)
- **No C library required** — tgpi is pure Rust

```bash
# Debug build
cargo build

# Release build
cargo build --release

# Run tests
cargo test
```

## Features

- **Per-topic sessions** — actor-owned state, payload-driven startup, and disposal on idle exit and panic cleanup
- **Streaming responses** — the answer edits in place, each reasoning block is a folded quote, and every tool call is its own notification with the full command
- **Voice transcription** — send voice messages, get transcribed and processed
- **Image processing** — send photos for visual analysis
- **Model picker** — switch AI models via inline keyboard
- **Background service** — launchd (macOS) integration
- **Status message** — one pinned message per chat mirrors pi's footer numbers
- **Conversation tree** — view full session history with box-drawing rendering

## Credits

Original TelePi prototype by [trtyr](https://github.com/trtyr); since rewritten.

## License

MIT
