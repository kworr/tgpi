//! Persistent per-chat state in `state.toml`.
//!
//! tgpi keeps its chat bindings on disk so that a restart does not orphan the
//! session it was working in, nor lose the status message it pins.
//!
//! ```toml
//! [[chat]]
//! key = "101::5"
//! session_path = "/home/rock/.local/share/tgpi/sessions/…/session.jsonl"
//! status_message_id = 42
//! topic_name = "Fix the status line"
//! ```

use std::path::{Path, PathBuf};

use log::{info, warn};
use serde::{Deserialize, Serialize};
use smol::lock::Mutex;

use crate::error::{Result, TgpiError};

/// One chat's durable state, keyed by [`crate::bot::state::ChatKey`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatState {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message_id: Option<i64>,
    /// Title of the forum topic as the bot last saw it: Telegram cannot read it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_name: Option<String>,
}

/// The whole state file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreFile {
    #[serde(default, rename = "chat")]
    pub chats: Vec<ChatState>,
}

/// Durable state of every chat, loaded once and written back on each change.
#[derive(Debug)]
pub struct ChatStore {
    path: PathBuf,
    inner: Mutex<StoreFile>,
    // Lock order: save_lock, then inner. Keep save_lock through the file write.
    save_lock: Mutex<()>,
}

impl ChatStore {
    /// Default location: `<data dir>/tgpi/state.toml`.
    pub fn default_path() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("tgpi")
            .join("state.toml")
    }

    /// Load the store at `path`. A missing file is an empty store; a broken one is
    /// logged and replaced on the next write.
    pub fn load(path: PathBuf) -> Self {
        let inner = match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<StoreFile>(&text) {
                Ok(file) => file,
                Err(e) => {
                    warn!(
                        "ignoring unreadable state file, starting empty: path={} error={}",
                        path.display(),
                        e
                    );
                    StoreFile::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StoreFile::default(),
            Err(e) => {
                warn!(
                    "cannot read state file, starting empty: path={} error={}",
                    path.display(),
                    e
                );
                StoreFile::default()
            }
        };
        info!(
            "chat store loaded: path={} chats={}",
            path.display(),
            inner.chats.len()
        );
        Self {
            path,
            inner: Mutex::new(inner),
            save_lock: Mutex::new(()),
        }
    }

    /// Path of the file this store writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// State of one chat, if it has any.
    pub async fn get(&self, key: &str) -> Option<ChatState> {
        let inner = self.inner.lock().await;
        inner.chats.iter().find(|chat| chat.key == key).cloned()
    }

    /// Whether another topic already owns this session path.
    pub async fn session_path_conflict(&self, path: &Path, key: &str) -> bool {
        let inner = self.inner.lock().await;
        inner.chats.iter().any(|chat| {
            chat.key != key && chat.session_path.as_deref() == Some(path)
        })
    }

    /// The chat whose status message is `message_id`, if any.
    pub async fn status_owner(&self, message_id: i64) -> Option<ChatState> {
        let inner = self.inner.lock().await;
        inner
            .chats
            .iter()
            .find(|chat| chat.status_message_id == Some(message_id))
            .cloned()
    }

    /// Apply `change` to one chat's state and save. Returns the updated state.
    pub async fn update(
        &self,
        key: &str,
        change: impl FnOnce(&mut ChatState),
    ) -> Result<ChatState> {
        let _save_guard = self.save_lock.lock().await;
        let mut inner = self.inner.lock().await;
        let index = match inner.chats.iter().position(|chat| chat.key == key) {
            Some(index) => index,
            None => {
                inner.chats.push(ChatState {
                    key: key.to_string(),
                    ..ChatState::default()
                });
                inner.chats.len() - 1
            }
        };
        change(&mut inner.chats[index]);
        let updated = inner.chats[index].clone();
        let snapshot = inner.clone();
        drop(inner);
        save(&self.path, &snapshot).await?;
        Ok(updated)
    }

    /// Forget one chat: `/new` on a fresh workspace, or a deleted session.
    pub async fn remove(&self, key: &str) {
        let _save_guard = self.save_lock.lock().await;
        let mut inner = self.inner.lock().await;
        inner.chats.retain(|chat| chat.key != key);
        let snapshot = inner.clone();
        drop(inner);
        if let Err(e) = save(&self.path, &snapshot).await {
            warn!("cannot remove chat state: key={} error={}", key, e);
        }
    }
}

fn store_error(action: &str, path: &Path, error: impl std::fmt::Display) -> TgpiError {
    TgpiError::Store(format!(
        "{action}: path={} error={error}",
        path.display()
    ))
}

