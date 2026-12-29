//! Forum topic titles follow the session name.
//!
//! Telegram has no method that reads a topic title back, so the title the bot last set
//! is kept in the state database. The rename goes out only when the session name differs from
//! that stored title, and service messages about topic edits keep the stored title true
//! for edits made outside the bot.

use log::{info, warn};
use tgbot::api::Client;
use tgbot::types::EditForumTopic;

use crate::bot::handler::HandlerState;
use crate::bot::state::ChatKey;
use crate::bot::transport::{self, ChatId, ThreadId};

/// Longest topic title Telegram accepts.
const TITLE_LIMIT: usize = 128;

/// The General topic: it has no title to change.
const GENERAL_THREAD: ThreadId = 1;

/// Rename the topic to the session name when the two differ.
pub async fn sync(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    thread: Option<ThreadId>,
    session_name: Option<&str>,
) {
    let (Some(thread), Some(session_name)) = (thread, session_name) else {
        return;
    };
    if chat < 0 && thread == GENERAL_THREAD {
        return;
    }
    let name: String = session_name.trim().chars().take(TITLE_LIMIT).collect();
    if name.is_empty() || stored_name(state, key).await.as_deref() == Some(name.as_str()) {
        return;
    }

    match transport::execute_retrying(bot, || {
        EditForumTopic::new(chat, thread).with_name(name.clone())
    })
    .await
    {
        Ok(_) => {
            info!("renamed forum topic: key={} name={}", key, name);
            remember(state, key, &name).await;
        }
        Err(e) => warn!(
            "cannot rename forum topic: key={} name={} error={}",
            key, name, e
        ),
    }
}

/// Record a title Telegram reports, so the next comparison uses the real one.
pub async fn remember(state: &HandlerState, key: &ChatKey, name: &str) {
    let name = name.trim();
    if name.is_empty() || stored_name(state, key).await.as_deref() == Some(name) {
        return;
    }
    if let Err(e) = state
        .store
        .update(key, |chat| chat.topic_name = Some(name.to_string()))
        .await
    {
        warn!("cannot persist topic name: key={} error={}", key, e);
    }
}

/// The topic title stored for this chat, when one is known.
async fn stored_name(state: &HandlerState, key: &ChatKey) -> Option<String> {
    match state.store.get(key).await {
        Ok(chat) => chat.and_then(|chat| chat.topic_name),
        Err(error) => {
            warn!("cannot read topic name: key={key} error={error}");
            None
        }
    }
}
