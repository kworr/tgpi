use smol::lock::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::pi::session::SessionContext;

/// Per-chat busy state tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatStatus {
    Idle,
    Processing,
    Switching,
    Transcribing,
}

/// Key identifying a unique Telegram conversation context.
/// Maps to a single Pi session.
pub type ChatKey = String;

/// How long a search prompt waits for one user text message.
const SEARCH_REPLY_TTL: Duration = Duration::from_secs(60 * 60);

/// Build a chat key from chat ID and optional message thread ID.
pub fn chat_key(chat_id: i64, message_thread_id: Option<i64>) -> ChatKey {
    match message_thread_id {
        Some(tid) => format!("{chat_id}::{tid}"),
        None => chat_id.to_string(),
    }
}

/// Convert a chat key to a session context.
pub fn chat_key_to_context(key: &ChatKey) -> SessionContext {
    if let Some((chat_str, thread_str)) = key.split_once("::") {
        SessionContext {
            chat_id: chat_str.parse().unwrap_or(0),
            message_thread_id: thread_str.parse().ok(),
        }
    } else {
        SessionContext {
            chat_id: key.parse().unwrap_or(0),
            message_thread_id: None,
        }
    }
}

/// Thread-safe per-chat busy and search-input state tracker.
#[derive(Debug, Clone)]
pub struct BotChatState {
    inner: Arc<Mutex<BotChatStateInner>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchReplyToken(u64);

#[derive(Debug)]
struct SearchReplyWait {
    token: SearchReplyToken,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct BotChatStateInner {
    statuses: HashMap<ChatKey, ChatStatus>,
    reactions: HashMap<ChatKey, (i64, i64)>,
    last_prompts: HashMap<ChatKey, String>,
    /// Presence means WaitingForSearchReply; absence means Normal.
    search_waiting: HashMap<ChatKey, SearchReplyWait>,
    next_search_reply_token: u64,
}

impl BotChatState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BotChatStateInner::default())),
        }
    }

    /// Wait for one search reply in this chat and topic.
    pub async fn begin_search_reply(&self, key: &ChatKey) -> SearchReplyToken {
        let mut inner = self.inner.lock().await;
        let now = Instant::now();
        Self::purge_search_replies(&mut inner, now);
        inner.next_search_reply_token = inner.next_search_reply_token.wrapping_add(1);
        let token = SearchReplyToken(inner.next_search_reply_token);
        inner.search_waiting.insert(
            key.clone(),
            SearchReplyWait {
                token,
                expires_at: now + SEARCH_REPLY_TTL,
            },
        );
        token
    }

    /// Check for a live search reply without consuming it.
    pub async fn has_search_reply(&self, key: &ChatKey) -> bool {
        let mut inner = self.inner.lock().await;
        Self::purge_search_replies(&mut inner, Instant::now());
        inner.search_waiting.contains_key(key)
    }

    /// Consume the pending search reply, if it has not expired.
    pub async fn take_search_reply(&self, key: &ChatKey) -> bool {
        let mut inner = self.inner.lock().await;
        Self::purge_search_replies(&mut inner, Instant::now());
        inner.search_waiting.remove(key).is_some()
    }

    /// Leave search mode without consuming a reply.
    pub async fn cancel_search_reply(&self, key: &ChatKey) {
        self.inner.lock().await.search_waiting.remove(key);
    }

    /// Cancel a failed request without removing a newer request's wait.
    pub async fn cancel_search_reply_if_owner(&self, key: &ChatKey, token: SearchReplyToken) {
        let mut inner = self.inner.lock().await;
        if inner
            .search_waiting
            .get(key)
            .is_some_and(|wait| wait.token == token)
        {
            inner.search_waiting.remove(key);
        }
    }

    fn purge_search_replies(inner: &mut BotChatStateInner, now: Instant) {
        inner
            .search_waiting
            .retain(|_, wait| wait.expires_at > now);
    }

    pub async fn status(&self, key: &ChatKey) -> ChatStatus {
        let inner = self.inner.lock().await;
        *inner.statuses.get(key).unwrap_or(&ChatStatus::Idle)
    }

    pub async fn is_busy(&self, key: &ChatKey) -> bool {
        self.status(key).await != ChatStatus::Idle
    }

    pub async fn begin_processing(&self, key: &ChatKey, prompt: &str) {
        let mut inner = self.inner.lock().await;
        inner.statuses.insert(key.clone(), ChatStatus::Processing);
        inner.last_prompts.insert(key.clone(), prompt.to_string());
    }

    pub async fn end_processing(&self, key: &ChatKey) {
        let mut inner = self.inner.lock().await;
        inner.statuses.remove(key);
    }

    pub async fn begin_switching(&self, key: &ChatKey) {
        let mut inner = self.inner.lock().await;
        inner.statuses.insert(key.clone(), ChatStatus::Switching);
    }

    pub async fn end_switching(&self, key: &ChatKey) {
        let mut inner = self.inner.lock().await;
        inner.statuses.remove(key);
    }

    pub async fn begin_transcribing(&self, key: &ChatKey) {
        let mut inner = self.inner.lock().await;
        inner.statuses.insert(key.clone(), ChatStatus::Transcribing);
    }

    pub async fn end_transcribing(&self, key: &ChatKey) {
        let mut inner = self.inner.lock().await;
        inner.statuses.remove(key);
    }

    /// Track the Telegram reaction that needs cleanup after normal or recovered work.
    pub async fn track_reaction(&self, key: &ChatKey, chat_id: i64, message_id: i64) {
        self.inner
            .lock()
            .await
            .reactions
            .insert(key.clone(), (chat_id, message_id));
    }

    /// Take reaction ownership so concurrent cleanup paths cannot both send it.
    pub async fn take_reaction(&self, key: &ChatKey) -> Option<(i64, i64)> {
        self.inner.lock().await.reactions.remove(key)
    }

    /// Remember the latest prompt without changing the busy status.
    pub async fn record_prompt(&self, key: &ChatKey, prompt: &str) {
        self.inner
            .lock()
            .await
            .last_prompts
            .insert(key.clone(), prompt.to_string());
    }

    pub async fn last_prompt(&self, key: &ChatKey) -> Option<String> {
        let inner = self.inner.lock().await;
        inner.last_prompts.get(key).cloned()
    }
}

