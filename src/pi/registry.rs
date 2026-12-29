use log::warn;
use smol::lock::{Mutex, RwLock};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use crate::config::TgpiConfig;
use crate::conversation::GENERAL_THREAD_ID;
use crate::error::{Result, pi_session};
use crate::pi::rpc_session::RpcSession;
use crate::pi::session::{PiSession, SessionContext, SessionInfo};
use crate::store::ChatStore;

pub(crate) type SessionFuture = Pin<Box<dyn Future<Output = Result<Arc<dyn PiSession>>> + Send>>;
pub(crate) type SessionFactory = dyn Fn(
        Arc<TgpiConfig>,
        SessionContext,
        Option<std::path::PathBuf>,
    ) -> SessionFuture
    + Send
    + Sync;

fn general_session_error() -> stacked_errors::Error {
    pi_session("General topic cannot own a session")
}

fn is_general_context(ctx: &SessionContext) -> bool {
    ctx.chat_id < 0 && ctx.message_thread_id == GENERAL_THREAD_ID
}

fn actor_only_error() -> stacked_errors::Error {
    pi_session("Session creation is restricted to the conversation actor")
}

#[derive(Default)]
struct BootstrapState {
    path: Option<std::path::PathBuf>,
    owner: Option<SessionContext>,
}

/// Manages session state for one topic actor or a control-only root.
///
/// Each Telegram forum topic (identified by `SessionContext`) gets its own
/// `PiSession` wrapping a Pi agent instance.
#[derive(Clone)]
pub struct SessionRegistry {
    inner: Arc<RwLock<SessionRegistryInner>>,
    config: Arc<TgpiConfig>,
    /// Durable chat state: a restarted bot resumes the session each chat had.
    store: Arc<ChatStore>,
    factory: Arc<SessionFactory>,
    bootstrap: Arc<StdMutex<BootstrapState>>,
    creation_allowed: bool,
}

impl std::fmt::Debug for SessionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRegistry").finish()
    }
}

struct SessionRegistryInner {
    sessions: HashMap<SessionContext, Arc<dyn PiSession>>,
    initializing: HashMap<SessionContext, Arc<Mutex<()>>>,
}

struct BootstrapReservation {
    registry: SessionRegistry,
    ctx: SessionContext,
    armed: bool,
}

impl BootstrapReservation {
    fn commit(mut self) {
        self.registry.finish_bootstrap(&self.ctx, true);
        self.armed = false;
    }
}

impl Drop for BootstrapReservation {
    fn drop(&mut self) {
        if self.armed {
            self.registry.finish_bootstrap(&self.ctx, false);
        }
    }
}

#[cfg(test)]
fn select_session_path(
    bootstrap: Option<std::path::PathBuf>,
    stored: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    bootstrap
        .filter(|path| path.exists())
        .or_else(|| stored.filter(|path| path.exists()))
}

async fn ensure_path_available(
    store: &ChatStore,
    ctx: &SessionContext,
    path: &std::path::Path,
) -> Result<()> {
    if store.session_path_conflict(path, &ctx.to_string()).await? {
        return Err(pi_session(format!(
            "Session is bound to another topic: {}",
            path.display()
        )));
    }
    Ok(())
}

