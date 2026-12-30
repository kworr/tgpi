use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smol::lock::Mutex;

use crate::bot::state::{ChatKey, chat_key};
use crate::bot::transport::{ChatId, MessageId, ThreadId};
use crate::error::{Result, fail};
use crate::pi::cli_session::ModelInfo;

pub const PICKER_CACHE_TTL: Duration = Duration::from_secs(60 * 60);

/// The view associated with one picker message.
#[derive(Clone, Debug, Default)]
pub struct ModelPicker {
    pub models: Vec<ModelInfo>,
    pub filter: String,
    pub page: usize,
    pub message_id: MessageId,
    pub thread_id: Option<ThreadId>,
    pub generation: u64,
    pub refreshing: bool,
}

impl ModelPicker {
    pub fn new(
        models: Vec<ModelInfo>,
        filter: String,
        page: usize,
        thread_id: Option<ThreadId>,
    ) -> Self {
        Self {
            models,
            filter,
            page,
            thread_id,
            ..Default::default()
        }
    }
}

struct CacheRecord {
    picker: ModelPicker,
    expires_at: Instant,
}

#[derive(Default)]
struct PickerCacheInner {
    records: HashMap<(ChatId, MessageId), CacheRecord>,
    /// The single active picker message for each chat and topic.
    active: HashMap<ChatKey, (ChatId, MessageId)>,
}

/// In-memory picker views keyed by chat and message ID.
///
/// Each chat/topic has at most one active picker. Replacing it removes the old
/// view from memory immediately; delayed callbacks then fail as expired. Active
/// entries expire after the TTL.
#[derive(Clone)]
pub struct PickerCache {
    inner: Arc<Mutex<PickerCacheInner>>,
    operation: Arc<Mutex<()>>,
    ttl: Duration,
}

/// Clears an active refresh marker if the operation is dropped before finishing.
pub struct RefreshGuard {
    cache: PickerCache,
    chat_id: ChatId,
    message_id: MessageId,
    generation: u64,
    armed: bool,
}

impl RefreshGuard {
    /// Clear the refresh marker and disarm only after it is removed.
    ///
    /// If this future is cancelled while waiting for the cache mutex, the
    /// still-armed guard's `Drop` schedules the cleanup instead.
    pub async fn cancel(mut self) {
        self.cache
            .cancel_refresh(self.chat_id, self.message_id, self.generation)
            .await;
        self.disarm();
    }

    /// Prevent the drop cleanup from clearing a later refresh.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let cache = self.cache.clone();
        let chat_id = self.chat_id;
        let message_id = self.message_id;
        let generation = self.generation;
        smol::spawn(async move {
            cache.cancel_refresh(chat_id, message_id, generation).await;
        })
        .detach();
    }
}

#[derive(Clone, Debug)]
pub enum RefreshStart {
    Started { generation: u64 },
    Missing,
    Stale,
    AlreadyInProgress,
}

#[derive(Clone, Debug)]
pub enum ExpireOutcome {
    Removed(ModelPicker),
    NotDue(Instant),
    Gone,
}

