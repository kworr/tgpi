use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smol::lock::Mutex;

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
    /// Closed after selection or replacement; retained to reject delayed redraws.
    pub retired: bool,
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

/// In-memory picker views keyed by chat and message ID.
///
/// Active entries expire after the TTL. Refreshing entries remain until their
/// operation finishes, and retired tombstones remain for the process lifetime
/// so delayed callbacks cannot recreate a closed picker.
#[derive(Clone)]
pub struct PickerCache {
    inner: Arc<Mutex<HashMap<(ChatId, MessageId), CacheRecord>>>,
    operation: Arc<Mutex<()>>,
    ttl: Duration,
}

#[derive(Clone, Debug)]
pub enum RefreshStart {
    Started {
        generation: u64,
        preview: ModelPicker,
    },
    Missing,
    Stale,
    AlreadyInProgress,
}

impl PickerCache {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            operation: Arc::new(Mutex::new(())),
            ttl,
        }
    }

    pub async fn insert(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        thread_id: Option<ThreadId>,
        mut picker: ModelPicker,
    ) {
        picker.message_id = message_id;
        picker.thread_id = thread_id;
        let now = Instant::now();
        let mut inner = self.inner.lock().await;
        Self::purge_expired(&mut inner, now);
        inner.insert(
            (chat_id, message_id),
            CacheRecord {
                picker,
                expires_at: now + self.ttl,
            },
        );
    }

    pub async fn get(&self, chat_id: ChatId, message_id: MessageId) -> Option<ModelPicker> {
        let mut inner = self.inner.lock().await;
        Self::purge_expired(&mut inner, Instant::now());
        inner
            .get(&(chat_id, message_id))
            .map(|record| record.picker.clone())
    }

    pub async fn remove(&self, chat_id: ChatId, message_id: MessageId) -> Option<ModelPicker> {
        let mut inner = self.inner.lock().await;
        Self::purge_expired(&mut inner, Instant::now());
        inner
            .remove(&(chat_id, message_id))
            .map(|record| record.picker)
    }

    /// Serialize Telegram/cache mutations without holding the cache lock during I/O.
    pub async fn lock_operation(&self) -> smol::lock::MutexGuard<'_, ()> {
        self.operation.lock().await
    }

    /// Close a picker and retain a tombstone so delayed callbacks cannot recreate it.
    pub async fn retire(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        thread_id: Option<ThreadId>,
    ) {
        let mut inner = self.inner.lock().await;
        let now = Instant::now();
        let record = inner
            .entry((chat_id, message_id))
            .or_insert_with(|| CacheRecord {
                picker: ModelPicker {
                    message_id,
                    thread_id,
                    ..Default::default()
                },
                expires_at: now + self.ttl,
            });
        record.picker.message_id = message_id;
        record.picker.thread_id = thread_id;
        record.picker.refreshing = false;
        record.picker.retired = true;
        record.picker.generation = record.picker.generation.wrapping_add(1);
        record.expires_at = now + self.ttl;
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
        let mut inner = self.inner.lock().await;
        Self::purge_expired(&mut inner, Instant::now());
        let record = inner
            .get_mut(&(chat_id, message_id))
            .ok_or_else(|| fail("picker is missing or closed"))?;
        if record.picker.retired {
            return Err(fail("picker is missing or closed"));
        }
        if record.picker.refreshing {
            return Err(fail("picker refresh is already in progress"));
        }
        if record.picker.generation != expected_generation {
            return Err(fail("picker generation is stale"));
        }
        update(&mut record.picker);
        record.picker.generation = record.picker.generation.wrapping_add(1);
        record.expires_at = Instant::now() + self.ttl;
        Ok(record.picker.clone())
    }

    /// Starts a refresh and returns its generation token and a preview of the view.
    pub async fn begin_refresh(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        expected_generation: u64,
    ) -> RefreshStart {
        let mut inner = self.inner.lock().await;
        Self::purge_expired(&mut inner, Instant::now());
        let Some(record) = inner.get_mut(&(chat_id, message_id)) else {
            return RefreshStart::Missing;
        };
        if record.picker.retired {
            return RefreshStart::Missing;
        }
        if record.picker.generation != expected_generation {
            return RefreshStart::Stale;
        }
        if record.picker.refreshing {
            return RefreshStart::AlreadyInProgress;
        }
        let generation = record.picker.generation;
        record.picker.refreshing = true;
        record.expires_at = Instant::now() + self.ttl;
        let mut preview = record.picker.clone();
        preview.generation = generation.wrapping_add(1);
        RefreshStart::Started {
            generation,
            preview,
        }
    }

    /// Commits a refresh only if its generation token is still current.
    pub async fn finish_refresh(
        &self,
        chat_id: ChatId,
        message_id: MessageId,
        generation: u64,
        models: Option<Vec<ModelInfo>>,
    ) -> Option<ModelPicker> {
        let mut inner = self.inner.lock().await;
        Self::purge_expired(&mut inner, Instant::now());
        let record = inner.get_mut(&(chat_id, message_id))?;
        if record.picker.retired
            || !record.picker.refreshing
            || record.picker.generation != generation
        {
            return None;
        }
        record.picker.refreshing = false;
        if let Some(models) = models {
            record.picker.models = models;
            record.picker.generation = generation.wrapping_add(1);
        }
        record.expires_at = Instant::now() + self.ttl;
        Some(record.picker.clone())
    }

    fn purge_expired(inner: &mut HashMap<(ChatId, MessageId), CacheRecord>, now: Instant) {
        inner.retain(|_, record| {
            record.picker.refreshing || record.picker.retired || record.expires_at > now
        });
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
            let (token, refreshing) = match cache.begin_refresh(1, 10, updated.generation).await {
                RefreshStart::Started {
                    generation,
                    preview,
                } => (generation, preview),
                other => panic!("unexpected refresh start: {other:?}"),
            };
            assert!(refreshing.refreshing);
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
            let finished = cache
                .finish_refresh(1, 10, token, Some(vec![model("b")]))
                .await
                .unwrap();
            assert!(!finished.refreshing);
            assert_eq!(finished.models.len(), 1);
            assert!(cache.finish_refresh(1, 10, token, None).await.is_none());
        });
    }

    #[test]
    fn retired_pickers_remain_closed() {
        smol::block_on(async {
            let cache = PickerCache::with_ttl(Duration::ZERO);
            cache.insert(1, 10, None, ModelPicker::default()).await;
            cache.retire(1, 10, None).await;

            assert!(cache.get(1, 10).await.is_some_and(|picker| picker.retired));
            assert!(matches!(
                cache.begin_refresh(1, 10, 0).await,
                RefreshStart::Missing
            ));
            assert!(
                cache
                    .update(1, 10, 0, |picker| picker.page = 2)
                    .await
                    .is_err()
            );
        });
    }
}
