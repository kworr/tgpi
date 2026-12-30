# Conversation actor command policy

This table records the policies approved for the conversation actor architecture. Authorization happens in the update handler before an actor is created. Actors receive authorized data only. LongPoll and the handler do not wait for Pi or Telegram I/O; outbound requests go through Router or an outbound worker.

Conversation identity is the full `(chat_id, thread_id)` key with a concrete internal `ThreadId`. General has canonical ID `1`. Private chats are ignored; non-forum groups are rejected before actor creation. Telegram adapters may still use an optional wire field for General.

General is control-only and cannot own a session. `/start` shows a persistent keyboard, `/help` renders static help, `/new` creates a forum topic, and `/model` changes Pi's global default model. Other General commands are rejected and ordinary inputs are ignored. Model callbacks and search replies use the control path; other callbacks are rejected. Topic `/start` is ignored before actor creation.

Each topic actor receives an independent `SessionRegistry::fork`; the root registry is control-only. The owner disposes its session before `Exited`. Failed disposal emits `Failed` and retains the session for retry. A session path bound to another topic is rejected. A panic is global by design (`panic = "abort"`): it is raised only when continuing is impossible, ends the process, and is covered by the parent-death signal rather than by in-process recovery.

Session startup is payload-driven. Valid prompts, media and session commands restore the owner session. `InitializeSession` and topic-name service messages create fresh only when no binding exists, otherwise restore it. `/start`, `/help`, `/new`, `/clear`, idle `/abort`, `/sessions`, `Other` and invalid payloads do not eagerly create a session. `/clear` creates fresh in its command handler.

| Input | Idle actor | Running actor | Execution and ordering |
|---|---|---|---|
| Ordinary text | Start with RPC `prompt` | RPC `steer` | Actor reads inbox during the run. Pi delivers steering after the current tool batch, default `one-at-a-time`. |
| Photo/document image | Download, validate, then RPC `prompt` with image content blocks | Download, validate, then RPC `steer` with image content blocks | Download and cleanup stay in actor work; no RPC `@file` arguments. |
| Voice/audio | Transcribe, then RPC `prompt` with transcript | Transcribe, then RPC `steer` with transcript | Temporary files are cleaned on every path. |
| `/abort` | Report nothing to abort, or follow current idle behavior | Immediate control | Send `clear_queue`, then `abort`; do not wait for the current turn. Old steering must not run afterward. |
| `/new` | Create a forum topic, then route `InitializeSession` to its actor | Create another independent topic | `create_new` always makes a fresh session without consuming bootstrap. Topic creation and routing failures are reported in General. |
| `/clear` | Create a fresh session in the current topic | Reject immediately with an explicit agent-busy response | Use `create_new` without consuming bootstrap. Persist the new durable path and reset actor-owned outgoing state. |
| `/retry` | Re-send the last prompt with RPC `prompt` | Reject immediately with an explicit agent-busy response | Never queue a retry behind a running turn. |
| `/start` | General: show persistent keyboard. Topic: ignore before actor creation | Ignore | No session lookup. |
| `/help` | Render the same static help in General and topics | Queue in the actor inbox | Execute at the next idle boundary. No session lookup. |
| `/sessions`, `/handback` | List/switch sessions using RPC session commands where equivalent | Queue in the actor inbox | Execute at the next idle boundary. Persist selected session path and refresh session/status state. |
| `/model` | General: read/write Pi global default through locked `settings.json`; topic: open session picker | General callbacks use control outgoing; topic callbacks queue in the actor inbox | General never creates a session. Writes preserve other settings, verify readback, and never overwrite malformed JSON. New Pi processes inherit the global default; topic selection remains session-only. |
| `/tree`, `/context` | Use RPC `get_tree`, `get_session_stats`, `get_state`, or file-based equivalents | Queue in the actor inbox | Execute at the next idle boundary. Do not read a running session file when RPC provides the same data. |
| Picker callbacks | Validate and apply against shared picker state | Queue in the actor inbox | Execute at the next idle boundary. Always call `answerCallbackQuery`, including invalid, stale, and expired callbacks. Source message identity and ownership tokens remain mandatory. |
| Model-search reply | Consume once as the filter, then open the picker | Queue in the actor inbox; do not steer | Consume at the next idle boundary if the ownership token is still valid. Commands and non-text inputs cancel waiting and follow their own policy. |
| Pin service message | Route deletion to outbound worker | Route deletion to outbound worker | No Pi prompt and no actor-only authorization check. |
| Topic-name service message | Create fresh if unbound, otherwise restore; then update durable topic state | Queue with the conversation | Initialization is idempotent with `InitializeSession`. Serialize with session-title updates at the next idle boundary. |
| Unauthorized message/callback | Do not create an actor | Do not create an actor | Send rejection or callback answer through outbound worker. |

## Failure and recovery policies

- Post partial answer text once before an error, then clear the turn buffer.
- Every Pi child is started with a parent-death signal (`SIGTERM`) armed between `fork` and `exec`: `PROC_PDEATHSIG_CTL` on FreeBSD, `PR_SET_PDEATHSIG` on Linux, no-op elsewhere. A tgpi exit that skips dispose (`panic = "abort"`, `SIGKILL`) therefore still stops Pi: the signal reaches the direct child, whose stdin also closes with the dead parent so it exits on EOF and disposes. That covers descendants only as far as Pi's shutdown and the dispose path reach, not a descendant that left Pi's process group. The child refuses to start when the parent died before the signal was armed.
- Timeouts clean up only resources owned by the timed-out operation. RPC response timeout removes only its pending waiter and ignores late responses; queued writes are skipped. Signal an RPC child's own process group only when its in-flight or partial write makes continued use unsafe, never the caller or sibling groups. CLI EOF, turn, abort, and dispose paths use bounded waits, then kill and reap only their own process tree.
- On detected RPC process failure, report that the current update and RPC-queued steering will not be replayed, then attempt session removal and recreation at most three times. Actor-local pending updates remain queued. A successful restart restores the durable session path and continues without replaying partial work. New session paths are persisted even when status messages are disabled.
- After the third failed restart attempt, the actor reports `Failed`. Router reports the failure to the same chat's General topic (canonical thread ID `1`). If Telegram delivery fails, stderr is the fallback visible report and recovery proceeds.
- The first eligible topic reserves the configured bootstrap `pi_session_path`. Failure releases the reservation without losing the path; successful creation and persistence consume it. Later conversations use their stored paths. `/new` and `/clear` bypass bootstrap and always create fresh sessions.
- Pi global `settings.json` is the only source of the default model for new processes. Legacy tgpi startup `pi.model` / `PI_MODEL` override is ignored. Global writes use the Pi-compatible `<file>.lock` directory, preserve unrelated fields, and verify readback.
- Do not use a Router-held receiver clone in the initial actor implementation. Abnormal update loss requires a visible error first.
- Reactions are cleared at the end of the overall agent run, not between steering turns. Reaction IDs are shared across normal completion, `/abort`, actor stop, and Router recovery; concurrent cleanup sends at most one clear request.
- ToolState entries are removed after the final tool completion is published with its duration. No later update is expected for that tool. Active entries remain until that final edit; TTL is only a stale-entry safeguard. TTL is `3 × pi_timeout_secs` with independent 60-second purging. Approved capacity: 1024 restored calls globally. Checked-out active calls are pinned against TTL and capacity eviction.
