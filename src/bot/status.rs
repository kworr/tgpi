//! The pinned status message: one per chat key, edited in place.
//!
//! The message is created on the first turn of a chat and pinned there, so the status
//! line stays visible at the top of the topic. Later turns edit that message instead of
//! posting more pins, and every `status.update_every` tool steps the text is refreshed.
//! `/new` starts a new session, so it drops the stored id and posts a new message: the
//! text doubles as the confirmation, and the old message stays where it is.

use std::path::Path;

use log::{info, warn};
use tgbot::api::{Client, ExecuteError};
use tgbot::types::PinChatMessage;

use crate::bot::handler::HandlerState;
use crate::bot::state::ChatKey;
use crate::bot::{
    transport,
    transport::{ChatId, MessageId, ThreadId},
};
use crate::format::escape_html;
use crate::status;

/// The text of a status message: the counters on the first line, the model and the
/// session tag marked with the stats icon on the second line.
///
/// Always has content: a session with no responses yet renders its counters as zeros.
pub fn status_text(snapshot: &status::StatusSnapshot, session_path: &Path) -> String {
    let tag = format!("📊 <code>{}</code>", session_tag(session_path));
    let line = status::render_html(snapshot);
    match model_label(snapshot) {
        Some(model) => format!("{line}\n<code>{model}</code> {tag}"),
        None => format!("{line}\n{tag}"),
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
        // Telepi's own layout: `<session id>/session.jsonl`.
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

/// Create the status message for this chat, or reuse the stored one.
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
) -> Option<MessageId> {
    if !state.config.status_enabled {
        return None;
    }

    let stored = state.store.get(key).await;
    let text = refresh_text(state, session_path).await;

    let message_id = match stored.as_ref().and_then(|chat| chat.status_message_id) {
        Some(message_id) => match transport::edit_text(bot, chat, message_id, &text).await {
            Ok(()) => message_id,
            Err(e) if is_missing_message(&e) => {
                info!(
                    "status message is gone, posting a new one: key={} message_id={}",
                    key, message_id
                );
                create(bot, state, chat, thread, &text).await?
            }
            Err(e) => {
                warn!("cannot edit status message: key={} error={}", key, e);
                message_id
            }
        },
        None => create(bot, state, chat, thread, &text).await?,
    };

    state
        .store
        .update(key, |chat| {
            chat.session_path = Some(session_path.to_path_buf());
            chat.status_message_id = Some(message_id);
        })
        .await;
    Some(message_id)
}

/// Start a fresh status message for a new session.
///
/// The stored id is forgotten and a new message is posted and pinned, so `/new` answers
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
    state
        .store
        .update(key, |chat| {
            chat.session_path = Some(session_path.to_path_buf());
            chat.status_message_id = None;
        })
        .await;

    let text = refresh_text(state, session_path).await;
    let message_id = create(bot, state, chat, thread, &text).await?;
    state
        .store
        .update(key, |chat| chat.status_message_id = Some(message_id))
        .await;
    Some(message_id)
}

/// Post a status message and pin it.
async fn create(
    bot: &Client,
    state: &HandlerState,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: &str,
) -> Option<MessageId> {
    let message = match transport::send_in_html(bot, chat, thread, text).await {
        Ok(message) => message,
        Err(e) => {
            warn!("cannot post status message: chat={} error={}", chat, e);
            return None;
        }
    };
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

/// Pin a message without notifying the chat members.
pub async fn pin(bot: &Client, chat: ChatId, message_id: MessageId) -> Result<(), ExecuteError> {
    bot.execute(PinChatMessage::new(chat, message_id).with_disable_notification(true))
        .await?;
    Ok(())
}

/// Refresh the stored status message after the session moved on.
pub async fn refresh(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    message_id: MessageId,
    session_path: &Path,
) {
    if !state.config.status_enabled {
        return;
    }
    let text = refresh_text(state, session_path).await;
    if let Err(e) = transport::edit_text(bot, chat, message_id, &text).await {
        warn!("status update failed: key={} error={}", key, e);
    }
}

/// The status text for `session_path`, read off the event loop.
async fn refresh_text(state: &HandlerState, session_path: &Path) -> String {
    let path = session_path.to_path_buf();
    let workspace = state.config.workspace.clone();
    let snapshot = smol::unblock(move || status::snapshot(&path, &workspace)).await;
    status_text(&snapshot, session_path)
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
            Path::new("/data/telepi/sessions/01a260cc-fc4a-7408-8e6c-bd8d187fb875/session.jsonl");
        assert_eq!(
            status_text(&snapshot, path),
            "↑<code>34k</code> ↓<code>20k</code> $<code>0.042</code> ~<code>5.1%/1.0M</code> (auto)\n\
             <code>mistral/mistral-large</code> 📊 <code>01a260cc</code>"
        );
    }

    #[test]
    fn test_status_text_without_model_keeps_the_tag_then_line() {
        let snapshot = status::StatusSnapshot::default();
        let path = Path::new("/data/telepi/sessions/01a260cc/session.jsonl");
        assert_eq!(
            status_text(&snapshot, path),
            "↑<code>0</code> ↓<code>0</code> $<code>0.000</code> ?/?\n📊 <code>01a260cc</code>"
        );
    }

    #[test]
    fn test_session_tag_is_stable_for_both_layouts() {
        assert_eq!(
            session_tag(Path::new(
                "/data/telepi/sessions/01a260cc-fc4a/session.jsonl"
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