impl PickerCache {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PickerCacheInner::default())),
            operation: Arc::new(Mutex::new(())),
            ttl,
        }
    }

    /// Insert a new picker and return the previously active target for deletion.
    pub async fn insert(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        thread_id: Option<ThreadId>,
        mut picker: ModelPicker,
    ) -> Option<(ChatId, MessageId)> {
        picker.message_id = message_id;
        picker.thread_id = thread_id;
        picker.refreshing = false;
        let now = Instant::now();
        let target = (chat_id, message_id);
        let key = chat_key(chat_id, thread_id);
        let mut inner = self.inner.lock().await;
        let old = inner.active.insert(key, target).filter(|old| *old != target);
        if let Some(old) = old {
            inner.records.remove(&old);
        }
        inner.records.insert(
            target,
            CacheRecord {
                picker,
                expires_at: now + self.ttl,
            },
        );
        old
    }

    /// Remove and return the active picker for a chat and topic, if known.
    pub async fn remove_active(
        &self,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
    ) -> Option<(ChatId, MessageId)> {
        let key = chat_key(chat_id, thread_id);
        let mut inner = self.inner.lock().await;
        let target = inner.active.remove(&key)?;
        inner.records.remove(&target);
        Some(target)
    }

    pub async fn get(&self, chat_id: ChatId, message_id: MessageId) -> Option<ModelPicker> {
        let target = (chat_id, message_id);
        let mut inner = self.inner.lock().await;
        let expired = inner
            .records
            .get(&target)
            .is_some_and(|record| !record.picker.refreshing && record.expires_at <= Instant::now());
        if expired {
            inner.records.remove(&target);
            inner.active.retain(|_, active| *active != target);
            return None;
        }
        inner.records.get(&target).map(|record| record.picker.clone())
    }

    pub async fn remove(&self, chat_id: ChatId, message_id: MessageId) -> Option<ModelPicker> {
        let target = (chat_id, message_id);
        let mut inner = self.inner.lock().await;
        inner.active.retain(|_, active| *active != target);
        inner.records.remove(&target).map(|record| record.picker)
    }

    /// Serialize Telegram/cache mutations without holding the cache lock during I/O.
    pub async fn lock_operation(&self) -> smol::lock::MutexGuard<'_, ()> {
        self.operation.lock().await
    }

    /// Applies a view update only if the expected generation is current.
    pub async fn update<F>(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        expected_generation: u64,
        update: F,
    ) -> Result<ModelPicker>
    where
        F: FnOnce(&mut ModelPicker),
    {
        let target = (chat_id, message_id);
        let now = Instant::now();
        let mut inner = self.inner.lock().await;
        let expired = inner
            .records
            .get(&target)
            .is_some_and(|record| !record.picker.refreshing && record.expires_at <= now);
        if expired {
            inner.records.remove(&target);
            inner.active.retain(|_, active| *active != target);
            return Err(fail("picker is missing or closed"));
        }
        let record = inner
            .records
            .get_mut(&target)
            .ok_or_else(|| fail("picker is missing or closed"))?;
        if record.picker.refreshing {
            return Err(fail("picker refresh is already in progress"));
        }
        if record.picker.generation != expected_generation {
            return Err(fail("picker generation is stale"));
        }
        update(&mut record.picker);
        record.picker.generation = record.picker.generation.wrapping_add(1);
        record.expires_at = now + self.ttl;
        Ok(record.picker.clone())
    }

    /// Starts a refresh and returns its generation token.
    pub async fn begin_refresh(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        expected_generation: u64,
    ) -> RefreshStart {
        let target = (chat_id, message_id);
        let now = Instant::now();
        let mut inner = self.inner.lock().await;
        let expired = inner
            .records
            .get(&target)
            .is_some_and(|record| !record.picker.refreshing && record.expires_at <= now);
        if expired {
            inner.records.remove(&target);
            inner.active.retain(|_, active| *active != target);
            return RefreshStart::Missing;
        }
        let Some(record) = inner.records.get_mut(&target) else {
            return RefreshStart::Missing;
        };
        if record.picker.generation != expected_generation {
            return RefreshStart::Stale;
        }
        if record.picker.refreshing {
            return RefreshStart::AlreadyInProgress;
        }
        let generation = record.picker.generation;
        record.picker.refreshing = true;
        record.expires_at = now + self.ttl;
        RefreshStart::Started { generation }
    }

    /// Build a drop guard that releases the refresh marker when dropped.
    pub fn refresh_guard(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        generation: u64,
    ) -> RefreshGuard {
        RefreshGuard {
            cache: self.clone(),
            chat_id,
            message_id,
            generation,
            armed: true,
        }
    }

    /// Clear a refresh marker after a failed replacement.
    pub async fn cancel_refresh(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        generation: u64,
    ) {
        let target = (chat_id, message_id);
        let mut inner = self.inner.lock().await;
        if let Some(record) = inner.records.get_mut(&target)
            && record.picker.refreshing
            && record.picker.generation == generation
        {
            record.picker.refreshing = false;
            record.expires_at = Instant::now() + self.ttl;
        }
    }

    /// Current expiry deadline for a picker, used by the expiry timer.
    pub async fn deadline(&self, chat_id: ChatId, message_id: MessageId) -> Option<Instant> {
        let target = (chat_id, message_id);
        self.inner
            .lock()
            .await
            .records
            .get(&target)
            .map(|record| record.expires_at)
    }

    /// Remove a due picker for the expiry timer and return it for deletion.
    pub async fn expire_if_due(&self, chat_id: ChatId, message_id: MessageId) -> ExpireOutcome {
        let target = (chat_id, message_id);
        let now = Instant::now();
        let mut inner = self.inner.lock().await;
        let Some(record) = inner.records.get_mut(&target) else {
            return ExpireOutcome::Gone;
        };
        if record.picker.refreshing {
            if record.expires_at <= now {
                record.expires_at = now + self.ttl;
            }
            return ExpireOutcome::NotDue(record.expires_at);
        }
        if record.expires_at > now {
            return ExpireOutcome::NotDue(record.expires_at);
        }
        let record = inner.records.remove(&target).expect("record exists");
        inner.active.retain(|_, active| *active != target);
        ExpireOutcome::Removed(record.picker)
    }
}