/// Write the state file atomically: temp file in the same directory, then rename.
async fn save(path: &Path, file: &StoreFile) -> Result<()> {
    let text = toml::to_string_pretty(file)
        .map_err(|e| store_error("cannot serialize chat state", path, e))?;
    if let Some(parent) = path.parent() {
        smol::fs::create_dir_all(parent)
            .await
            .map_err(|e| store_error("cannot create state directory", parent, e))?;
    }
    let temp = path.with_extension("toml.tmp");
    smol::fs::write(&temp, &text)
        .await
        .map_err(|e| store_error("cannot write state file", &temp, e))?;
    smol::fs::rename(&temp, path)
        .await
        .map_err(|e| store_error("cannot replace state file", path, e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in_dir(dir: &tempfile::TempDir) -> ChatStore {
        ChatStore::load(dir.path().join("state.toml"))
    }

    #[test]
    fn test_round_trip() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        smol::block_on(async {
            let store = store_in_dir(&dir);
            assert!(store.get("101").await.is_none());
            store
                .update("101::5", |chat| {
                    chat.session_path = Some(PathBuf::from("/tmp/s.jsonl"));
                    chat.status_message_id = Some(42);
                    chat.topic_name = Some("Fix the status line".to_string());
                })
                .await
                .expect("save chat state");
            let reloaded = ChatStore::load(dir.path().join("state.toml"));
            let chat = reloaded.get("101::5").await.expect("stored chat");
            assert_eq!(chat.session_path, Some(PathBuf::from("/tmp/s.jsonl")));
            assert_eq!(chat.status_message_id, Some(42));
            assert_eq!(chat.topic_name.as_deref(), Some("Fix the status line"));
            assert_eq!(reloaded.status_owner(42).await.map(|chat| chat.key), Some("101::5".to_string()));
        });
    }

    #[test]
    fn test_update_keeps_other_fields() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        smol::block_on(async {
            let store = store_in_dir(&dir);
            store
                .update("c", |chat| chat.status_message_id = Some(7))
                .await
                .expect("save status message ID");
            store
                .update("c", |chat| chat.session_path = Some(PathBuf::from("/s")))
                .await
                .expect("save session path");
            let chat = store.get("c").await.expect("chat");
            assert_eq!(chat.status_message_id, Some(7));
            assert_eq!(chat.session_path, Some(PathBuf::from("/s")));
        });
    }

    #[test]
    fn test_concurrent_updates_keep_every_chat() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        smol::block_on(async {
            let store = std::sync::Arc::new(store_in_dir(&dir));
            let mut tasks = Vec::new();
            for index in 0..32_i64 {
                let store = store.clone();
                tasks.push(smol::spawn(async move {
                    let key = format!("chat-{index}");
                    store
                        .update(&key, |chat| {
                            chat.status_message_id = Some(index);
                        })
                        .await
                }));
            }
            for task in tasks {
                task.await.expect("concurrent chat update");
            }

            let reloaded = ChatStore::load(dir.path().join("state.toml"));
            for index in 0..32_i64 {
                let key = format!("chat-{index}");
                let chat = reloaded
                    .get(&key)
                    .await
                    .unwrap_or_else(|| panic!("missing {key}"));
                assert_eq!(chat.status_message_id, Some(index));
            }
        });
    }

    #[test]
    fn test_update_reports_save_failure() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let parent = dir.path().join("not-a-directory");
        std::fs::write(&parent, "file").expect("write blocking file");
        let store = ChatStore::load(parent.join("state.toml"));

        let result = smol::block_on(store.update("c", |chat| {
            chat.session_path = Some(PathBuf::from("/s"));
        }));

        assert!(result.is_err());
    }

    #[test]
    fn test_corrupt_file_starts_empty() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("state.toml"), "not toml [[[").expect("write");
        let store = ChatStore::load(dir.path().join("state.toml"));
        assert!(smol::block_on(store.get("x")).is_none());
    }

    #[test]
    fn test_remove_drops_chat() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        smol::block_on(async {
            let store = store_in_dir(&dir);
            store
                .update("c", |chat| chat.status_message_id = Some(1))
                .await
                .expect("save chat state");
            store.remove("c").await;
            assert!(store.get("c").await.is_none());
            assert!(
                ChatStore::load(dir.path().join("state.toml"))
                    .get("c")
                    .await
                    .is_none()
            );
        });
    }

    #[test]
    fn test_file_is_human_readable_toml() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        smol::block_on(async {
            let store = store_in_dir(&dir);
            store
                .update("101::5", |chat| chat.status_message_id = Some(42))
                .await
                .expect("save chat state");
        });
        let text = std::fs::read_to_string(dir.path().join("state.toml")).expect("read");
        assert!(text.contains("[[chat]]"), "footer table: {text}");
        assert!(
            text.contains("key = \"101::5\""),
            "quoted key with a colon: {text}"
        );
        assert!(
            text.contains("status_message_id = 42"),
            "message id: {text}"
        );
    }
}
