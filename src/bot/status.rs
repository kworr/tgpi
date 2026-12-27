//! The pinned status message: one per chat key, edited in place.
//!
//! The message is created on the first turn of a chat and pinned there, so the status
//! line stays visible at the top of the topic. Later turns edit that message instead of
//! posting more pins, and every `status.update_every` tool steps the text is refreshed.
//! `/clear` starts a new session, so it drops the stored id and posts a new message: the
//! text doubles as the confirmation, and the old message stays where it is. Telegram
//! also posts a service message about the pin; the update handler deletes it, so the
//! chat shows the status line alone.

use std::path::Path;

use log::{info, warn};
use tgbot::api::{Client, ExecuteError};
use tgbot::types::{DeleteMessage, Message, PinChatMessage};

use crate::bot::handler::HandlerState;
use crate::bot::state::ChatKey;
use crate::bot::{
    tg, topic, transport,
    transport::{ChatId, MessageId, ThreadId},
};
use crate::format::escape_html;
use crate::status;
use crate::store::ChatState;

/// The text of a status message: the counters on the first line, the model and the
/// session tag marked with the stats icon on the second line.
///
/// Always has content: a session with no responses yet renders its counters as zeros.
pub fn status_text(snapshot: &status::StatusSnapshot, session_path: &Path) -> String {
    status_text_with_activity(snapshot, session_path, false)
}

/// Render the status line with overall run activity, not individual tool activity.
pub fn status_text_with_activity(
    snapshot: &status::StatusSnapshot,
    session_path: &Path,
    active: bool,
) -> String {
    let activity = if active { "🌀 " } else { "💤 " };
    let tag = format!("📊 <code>{}</code>", session_tag(session_path));
    let line = status::render_html(snapshot);
    match model_label(snapshot) {
        Some(model) => format!("{activity}{line}\n<code>{model}</code> {tag}"),
        None => format!("{activity}{line}\n{tag}"),
    }
}

/// The model of the session, `provider/model` when both halves are known.
fn model_label(snapshot: &status::StatusSnapshot) -> Option<String> {
    let model = escape_html(snapshot.model.as_deref()?);
    Some(match snapshot.provider.as_deref() {
        Some(provider) => format!("{}/{model}", escape_html(provider)),
        None => model,
    })
}