impl Default for BotChatState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_reply_is_single_use_and_scoped_to_chat_key() {
        smol::block_on(async {
            let state = BotChatState::new();
            let first = chat_key(1, Some(2));
            let second = chat_key(1, Some(3));

            state.begin_search_reply(&first).await;
            assert!(state.has_search_reply(&first).await);
            let restarted = BotChatState::new();
            assert!(!restarted.take_search_reply(&first).await);
            assert!(!state.take_search_reply(&second).await);
            assert!(state.take_search_reply(&first).await);
            assert!(!state.has_search_reply(&first).await);
            assert!(!state.take_search_reply(&first).await);
        });
    }

    #[test]
    fn recorded_prompt_does_not_mark_chat_busy() {
        smol::block_on(async {
            let state = BotChatState::new();
            let key = chat_key(1, None);

            state.record_prompt(&key, "steered").await;

            assert_eq!(state.last_prompt(&key).await.as_deref(), Some("steered"));
            assert!(!state.is_busy(&key).await);
        });
    }

    #[test]
    fn stale_search_reply_cancellation_preserves_new_wait() {
        smol::block_on(async {
            let state = BotChatState::new();
            let key = chat_key(1, None);

            let stale = state.begin_search_reply(&key).await;
            let current = state.begin_search_reply(&key).await;
            assert_ne!(stale, current);
            state.cancel_search_reply_if_owner(&key, stale).await;
            assert!(state.take_search_reply(&key).await);

            let current = state.begin_search_reply(&key).await;
            state.cancel_search_reply_if_owner(&key, current).await;
            assert!(!state.take_search_reply(&key).await);
        });
    }

    #[test]
    fn search_reply_expires_and_can_be_cancelled() {
        smol::block_on(async {
            let state = BotChatState::new();
            let key = chat_key(1, None);

            state.begin_search_reply(&key).await;
            state.inner.lock().await.search_waiting.insert(
                key.clone(),
                SearchReplyWait {
                    token: SearchReplyToken(0),
                    expires_at: Instant::now() - Duration::from_secs(1),
                },
            );
            assert!(!state.take_search_reply(&key).await);

            state.begin_search_reply(&key).await;
            state.cancel_search_reply(&key).await;
            assert!(!state.take_search_reply(&key).await);
        });
    }
}
