use smol::lock::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bot::transport::{ChatId, MessageId, ThreadId};
use crate::conversation::GENERAL_THREAD_ID;
use crate::pi::session::SessionContext;

/// Key identifying a unique Telegram conversation context.
/// Maps to a single Pi session.
pub type ChatKey = String;

/// How long a search prompt waits for one user text message.
pub const SEARCH_REPLY_TTL: Duration = Duration::from_secs(60 * 60);
/// How long the "Make this model default?" prompt stays in the chat.
pub const DEFAULT_QUESTION_TTL: Duration = Duration::from_secs(5 * 60);

/// Build a canonical chat key. Telegram adapters may still supply `None` for
/// General; internal session contexts always contain a concrete thread ID.
pub fn chat_key(
    chat_id: i64,
    message_thread_id: impl Into<Option<ThreadId>>,
) -> ChatKey {
    let thread_id = message_thread_id.into().unwrap_or(GENERAL_THREAD_ID);
    format!("{chat_id}::{thread_id}")
}

/// Convert an internal or legacy chat key to a session context.
pub fn chat_key_to_context(key: &ChatKey) -> SessionContext {
    let (chat_str, thread_str) = key.split_once("::").unwrap_or((key.as_str(), "1"));
    SessionContext {
        chat_id: chat_str.parse().expect("valid chat ID in internal chat key"),
        message_thread_id: thread_str
            .parse()
            .expect("valid thread ID in internal chat key"),
    }
}