/// A short, stable tag of the session: the same file keeps the same tag across restarts.
pub fn session_tag(session_path: &Path) -> String {
    let stem = session_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    let id = if stem == "session" {
        // tgpi's own layout: `<session id>/session.jsonl`.
        session_path
            .parent()
            .and_then(|dir| dir.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        // Pi's layout: `<timestamp>_<session id>.jsonl`.
        stem.rsplit_once('_')
            .map(|(_, id)| id.to_string())
            .unwrap_or(stem)
    };
    let tag: String = id.chars().take(8).collect();
    if tag.is_empty() {
        "session".to_string()
    } else {
        tag
    }
}

async fn update_store(
    state: &HandlerState,
    key: &ChatKey,
    change: impl FnOnce(&mut ChatState),
) {
    if let Err(e) = state.store.update(key, change).await {
        warn!("cannot persist chat state: key={} error={}", key, e);
    }
}

/// Create the status message for this chat, or reuse the stored one.
///
/// `active` marks a run that is about to start. A session created without a prompt
/// passes `false`, so a fresh topic shows the idle line until its first turn.
///
/// Returns the message id. Pin failures are logged and do not fail the turn: the
/// message is still edited in place.
pub async fn ensure(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    thread: Option<ThreadId>,
    session_path: &Path,
    active: bool,
) -> Option<MessageId> {
    let stored = state.store.get(key).await;
    let snapshot = snapshot_of(state, session_path).await;
    // The topic title follows the session name whether or not the status line is on.
    topic::sync(
        bot,
        state,
        key,
        chat,
        thread,
        snapshot.session_name.as_deref(),
    )
    .await;
    if !state.config.status_enabled {
        return None;
    }
    let text = status_text_with_activity(&snapshot, session_path, active);

    match stored.as_ref().and_then(|chat| chat.status_message_id) {
        Some(message_id) => match transport::edit_text(bot, chat, message_id, &text).await {
            Ok(()) => {
                update_store(state, key, |chat| {
                    chat.session_path = Some(session_path.to_path_buf());
                    chat.status_message_id = Some(message_id);
                })
                .await;
                Some(message_id)
            }
            Err(e) if is_missing_message(&e) => {
                info!(
                    "status message is gone, posting a new one: key={} message_id={}",
                    key, message_id
                );
                create(bot, state, key, chat, thread, session_path, &text).await
            }
            Err(e) => {
                warn!("cannot edit status message: key={} error={}", key, e);
                update_store(state, key, |chat| {
                    chat.status_message_id = Some(message_id);
                })
                .await;
                Some(message_id)
            }
        },
        None => create(bot, state, key, chat, thread, session_path, &text).await,
    }
}

/// Start a fresh status message for a new session.
///
/// The stored id is forgotten and a new message is posted and pinned, so `/clear` answers
/// with the fresh status line instead of a separate confirmation. The previous message
/// is left in the chat, still pinned, and is no longer edited. A failing post leaves no
/// id, and the next turn posts one.
pub async fn reset(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    thread: Option<ThreadId>,
    session_path: &Path,
) -> Option<MessageId> {
    if !state.config.status_enabled {
        return None;
    }

    // The old message stays in the chat; only the store forgets it.
    update_store(state, key, |chat| {
        chat.session_path = Some(session_path.to_path_buf());
        chat.status_message_id = None;
    })
    .await;

    let text = refresh_text(state, session_path).await;
    create(bot, state, key, chat, thread, session_path, &text).await
}

/// Post a status message and pin it.
async fn create(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    thread: Option<ThreadId>,
    session_path: &Path,
    text: &str,
) -> Option<MessageId> {
    let message = match transport::send_in_html(bot, chat, thread, text).await {
        Ok(message) => message,
        Err(e) => {
            warn!("cannot post status message: chat={} error={}", chat, e);
            return None;
        }
    };
    // The id is stored before the pin: the pin notice can reach the update handler
    // before the pin call returns, and the notice is matched against this id.
    update_store(state, key, |chat| {
        chat.session_path = Some(session_path.to_path_buf());
        chat.status_message_id = Some(message.id);
    })
    .await;
    if state.config.status_pin
        && let Err(e) = pin(bot, chat, message.id).await
    {
        warn!(
            "cannot pin status message, it stays unpinned: chat={} error={}",
            chat, e
        );
    }
    Some(message.id)
}

/// Delete the service message Telegram posts when the status message is pinned.
///
/// `pinChatMessage` answers with `true`, not with that notice, so the notice is matched
/// by the message it announces: only a notice about a status message is removed.
pub async fn drop_pin_notice(bot: &Client, state: &HandlerState, msg: &Message, pinned: MessageId) {
    if state.store.status_owner(pinned).await.is_none() {
        return;
    }
    let chat = tg::chat_id(msg);
    match transport::execute_retrying(bot, || DeleteMessage::new(chat, msg.id)).await {
        Ok(_) => info!(
            "deleted the status pin notice: chat={} notice_id={} pinned_id={}",
            chat, msg.id, pinned
        ),
        Err(e) => warn!(
            "cannot delete the status pin notice: chat={} notice_id={} error={}",
            chat, msg.id, e
        ),
    }
}

/// Pin a message without notifying the chat members.
pub async fn pin(bot: &Client, chat: ChatId, message_id: MessageId) -> Result<(), ExecuteError> {
    transport::execute_retrying(bot, || {
        PinChatMessage::new(chat, message_id).with_disable_notification(true)
    })
    .await?;
    Ok(())
}

/// Rename the forum topic to the session name, when the two differ.
///
/// The end of a turn calls this when no status message is kept, so the auto-title of a
/// fresh session reaches the topic whether or not the status line is on.
pub async fn sync_topic(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    thread: Option<ThreadId>,
    session_path: &Path,
) {
    let snapshot = snapshot_of(state, session_path).await;
    topic::sync(
        bot,
        state,
        key,
        chat,
        thread,
        snapshot.session_name.as_deref(),
    )
    .await;
}

pub struct StatusRefreshArgs<'a> {
    pub key: &'a ChatKey,
    pub chat: ChatId,
    pub thread: Option<ThreadId>,
    pub message_id: MessageId,
    pub session_path: &'a Path,
    pub active: bool,
}