impl SessionRegistry {
    pub fn new(config: Arc<TgpiConfig>, store: Arc<ChatStore>) -> Self {
        let factory: Arc<SessionFactory> = Arc::new(|config, ctx, bootstrap| {
            Box::pin(async move {
                let session = RpcSession::create(config, ctx, bootstrap).await?;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        Self::with_factory(config, store, factory)
    }

    pub(crate) fn with_factory(
        config: Arc<TgpiConfig>,
        store: Arc<ChatStore>,
        factory: Arc<SessionFactory>,
    ) -> Self {
        let bootstrap = config.pi_session_path.clone();
        Self {
            inner: Arc::new(RwLock::new(SessionRegistryInner {
                sessions: HashMap::new(),
                initializing: HashMap::new(),
            })),
            config,
            store,
            factory,
            bootstrap: Arc::new(StdMutex::new(BootstrapState {
                path: bootstrap,
                owner: None,
            })),
            creation_allowed: true,
        }
    }

    fn empty_like(&self, creation_allowed: bool) -> Self {
        Self {
            inner: Arc::new(RwLock::new(SessionRegistryInner {
                sessions: HashMap::new(),
                initializing: HashMap::new(),
            })),
            config: self.config.clone(),
            store: self.store.clone(),
            factory: self.factory.clone(),
            bootstrap: self.bootstrap.clone(),
            creation_allowed,
        }
    }

    /// Create an independent session owner that shares only factory and bootstrap state.
    pub(crate) fn fork(&self) -> Self {
        self.empty_like(self.creation_allowed)
    }

    /// Create a control-plane registry that cannot create or expose sessions.
    pub(crate) fn control_only(&self) -> Self {
        self.empty_like(false)
    }

    fn reserve_path(
        &self,
        ctx: &SessionContext,
        stored: Option<std::path::PathBuf>,
    ) -> (
        Option<std::path::PathBuf>,
        Option<BootstrapReservation>,
    ) {
        let stored = stored.filter(|path| path.exists());
        let mut state = self
            .bootstrap
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner.is_some() {
            return (stored, None);
        }
        let Some(path) = state.path.clone().filter(|path| path.exists()) else {
            state.path = None;
            return (stored, None);
        };
        state.owner = Some(ctx.clone());
        let reservation = BootstrapReservation {
            registry: self.clone(),
            ctx: ctx.clone(),
            armed: true,
        };
        (Some(path), Some(reservation))
    }

    fn finish_bootstrap(&self, ctx: &SessionContext, consume: bool) {
        let mut state = self
            .bootstrap
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.owner.as_ref() != Some(ctx) {
            return;
        }
        if consume {
            state.path = None;
        }
        state.owner = None;
    }

    /// Get an existing session or create a new one for the given context.
    pub async fn get_or_create(&self, ctx: &SessionContext) -> Result<Arc<dyn PiSession>> {
        if is_general_context(ctx) {
            return Err(general_session_error());
        }
        if !self.creation_allowed {
            return Err(actor_only_error());
        }
        if let Some(session) = self.get(ctx).await {
            return Ok(session);
        }

        // Only this chat waits during store I/O and process creation.
        let initializing = self.initialization_lock(ctx).await;
        let _initializing = initializing.lock().await;
        if let Some(session) = self.get(ctx).await {
            return Ok(session);
        }

        let stored = self
            .store
            .get(&ctx.to_string())
            .await?
            .and_then(|chat| chat.session_path);
        let (bootstrap, reservation) = self.reserve_path(ctx, stored);
        if let Some(path) = bootstrap.as_deref() {
            ensure_path_available(&self.store, ctx, path).await?;
        }
        let session = (self.factory)(self.config.clone(), ctx.clone(), bootstrap).await?;
        let session_path = session.info().session_path.clone();
        let result: Result<()> = async {
            ensure_path_available(&self.store, ctx, &session_path).await?;
            // Restart must restore this conversation even when status messages are off.
            self.store
                .update(&ctx.to_string(), |chat| {
                    chat.session_path = Some(session_path);
                })
                .await?;
            self.inner
                .write()
                .await
                .sessions
                .insert(ctx.clone(), session.clone());
            Ok(())
        }
        .await;
        if let Err(error) = result {
            if let Err(dispose_error) = session.dispose().await {
                warn!("failed to dispose session after setup error: error={dispose_error}");
            }
            return Err(error);
        }
        if let Some(reservation) = reservation {
            reservation.commit();
        }
        Ok(session)
    }

    /// Get an existing session without creating one.
    pub async fn get(&self, ctx: &SessionContext) -> Option<Arc<dyn PiSession>> {
        if is_general_context(ctx) || !self.creation_allowed {
            return None;
        }
        self.inner.read().await.sessions.get(ctx).cloned()
    }

    async fn initialization_lock(&self, ctx: &SessionContext) -> Arc<Mutex<()>> {
        self.inner
            .write()
            .await
            .initializing
            .entry(ctx.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Create and install a fresh session without using the bootstrap path or
    /// restoring the chat's previous stored session. The per-chat initialization
    /// lock prevents a concurrent lookup from reinserting the old session.
    pub async fn create_new(&self, ctx: &SessionContext) -> Result<Arc<dyn PiSession>> {
        if is_general_context(ctx) {
            return Err(general_session_error());
        }
        if !self.creation_allowed {
            return Err(actor_only_error());
        }
        let initializing = self.initialization_lock(ctx).await;
        let _initializing = initializing.lock().await;
        let session = (self.factory)(self.config.clone(), ctx.clone(), None).await?;
        let session_path = session.info().session_path.clone();
        if let Err(error) = self
            .store
            .update(&ctx.to_string(), |chat| {
                chat.session_path = Some(session_path);
            })
            .await
        {
            if let Err(dispose_error) = session.dispose().await {
                warn!("failed to dispose session after binding save error: error={dispose_error}");
            }
            return Err(error);
        }
        let old = self
            .inner
            .write()
            .await
            .sessions
            .insert(ctx.clone(), session.clone());
        if let Some(old) = old
            && let Err(error) = old.dispose().await
        {
            warn!("failed to dispose replaced session: error={error}");
        }
        Ok(session)
    }

    /// Dispose and remove a session. Failed disposal retains the owner for retry.
    pub async fn remove(&self, ctx: &SessionContext) -> Result<()> {
        if is_general_context(ctx) || !self.creation_allowed {
            return Ok(());
        }
        let initializing = self.initialization_lock(ctx).await;
        let _initializing = initializing.lock().await;
        let session = self.inner.read().await.sessions.get(ctx).cloned();
        if let Some(session) = session {
            session.dispose().await?;
            self.inner.write().await.sessions.remove(ctx);
        }
        Ok(())
    }

    /// List all active sessions.
    pub async fn list(&self) -> Vec<SessionInfo> {
        if !self.creation_allowed {
            return Vec::new();
        }
        let inner = self.inner.read().await;
        inner.sessions.values().map(|s| s.info()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::cli_session::CliSession;

    #[test]
    fn missing_bootstrap_uses_existing_stored_session() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let stored = dir.path().join("stored.jsonl");
        std::fs::write(&stored, "").expect("write stored session");

        assert_eq!(
            select_session_path(
                Some(dir.path().join("missing.jsonl")),
                Some(stored.clone()),
            ),
            Some(stored)
        );
    }

    #[test]
    fn existing_bootstrap_precedes_stored_session() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let bootstrap = dir.path().join("bootstrap.jsonl");
        let stored = dir.path().join("stored.jsonl");
        std::fs::write(&bootstrap, "").expect("write bootstrap session");
        std::fs::write(&stored, "").expect("write stored session");

        assert_eq!(
            select_session_path(Some(bootstrap.clone()), Some(stored)),
            Some(bootstrap)
        );
    }

    fn test_config(dir: &std::path::Path) -> Arc<TgpiConfig> {
        Arc::new(TgpiConfig {
            telegram_bot_token: String::new(),
            telegram_allowed_user_ids: Vec::new(),
            workspace: dir.to_path_buf(),
            proxy: None,
            log_level: String::new(),
            tool_verbosity: Default::default(),
            openai_api_key: None,
            sherpa_onnx_model_dir: None,
            sherpa_onnx_num_threads: 1,
            pi_session_path: None,
            pi_timeout_secs: 1,
            pi_compact_threshold_tokens: 0,
            status_enabled: false,
            status_update_every: 0,
            status_pin: false,
            session_retention_days: 365,
            config_source: crate::config::ConfigSource::Missing,
        })
    }

    type CallLog = Arc<std::sync::Mutex<Vec<(i64, Option<std::path::PathBuf>)>>>;

    fn recording_factory(dir: &std::path::Path, calls: CallLog, fail: bool) -> Arc<SessionFactory> {
        let dir = dir.to_path_buf();
        Arc::new(move |config, ctx, bootstrap| {
            let calls = calls.clone();
            let dir = dir.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .expect("call log")
                    .push((ctx.chat_id, bootstrap.clone()));
                if fail {
                    return Err(crate::error::pi_process(
                        "recorded factory failure".to_string(),
                    ));
                }
                let path = bootstrap.unwrap_or_else(|| {
                    dir.join(format!("session-{}.jsonl", ctx.chat_id))
                });
                std::fs::write(&path, "").expect("write session");
                let session = CliSession::create(config, ctx, Some(path)).await?;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        })
    }

    #[test]
    fn control_only_registry_rejects_creation() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let calls = CallLog::default();
        let registry = SessionRegistry::with_factory(
            test_config(dir.path()),
            Arc::new(ChatStore::load(dir.path().join("state.db"))),
            recording_factory(dir.path(), calls.clone(), true),
        )
        .control_only();
        let ctx = SessionContext {
            chat_id: 1,
            message_thread_id: 20,
        };

        smol::block_on(async {
            let get_error = registry
                .get_or_create(&ctx)
                .await
                .err()
                .expect("control-only get_or_create must fail");
            let create_error = registry
                .create_new(&ctx)
                .await
                .err()
                .expect("control-only create_new must fail");
            assert!(get_error.to_string().contains("actor"), "{get_error}");
            assert!(
                create_error.to_string().contains("actor"),
                "{create_error}"
            );
            assert!(calls.lock().expect("call log").is_empty());
        });
    }

    #[test]
    fn fork_restores_bootstrap_after_failure() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let bootstrap = dir.path().join("bootstrap.jsonl");
        std::fs::write(&bootstrap, "").expect("write bootstrap");
        let mut config = test_config(dir.path());
        Arc::get_mut(&mut config)
            .expect("unique config")
            .pi_session_path = Some(bootstrap.clone());
        let calls = CallLog::default();
        let prototype = SessionRegistry::with_factory(
            config,
            Arc::new(ChatStore::load(dir.path().join("state.db"))),
            recording_factory(dir.path(), calls.clone(), true),
        );
        let first = prototype.fork();
        let second = prototype.fork();

        smol::block_on(async {
            assert!(
                first
                    .get_or_create(&SessionContext {
                        chat_id: 1,
                        message_thread_id: 20,
                    })
                    .await
                    .is_err(),
                "first creation must fail"
            );
            assert!(
                second
                    .get_or_create(&SessionContext {
                        chat_id: 2,
                        message_thread_id: 20,
                    })
                    .await
                    .is_err(),
                "second creation must fail"
            );
        });

        let calls = calls.lock().expect("call log");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, Some(bootstrap.clone()));
        assert_eq!(calls[1].1, Some(bootstrap));
    }

    #[test]
    fn forked_registries_keep_sessions_isolated() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let bootstrap = dir.path().join("bootstrap.jsonl");
        std::fs::write(&bootstrap, "").expect("write bootstrap");
        let mut config = test_config(dir.path());
        Arc::get_mut(&mut config)
            .expect("unique config")
            .pi_session_path = Some(bootstrap.clone());
        let calls = CallLog::default();
        let prototype = SessionRegistry::with_factory(
            config,
            Arc::new(ChatStore::load(dir.path().join("state.db"))),
            recording_factory(dir.path(), calls.clone(), false),
        );
        let first = prototype.fork();
        let second = prototype.fork();
        let first_ctx = SessionContext {
            chat_id: 1,
            message_thread_id: 20,
        };
        let second_ctx = SessionContext {
            chat_id: 2,
            message_thread_id: 20,
        };

        smol::block_on(async {
            first
                .get_or_create(&first_ctx)
                .await
                .expect("first session");
            second
                .get_or_create(&second_ctx)
                .await
                .expect("second session");

            assert!(first.get(&first_ctx).await.is_some());
            assert!(first.get(&second_ctx).await.is_none());
            assert!(second.get(&second_ctx).await.is_some());
            assert!(second.get(&first_ctx).await.is_none());
            first.remove(&first_ctx).await.expect("remove first");
            second.remove(&second_ctx).await.expect("remove second");
        });

        let calls = calls.lock().expect("call log");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, Some(bootstrap));
        assert_eq!(calls[1].1, None);
    }

    #[test]
    fn stored_session_cannot_be_shared_by_another_topic() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let shared = dir.path().join("shared.jsonl");
        std::fs::write(&shared, "").expect("write shared session");
        let store = Arc::new(ChatStore::load(dir.path().join("state.db")));
        let calls = CallLog::default();
        let registry = SessionRegistry::with_factory(
            test_config(dir.path()),
            store.clone(),
            recording_factory(dir.path(), calls.clone(), true),
        );
        let ctx = SessionContext {
            chat_id: 2,
            message_thread_id: 20,
        };

        smol::block_on(async {
            for key in ["1::20", "2::20"] {
                store
                    .update(key, |chat| {
                        chat.session_path = Some(shared.clone());
                    })
                    .await
                    .expect("seed shared binding");
            }
            let error = registry
                .get_or_create(&ctx)
                .await
                .err()
                .expect("cross-topic session must be rejected");
            assert!(error.to_string().contains("another topic"), "{error}");
            assert!(calls.lock().expect("call log").is_empty());
        });
    }