/// Shared search input, prompt history, and reaction cleanup state.
#[derive(Debug, Clone)]
pub struct BotChatState {
    inner: Arc<Mutex<BotChatStateInner>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchReplyToken(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchPrompt {
    pub chat_id: ChatId,
    pub message_id: MessageId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReply {
    pub prompt: Option<SearchPrompt>,
    pub expired: bool,
}

#[derive(Debug)]
struct SearchReplyWait {
    token: SearchReplyToken,
    expires_at: Instant,
    prompt: Option<SearchPrompt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultQuestionToken(u64);

#[derive(Debug, Clone)]
pub struct DefaultQuestion {
    pub chat_id: ChatId,
    pub message_id: MessageId,
    pub thread_id: Option<ThreadId>,
    pub model_id: String,
    pub token: DefaultQuestionToken,
}

#[derive(Debug)]
struct DefaultQuestionWait {
    question: DefaultQuestion,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct BotChatStateInner {
    reactions: HashMap<ChatKey, (i64, i64)>,
    last_prompts: HashMap<ChatKey, String>,
    /// Presence means WaitingForSearchReply; absence means Normal.
    search_waiting: HashMap<ChatKey, SearchReplyWait>,
    next_search_reply_token: u64,
    /// At most one pending "Make this model default?" prompt per chat.
    default_questions: HashMap<ChatId, DefaultQuestionWait>,
    next_default_question_token: u64,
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
        inner.next_search_reply_token = inner.next_search_reply_token.wrapping_add(1);
        let token = SearchReplyToken(inner.next_search_reply_token);
        inner.search_waiting.insert(
            key.clone(),
            SearchReplyWait {
                token,
                expires_at: Instant::now() + SEARCH_REPLY_TTL,
                prompt: None,
            },
        );
        token
    }

    /// Attach the sent prompt message to a live search wait.
    pub async fn set_search_prompt(
        &self,
        key: &ChatKey,
        token: SearchReplyToken,
        chat_id: ChatId,
        message_id: MessageId,
    ) -> bool {
        let mut inner = self.inner.lock().await;
        let Some(wait) = inner.search_waiting.get_mut(key) else {
            return false;
        };
        if wait.token != token {
            return false;
        }
        wait.prompt = Some(SearchPrompt {
            chat_id,
            message_id,
        });
        true
    }

    /// Check for a live search reply without consuming it.
    pub async fn has_search_reply(&self, key: &ChatKey) -> bool {
        let inner = self.inner.lock().await;
        inner
            .search_waiting
            .get(key)
            .is_some_and(|wait| wait.expires_at > Instant::now())
    }

    /// Consume the pending search reply, if it has not expired.
    pub async fn take_search_reply(&self, key: &ChatKey) -> Option<SearchReply> {
        let mut inner = self.inner.lock().await;
        let wait = inner.search_waiting.remove(key)?;
        Some(SearchReply {
            prompt: wait.prompt,
            expired: wait.expires_at <= Instant::now(),
        })
    }

    /// Leave search mode without consuming a reply.
    pub async fn cancel_search_reply(&self, key: &ChatKey) -> Option<SearchPrompt> {
        self.inner
            .lock()
            .await
            .search_waiting
            .remove(key)
            .and_then(|wait| wait.prompt)
    }

    /// Cancel a failed request or expire a timer without removing a newer wait.
    pub async fn cancel_search_reply_if_owner(
        &self,
        key: &ChatKey,
        token: SearchReplyToken,
    ) -> Option<SearchPrompt> {
        let mut inner = self.inner.lock().await;
        if inner
            .search_waiting
            .get(key)
            .is_some_and(|wait| wait.token == token)
        {
            inner
                .search_waiting
                .remove(key)
                .and_then(|wait| wait.prompt)
        } else {
            None
        }
    }

    /// Store the single pending default-model question for a chat.
    pub async fn set_default_question(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        thread_id: Option<ThreadId>,
        model_id: String,
    ) -> DefaultQuestionToken {
        let mut inner = self.inner.lock().await;
        inner.next_default_question_token = inner.next_default_question_token.wrapping_add(1);
        let token = DefaultQuestionToken(inner.next_default_question_token);
        inner.default_questions.insert(
            chat_id,
            DefaultQuestionWait {
                question: DefaultQuestion {
                    chat_id,
                    message_id,
                    thread_id,
                    model_id,
                    token,
                },
                expires_at: Instant::now() + DEFAULT_QUESTION_TTL,
            },
        );
        token
    }

    /// Remove and return the pending question for a chat, if any.
    pub async fn take_default_question(&self, chat_id: ChatId) -> Option<DefaultQuestion> {
        self.inner
            .lock()
            .await
            .default_questions
            .remove(&chat_id)
            .map(|wait| wait.question)
    }

    /// Consume the pending question only for its own callback message.
    pub async fn take_default_question_for_message(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
    ) -> Option<DefaultQuestion> {
        let mut inner = self.inner.lock().await;
        let matches = inner
            .default_questions
            .get(&chat_id)
            .is_some_and(|wait| wait.question.message_id == message_id);
        if !matches {
            return None;
        }
        let wait = inner.default_questions.remove(&chat_id)?;
        if wait.expires_at <= Instant::now() {
            return None;
        }
        Some(wait.question)
    }

    /// Remove a pending question when its timer fires.
    pub async fn expire_default_question(
        &self,
        chat_id: ChatId,
        token: DefaultQuestionToken,
    ) -> Option<DefaultQuestion> {
        let mut inner = self.inner.lock().await;
        if inner
            .default_questions
            .get(&chat_id)
            .is_some_and(|wait| wait.question.token == token)
        {
            inner
                .default_questions
                .remove(&chat_id)
                .map(|wait| wait.question)
        } else {
            None
        }
    }

    /// Resolve the thread of a live default question for inaccessible callbacks.
    pub async fn default_question_thread(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
    ) -> Option<Option<ThreadId>> {
        self.inner
            .lock()
            .await
            .default_questions
            .get(&chat_id)
            .filter(|wait| wait.question.message_id == message_id)
            .map(|wait| wait.question.thread_id)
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

    /// Remember the latest prompt for `/retry` and steering.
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

            let token = state.begin_search_reply(&first).await;
            assert!(state.has_search_reply(&first).await);
            assert!(state.set_search_prompt(&first, token, 1, 50).await);
            let restarted = BotChatState::new();
            assert!(restarted.take_search_reply(&first).await.is_none());
            assert!(state.take_search_reply(&second).await.is_none());
            let reply = state.take_search_reply(&first).await.unwrap();
            assert_eq!(
                reply.prompt,
                Some(SearchPrompt {
                    chat_id: 1,
                    message_id: 50
                })
            );
            assert!(!reply.expired);
            assert!(!state.has_search_reply(&first).await);
            assert!(state.take_search_reply(&first).await.is_none());
        });
    }

    #[test]
    fn chat_key_always_contains_a_canonical_thread() {
        assert_eq!(chat_key(10, 20), "10::20");
        assert_eq!(chat_key(10, None), "10::1");
        assert_eq!(chat_key(10, Some(20)), "10::20");

        let general = chat_key_to_context(&chat_key(10, None));
        assert_eq!(general.chat_id, 10);
        assert_eq!(general.message_thread_id, GENERAL_THREAD_ID);

        let legacy_general = chat_key_to_context(&"10".to_string());
        assert_eq!(legacy_general.message_thread_id, GENERAL_THREAD_ID);
    }

    #[test]
    fn recorded_prompt_is_available_for_retry() {
        smol::block_on(async {
            let state = BotChatState::new();
            let key = chat_key(1, None);

            state.record_prompt(&key, "steered").await;

            assert_eq!(state.last_prompt(&key).await.as_deref(), Some("steered"));
        });
    }

    #[test]
    fn stale_search_reply_cancellation_preserves_new_wait() {
        smol::block_on(async {
            let state = BotChatState::new();
            let key = chat_key(1, None);

            let stale = state.begin_search_reply(&key).await;
            state.set_search_prompt(&key, stale, 1, 10).await;
            let current = state.begin_search_reply(&key).await;
            state.set_search_prompt(&key, current, 1, 11).await;
            assert_eq!(
                state.cancel_search_reply_if_owner(&key, stale).await,
                None
            );
            let reply = state.take_search_reply(&key).await.unwrap();
            assert_eq!(
                reply.prompt,
                Some(SearchPrompt {
                    chat_id: 1,
                    message_id: 11
                })
            );

            let current = state.begin_search_reply(&key).await;
            state.set_search_prompt(&key, current, 1, 12).await;
            assert_eq!(
                state.cancel_search_reply_if_owner(&key, current).await,
                Some(SearchPrompt {
                    chat_id: 1,
                    message_id: 12
                })
            );
            assert!(state.take_search_reply(&key).await.is_none());
        });
    }

    #[test]
    fn search_reply_expires_and_can_be_cancelled() {
        smol::block_on(async {
            let state = BotChatState::new();
            let key = chat_key(1, None);

            let token = state.begin_search_reply(&key).await;
            state.set_search_prompt(&key, token, 1, 50).await;
            state
                .inner
                .lock()
                .await
                .search_waiting
                .get_mut(&key)
                .unwrap()
                .expires_at = Instant::now() - Duration::from_secs(1);
            assert!(!state.has_search_reply(&key).await);
            let reply = state.take_search_reply(&key).await.unwrap();
            assert!(reply.expired);
            assert_eq!(
                reply.prompt,
                Some(SearchPrompt {
                    chat_id: 1,
                    message_id: 50
                })
            );

            let token = state.begin_search_reply(&key).await;
            state.set_search_prompt(&key, token, 1, 51).await;
            assert_eq!(
                state.cancel_search_reply(&key).await,
                Some(SearchPrompt {
                    chat_id: 1,
                    message_id: 51
                })
            );
            assert!(!state.has_search_reply(&key).await);
        });
    }

    #[test]
    fn default_question_is_single_per_chat_and_token_checked() {
        smol::block_on(async {
            let state = BotChatState::new();
            let token = state
                .set_default_question(-1001, 10, Some(20), "groq/a".to_string())
                .await;
            assert_eq!(
                state.default_question_thread(-1001, 10).await,
                Some(Some(20))
            );
            assert_eq!(state.default_question_thread(-1001, 11).await, None);
            assert!(
                state
                    .take_default_question_for_message(-1001, 11)
                    .await
                    .is_none()
            );
            assert!(
                state
                    .take_default_question_for_message(-1001, 10)
                    .await
                    .is_some()
            );
            assert!(state.take_default_question(-1001).await.is_none());

            let token2 = state
                .set_default_question(-1001, 12, None, "groq/b".to_string())
                .await;
            assert!(
                state.expire_default_question(-1001, token).await.is_none()
            );
            assert_eq!(
                state
                    .expire_default_question(-1001, token2)
                    .await
                    .unwrap()
                    .message_id,
                12
            );
        });
    }
}