impl Default for PickerCache {
    fn default() -> Self {
        Self::with_ttl(PICKER_CACHE_TTL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Waker};

    fn model(name: &str) -> ModelInfo {
        ModelInfo {
            provider: "groq".to_string(),
            model: name.to_string(),
            context_window: "128K".to_string(),
            max_output: "8K".to_string(),
            supports_thinking: false,
            supports_images: false,
        }
    }

    #[test]
    fn cache_roundtrip_and_expiry() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache
                .insert(
                    1,
                    10,
                    Some(7),
                    ModelPicker::new(vec![model("a")], String::new(), 0, Some(7)),
                )
                .await;
            let got = cache.get(1, 10).await.unwrap();
            assert_eq!(got.message_id, 10);
            assert_eq!(got.thread_id, Some(7));
            assert!(cache.get(2, 10).await.is_none());
            cache.remove(1, 10).await;
            assert!(cache.get(1, 10).await.is_none());

            let expiring = PickerCache::with_ttl(Duration::ZERO);
            expiring.insert(1, 10, None, ModelPicker::default()).await;
            assert!(expiring.get(1, 10).await.is_none());
        });
    }

    #[test]
    fn replacing_active_picker_removes_old_view() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache.insert(1, 10, Some(7), ModelPicker::default()).await;
            let old = cache
                .insert(1, 11, Some(7), ModelPicker::default())
                .await;
            assert_eq!(old, Some((1, 10)));
            assert!(cache.get(1, 10).await.is_none());
            assert!(cache.get(1, 11).await.is_some());

            let other_topic = cache
                .insert(1, 12, Some(8), ModelPicker::default())
                .await;
            assert_eq!(other_topic, None);
            assert!(cache.get(1, 11).await.is_some());
            assert!(cache.get(1, 12).await.is_some());
        });
    }

    #[test]
    fn generation_and_refresh_are_checked() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache.insert(1, 10, None, ModelPicker::default()).await;
            let original = cache.get(1, 10).await.unwrap();
            let updated = cache
                .update(1, 10, original.generation, |picker| picker.page = 2)
                .await
                .unwrap();
            assert_eq!(updated.page, 2);
            assert!(
                cache
                    .update(1, 10, original.generation, |picker| picker.page = 3)
                    .await
                    .is_err()
            );

            assert!(matches!(
                cache.begin_refresh(1, 10, original.generation).await,
                RefreshStart::Stale
            ));
            let token = match cache.begin_refresh(1, 10, updated.generation).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected refresh start: {other:?}"),
            };
            assert!(matches!(
                cache.begin_refresh(1, 10, token).await,
                RefreshStart::AlreadyInProgress
            ));
            assert!(
                cache
                    .update(1, 10, token, |picker| picker.page = 4)
                    .await
                    .is_err()
            );
            cache.cancel_refresh(1, 10, token).await;
            assert!(!cache.get(1, 10).await.unwrap().refreshing);
        });
    }

    #[test]
    fn dropped_refresh_guard_clears_its_marker() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache.insert(1, 10, None, ModelPicker::default()).await;
            let token = match cache.begin_refresh(1, 10, 0).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected refresh start: {other:?}"),
            };
            assert!(cache.get(1, 10).await.unwrap().refreshing);
            drop(cache.refresh_guard(1, 10, token));
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if !cache.get(1, 10).await.unwrap().refreshing {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "dropped refresh guard left the marker set"
                );
                smol::Timer::after(Duration::from_millis(10)).await;
            }
        });
    }

    #[test]
    fn cancelled_guard_cancel_clears_marker_after_mutex_release() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache.insert(1, 10, None, ModelPicker::default()).await;
            let token = match cache.begin_refresh(1, 10, 0).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected refresh start: {other:?}"),
            };
            let guard = cache.refresh_guard(1, 10, token);
            let held = cache.inner.lock().await;
            let mut cancel = Box::pin(guard.cancel());
            let mut context = Context::from_waker(Waker::noop());
            assert!(
                cancel.as_mut().poll(&mut context).is_pending(),
                "cancel future did not wait for the cache mutex"
            );
            drop(cancel);
            drop(held);

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if !cache.get(1, 10).await.unwrap().refreshing {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "cancelled refresh guard left the marker set"
                );
                smol::Timer::after(Duration::from_millis(10)).await;
            }
        });
    }

    #[test]
    fn disarmed_refresh_guard_does_not_clear_a_retry() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache.insert(1, 10, None, ModelPicker::default()).await;
            let old_token = match cache.begin_refresh(1, 10, 0).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected refresh start: {other:?}"),
            };
            let mut guard = cache.refresh_guard(1, 10, old_token);
            guard.disarm();
            cache.cancel_refresh(1, 10, old_token).await;
            let new_token = match cache.begin_refresh(1, 10, old_token).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected retry start: {other:?}"),
            };
            assert_eq!(old_token, new_token);
            drop(guard);
            smol::Timer::after(Duration::from_millis(50)).await;
            assert!(
                cache.get(1, 10).await.unwrap().refreshing,
                "disarmed guard cleared the retry refresh marker"
            );
            cache.cancel_refresh(1, 10, new_token).await;
        });
    }

    #[test]
    fn stale_refresh_cleanup_does_not_clear_a_newer_refresh() {
        smol::block_on(async {
            let cache = PickerCache::default();
            cache.insert(1, 10, None, ModelPicker::default()).await;
            let old_token = match cache.begin_refresh(1, 10, 0).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected refresh start: {other:?}"),
            };
            cache.cancel_refresh(1, 10, old_token).await;
            let updated = cache
                .update(1, 10, old_token, |picker| picker.page = 1)
                .await
                .unwrap();
            let new_token = match cache.begin_refresh(1, 10, updated.generation).await {
                RefreshStart::Started { generation } => generation,
                other => panic!("unexpected refresh start: {other:?}"),
            };
            assert_ne!(old_token, new_token);
            cache.cancel_refresh(1, 10, old_token).await;
            assert!(
                cache.get(1, 10).await.unwrap().refreshing,
                "stale cleanup cleared the newer refresh marker"
            );
            cache.cancel_refresh(1, 10, new_token).await;
        });
    }

    #[test]
    fn expiry_outcome_removes_due_picker() {
        smol::block_on(async {
            let cache = PickerCache::with_ttl(Duration::ZERO);
            cache.insert(1, 10, None, ModelPicker::default()).await;
            match cache.expire_if_due(1, 10).await {
                ExpireOutcome::Removed(picker) => assert_eq!(picker.message_id, 10),
                other => panic!("unexpected expiry outcome: {other:?}"),
            }
            assert!(matches!(
                cache.expire_if_due(1, 10).await,
                ExpireOutcome::Gone
            ));
        });
    }
}
