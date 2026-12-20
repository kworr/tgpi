use smol::lock::RwLock;
use std::collections::HashMap;
use std::sync::Arc;

use crate::config::TgpiConfig;
use crate::error::Result;
use crate::pi::cli_session::CliSession;
use crate::pi::session::{PiSession, SessionContext, SessionInfo};
use crate::store::ChatStore;

/// Manages per-chat Pi sessions.
///
/// Each Telegram chat (identified by `SessionContext`) gets its own
/// `PiSession` wrapping a Pi agent instance.
#[derive(Clone)]
pub struct SessionRegistry {
    inner: Arc<RwLock<SessionRegistryInner>>,
    config: Arc<TgpiConfig>,
    /// Durable chat state: a restarted bot resumes the session each chat had.
    store: Arc<ChatStore>,
}

impl std::fmt::Debug for SessionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRegistry").finish()
    }
}

struct SessionRegistryInner {
    sessions: HashMap<SessionContext, Arc<dyn PiSession>>,
    bootstrap_session_path: Option<std::path::PathBuf>,
}

fn select_session_path(
    bootstrap: Option<std::path::PathBuf>,
    stored: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    bootstrap
        .filter(|path| path.exists())
        .or_else(|| stored.filter(|path| path.exists()))
}

impl SessionRegistry {
    pub fn new(config: Arc<TgpiConfig>, store: Arc<ChatStore>) -> Self {
        let bootstrap = config.pi_session_path.clone();
        Self {
            inner: Arc::new(RwLock::new(SessionRegistryInner {
                sessions: HashMap::new(),
                bootstrap_session_path: bootstrap,
            })),
            config,
            store,
        }
    }

    /// Get an existing session or create a new one for the given context.
    pub async fn get_or_create(&self, ctx: &SessionContext) -> Result<Arc<dyn PiSession>> {
        // Check if session already exists
        {
            let inner = self.inner.read().await;
            if let Some(session) = inner.sessions.get(ctx) {
                return Ok(session.clone());
            }
        }

        // Create a new session
        let mut inner = self.inner.write().await;

        // Double-check after acquiring write lock
        if let Some(session) = inner.sessions.get(ctx) {
            return Ok(session.clone());
        }

        // Consume bootstrap path on first call, else resume what this chat had.
        let stored = self
            .store
            .get(&ctx.to_string())
            .await
            .and_then(|chat| chat.session_path);
        let bootstrap = select_session_path(inner.bootstrap_session_path.take(), stored);

        let session = CliSession::create(self.config.clone(), ctx.clone(), bootstrap).await?;

        let session: Arc<dyn PiSession> = Arc::new(session);
        inner.sessions.insert(ctx.clone(), session.clone());

        Ok(session)
    }

    /// Create and install a fresh session without using the bootstrap path or
    /// restoring the chat's previous stored session.
    ///
    /// The write lock covers replacement and the durable binding update, so a
    /// concurrent lookup cannot reinsert the old session during `/new`.
    pub async fn create_new(&self, ctx: &SessionContext) -> Result<Arc<dyn PiSession>> {
        let mut inner = self.inner.write().await;
        let session = CliSession::create(self.config.clone(), ctx.clone(), None).await?;
        let session: Arc<dyn PiSession> = Arc::new(session);

        if let Some(old) = inner.sessions.remove(ctx) {
            old.dispose().await.ok();
        }
        inner.sessions.insert(ctx.clone(), session.clone());

        let session_path = session.info().session_path.clone();
        self.store
            .update(&ctx.to_string(), |chat| {
                chat.session_path = Some(session_path);
            })
            .await?;
        Ok(session)
    }

    /// Remove a session for the given context.
    pub async fn remove(&self, ctx: &SessionContext) {
        let mut inner = self.inner.write().await;
        if let Some(session) = inner.sessions.remove(ctx) {
            session.dispose().await.ok();
        }
    }

    /// List all active sessions.
    pub async fn list(&self) -> Vec<SessionInfo> {
        let inner = self.inner.read().await;
        inner.sessions.values().map(|s| s.info()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