/// Refresh the stored status message after the session moved on.
pub async fn refresh(
    bot: &Client,
    state: &HandlerState,
    args: StatusRefreshArgs<'_>,
) {
    let StatusRefreshArgs {
        key,
        chat,
        thread,
        message_id,
        session_path,
        active,
    } = args;
    let snapshot = snapshot_of(state, session_path).await;
    topic::sync(
        bot,
        state,
        key,
        chat,
        thread,
        snapshot.session_name.as_deref(),
    )
    .await;
    if !state.config.status_enabled {
        return;
    }
    let text = status_text_with_activity(&snapshot, session_path, active);
    if let Err(e) = transport::edit_text(bot, chat, message_id, &text).await {
        warn!("status update failed: key={} error={}", key, e);
    }
}

/// The status text for `session_path`, read off the event loop.
async fn refresh_text(state: &HandlerState, session_path: &Path) -> String {
    let snapshot = snapshot_of(state, session_path).await;
    status_text(&snapshot, session_path)
}

/// The status snapshot of `session_path`, read off the event loop.
async fn snapshot_of(state: &HandlerState, session_path: &Path) -> status::StatusSnapshot {
    let path = session_path.to_path_buf();
    let workspace = state.config.workspace.clone();
    smol::unblock(move || status::snapshot(&path, &workspace)).await
}

/// Whether Telegram says the message no longer exists.
fn is_missing_message(err: &ExecuteError) -> bool {
    let text = err.to_string();
    text.contains("message to edit not found") || text.contains("message can't be edited")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_text_has_session_tag_model_and_line() {
        let snapshot = status::StatusSnapshot {
            input: 34_000,
            output: 20_000,
            context_tokens: Some(51_000),
            context_window: Some(1_000_000),
            cost: 0.042,
            auto_compact: true,
            provider: Some("mistral".to_string()),
            model: Some("mistral-large".to_string()),
            ..status::StatusSnapshot::default()
        };
        let path =
            Path::new("/data/tgpi/sessions/01a260cc-fc4a-7408-8e6c-bd8d187fb875/session.jsonl");
        assert_eq!(
            status_text(&snapshot, path),
            "💤 ↑<code>34k</code> ↓<code>20k</code> $<code>0.042</code> ~<code>5.1%/1.0M</code> (auto)\n\
             <code>mistral/mistral-large</code> 📊 <code>01a260cc</code>"
        );
    }

    #[test]
    fn test_status_text_without_model_keeps_the_tag_then_line() {
        let snapshot = status::StatusSnapshot::default();
        let path = Path::new("/data/tgpi/sessions/01a260cc/session.jsonl");
        assert_eq!(
            status_text(&snapshot, path),
            "💤 ↑<code>0</code> ↓<code>0</code> $<code>0.000</code> ?/?\n📊 <code>01a260cc</code>"
        );
    }

    #[test]
    fn test_status_text_marks_active_run() {
        let snapshot = status::StatusSnapshot::default();
        let path = Path::new("/data/tgpi/sessions/01a260cc/session.jsonl");
        assert!(status_text_with_activity(&snapshot, path, true).starts_with("🌀 "));
        assert!(status_text_with_activity(&snapshot, path, false).starts_with("💤 "));
    }

    #[test]
    fn test_session_tag_is_stable_for_both_layouts() {
        assert_eq!(
            session_tag(Path::new(
                "/data/tgpi/sessions/01a260cc-fc4a/session.jsonl"
            )),
            "01a260cc"
        );
        assert_eq!(
            session_tag(Path::new(
                "/home/rock/.pi/agent/sessions/--home-rock--/2026-12-10T16-32-56-394Z_ab12cd34-ff.jsonl"
            )),
            "ab12cd34"
        );
    }
}