    #[test]
    fn general_never_creates_or_restores_a_session() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session_path = dir.path().join("session.jsonl");
        std::fs::write(&session_path, "").expect("write session");
        let store = Arc::new(ChatStore::load(dir.path().join("state.db")));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory_calls = calls.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |_, _, _| {
            let calls = factory_calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(crate::error::pi_process(
                    "unexpected factory call".to_string(),
                ))
            })
        });
        let registry =
            SessionRegistry::with_factory(test_config(dir.path()), store.clone(), factory);
        let general = SessionContext {
            chat_id: -1001,
            message_thread_id: crate::conversation::GENERAL_THREAD_ID,
        };

        smol::block_on(async {
            for key in ["-1001", "-1001::1"] {
                store
                    .update(key, |chat| {
                        chat.session_path = Some(session_path.clone());
                    })
                    .await
                    .expect("seed General binding");
            }

            let get_error = registry
                .get_or_create(&general)
                .await
                .err()
                .expect("General get_or_create must fail");
            let create_error = registry
                .create_new(&general)
                .await
                .err()
                .expect("General create_new must fail");

            assert!(get_error.to_string().contains("General"), "{get_error}");
            assert!(
                create_error.to_string().contains("General"),
                "{create_error}"
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn session_creation_persists_path_for_restart() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session_path = dir.path().join("session.jsonl");
        std::fs::write(&session_path, "").expect("write session");
        let store = Arc::new(ChatStore::load(dir.path().join("state.db")));
        let bootstraps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory_bootstraps = bootstraps.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, bootstrap| {
            let session_path = session_path.clone();
            let bootstraps = factory_bootstraps.clone();
            Box::pin(async move {
                bootstraps.lock().expect("bootstrap log").push(bootstrap.clone());
                let session = CliSession::create(
                    config,
                    ctx,
                    bootstrap.or(Some(session_path)),
                )
                .await?;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        let registry = SessionRegistry::with_factory(
            test_config(dir.path()),
            store.clone(),
            factory,
        );
        let ctx = SessionContext {
            chat_id: 1,
            message_thread_id: 20,
        };

        smol::block_on(async {
            registry
                .get_or_create(&ctx)
                .await
                .expect("create session");
            let stored = store
                .get(&ctx.to_string())
                .await
                .expect("read chat")
                .and_then(|chat| chat.session_path);
            assert_eq!(stored.as_deref(), Some(dir.path().join("session.jsonl").as_path()));

            registry.remove(&ctx).await.expect("remove session");
            registry
                .get_or_create(&ctx)
                .await
                .expect("restart session");
            let bootstraps = bootstraps.lock().expect("bootstrap log");
            assert_eq!(bootstraps.len(), 2);
            assert_eq!(
                bootstraps[1].as_deref(),
                Some(dir.path().join("session.jsonl").as_path())
            );
        });
    }

    #[test]
    fn failed_create_new_keeps_previous_session_and_binding() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = Arc::new(ChatStore::load(dir.path().join("state.db")));
        let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory_dir = dir.path().to_path_buf();
        let factory_next = next.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, bootstrap| {
            let dir = factory_dir.clone();
            let next = factory_next.clone();
            Box::pin(async move {
                let n = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let path = bootstrap
                    .unwrap_or_else(|| dir.join(format!("session-{}-{n}.jsonl", ctx.chat_id)));
                std::fs::write(&path, "").expect("write session");
                let session = CliSession::create(config, ctx, Some(path)).await?;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        let registry = SessionRegistry::with_factory(
            test_config(dir.path()),
            store.clone(),
            factory,
        );
        let ctx = SessionContext {
            chat_id: 1,
            message_thread_id: 20,
        };

        smol::block_on(async {
            let old = registry.get_or_create(&ctx).await.expect("first session");
            let old_path = old.info().session_path;
            assert_eq!(
                store
                    .get(&ctx.to_string())
                    .await
                    .expect("read chat")
                    .and_then(|chat| chat.session_path),
                Some(old_path.clone())
            );
            store.fail_updates(true);
            let error = registry
                .create_new(&ctx)
                .await
                .err()
                .expect("binding save must fail");
            store.fail_updates(false);
            assert!(error.to_string().contains("injected"), "{error}");
            let current = registry.get(&ctx).await.expect("previous session kept");
            assert!(Arc::ptr_eq(&old, &current), "active session changed");
            assert_eq!(
                store
                    .get(&ctx.to_string())
                    .await
                    .expect("read chat")
                    .and_then(|chat| chat.session_path),
                Some(old_path),
                "stored binding changed"
            );
        });
    }

    #[test]
    fn read_failure_during_restore_keeps_binding() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = Arc::new(ChatStore::load(dir.path().join("state.db")));
        let calls: CallLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory = recording_factory(dir.path(), calls.clone(), false);
        let registry = SessionRegistry::with_factory(
            test_config(dir.path()),
            store.clone(),
            factory,
        );
        let ctx = SessionContext {
            chat_id: 1,
            message_thread_id: 20,
        };

        smol::block_on(async {
            let saved = dir.path().join("stored.jsonl");
            std::fs::write(&saved, "").expect("write stored session");
            store
                .update(&ctx.to_string(), |chat| {
                    chat.session_path = Some(saved.clone());
                })
                .await
                .expect("save binding");
            store.fail_reads(true);
            let error = registry
                .get_or_create(&ctx)
                .await
                .err()
                .expect("read failure must propagate");
            let conflict_error = ensure_path_available(&store, &ctx, &saved)
                .await
                .expect_err("conflict read failure must propagate");
            store.fail_reads(false);

            assert!(error.to_string().contains("injected"), "{error}");
            assert!(
                conflict_error.to_string().contains("injected"),
                "{conflict_error}"
            );
            assert!(calls.lock().expect("call log").is_empty(), "factory started");
            let stored = store
                .get(&ctx.to_string())
                .await
                .expect("read chat")
                .expect("stored chat");
            assert_eq!(stored.session_path, Some(saved));
        });
    }

    #[test]
    fn session_creation_does_not_block_another_chat() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let dir = dir.path().to_path_buf();
        let store = Arc::new(ChatStore::load(dir.join("state.db")));
        let (entered_tx, entered_rx) = smol::channel::bounded(1);
        let (release_tx, release_rx) = smol::channel::bounded(1);
        let factory_dir = dir.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, _bootstrap| {
            let entered_tx = entered_tx.clone();
            let release_rx = release_rx.clone();
            let dir = factory_dir.clone();
            Box::pin(async move {
                if ctx.chat_id == 1 {
                    entered_tx.try_send(()).expect("signal entered");
                    release_rx.recv().await.expect("wait for release");
                }
                let session_path = dir.join(format!("session-{}.jsonl", ctx.chat_id));
                std::fs::write(&session_path, "").expect("write session");
                let session = CliSession::create(config, ctx, Some(session_path)).await?;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        let registry = SessionRegistry::with_factory(test_config(&dir), store, factory);

        smol::block_on(async {
            let first_registry = registry.clone();
            let first = smol::spawn(async move {
                first_registry
                    .get_or_create(&SessionContext {
                        chat_id: 1,
                        message_thread_id: 20,
                    })
                    .await
            });
            entered_rx.recv().await.expect("first creation started");

            let second = smol::future::or(
                async {
                    Some(
                        registry
                            .get_or_create(&SessionContext {
                                chat_id: 2,
                                message_thread_id: 20,
                            })
                            .await,
                    )
                },
                async {
                    smol::Timer::after(std::time::Duration::from_millis(100)).await;
                    None
                },
            )
            .await;
            release_tx.try_send(()).expect("release first creation");
            first.await.expect("first session");

            assert!(
                matches!(second, Some(Ok(_))),
                "unrelated chat waited for the first session creation"
            );
        });
    }
}
