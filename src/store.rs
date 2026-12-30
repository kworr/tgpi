//! Durable tgpi state in one SQLite file (Turso).
//!
//! Two tables. `sessions` lists every session file tgpi knows, with the last time it
//! was used, so old ones can age out. `chats` binds a Telegram chat key to a session,
//! the pinned status message, and the topic name. A chat update touches its own rows
//! only.
//!
//! ```sql
//! sessions(path PRIMARY KEY, id, origin, created_at, last_used_at)
//! chats(key PRIMARY KEY, session_path, status_message_id, topic_name, updated_at)
//! ```
use stacked_errors::StackableErr;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{info, warn};
use smol::lock::Mutex;
use turso::{Builder, Connection, Database, Row, Value};

use crate::error::{Result, fail};

/// Schema, applied on every open.
const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS sessions (\
    path TEXT PRIMARY KEY,\
    id TEXT NOT NULL,\
    origin TEXT NOT NULL,\
    created_at INTEGER NOT NULL,\
    last_used_at INTEGER NOT NULL\
);\
CREATE TABLE IF NOT EXISTS chats (\
    key TEXT PRIMARY KEY,\
    session_path TEXT REFERENCES sessions(path),\
    status_message_id INTEGER,\
    topic_name TEXT,\
    updated_at INTEGER NOT NULL\
);\
CREATE INDEX IF NOT EXISTS chats_by_session ON chats(session_path);";

/// One chat's durable state, keyed by [`crate::bot::state::ChatKey`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatState {
    pub key: String,
    pub session_path: Option<PathBuf>,
    pub status_message_id: Option<i64>,
    /// Title of the forum topic as the bot last saw it: Telegram cannot read it back.
    pub topic_name: Option<String>,
}

/// Durable state of every chat and session.
///
/// One connection serializes every statement, which is what the previous file store
/// did with its save lock. The database itself is the source of truth.
pub struct ChatStore {
    path: PathBuf,
    sessions_root: PathBuf,
    /// Kept alive for the lifetime of the connection.
    _db: Database,
    conn: Mutex<Connection>,
    #[cfg(test)]
    fail_update: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_read: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for ChatStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatStore")
            .field("path", &self.path)
            .finish()
    }
}

impl ChatStore {
    /// Default location: `<data dir>/tgpi/state.db`.
    pub fn default_path() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("tgpi")
            .join("state.db")
    }

    /// Open the store at `path` and create the schema.
    ///
    /// A database that cannot be opened is fatal: the bot has nowhere else to keep
    /// its chat bindings. The caller retries startup on error.
    pub fn load(path: PathBuf) -> Self {
        let sessions_root = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("sessions");
        // A fresh installation has no data directory yet, and neither the database
        // engine nor anything earlier in startup creates it.
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            panic!(
                "cannot create the state directory {}: {e}",
                parent.display()
            );
        }
        let (db, conn) = smol::block_on(async {
            let text = path.to_string_lossy().to_string();
            let db = match Builder::new_local(&text).build().await {
                Ok(db) => db,
                Err(e) => panic!("cannot open the state database {}: {e}", path.display()),
            };
            let conn = match db.connect() {
                Ok(conn) => conn,
                Err(e) => panic!(
                    "cannot connect to the state database {}: {e}",
                    path.display()
                ),
            };
            if let Err(e) = conn.execute_batch(SCHEMA).await {
                panic!("cannot create the state schema in {}: {e}", path.display());
            }
            (db, conn)
        });
        let store = Self {
            path,
            sessions_root,
            _db: db,
            conn: Mutex::new(conn),
            #[cfg(test)]
            fail_update: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_read: std::sync::atomic::AtomicBool::new(false),
        };
        store.import_sessions();
        let sessions = store.session_count();
        info!(
            "chat store ready: path={} sessions={sessions}",
            store.path.display()
        );
        store
    }

    /// Path of the database this store writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// State of one chat, if it has any.
    pub async fn get(&self, key: &str) -> Result<Option<ChatState>> {
        #[cfg(test)]
        if self.fail_read.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(fail("injected chat state read failure"));
        }
        let conn = self.conn.lock().await;
        chat_by_key(&conn, key).await
    }

    /// Whether another chat already owns this session path.
    pub async fn session_path_conflict(&self, path: &Path, key: &str) -> Result<bool> {
        #[cfg(test)]
        if self.fail_read.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(fail("injected chat state read failure"));
        }
        let conn = self.conn.lock().await;
        let text = path.to_string_lossy().to_string();
        let count = scalar(
            &conn,
            "SELECT count(*) FROM chats WHERE session_path = ?1 AND key <> ?2",
            (text, key),
        )
        .await?;
        Ok(count.is_some_and(|count| count > 0))
    }

    /// The chat whose status message is `message_id`, if any.
    pub async fn status_owner(&self, message_id: i64) -> Option<ChatState> {
        let conn = self.conn.lock().await;
        let key = match text_scalar(
            &conn,
            "SELECT key FROM chats WHERE status_message_id = ?1 LIMIT 1",
            (message_id,),
        )
        .await
        {
            Ok(key) => key,
            Err(error) => {
                warn!("cannot find status message owner: message_id={message_id} error={error}");
                return None;
            }
        };
        let key = key?;
        match chat_by_key(&conn, &key).await {
            Ok(chat) => chat,
            Err(error) => {
                warn!("cannot read status owner chat: key={key} error={error}");
                None
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_updates(&self, enabled: bool) {
        self.fail_update
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn fail_reads(&self, enabled: bool) {
        self.fail_read
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Apply `change` to one chat's state and save it. Returns the updated state.
    pub async fn update(
        &self,
        key: &str,
        change: impl FnOnce(&mut ChatState),
    ) -> Result<ChatState> {
        #[cfg(test)]
        if self.fail_update.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(fail("injected chat state save failure"));
        }
        let conn = self.conn.lock().await;
        let mut state = chat_by_key(&conn, key).await?.unwrap_or_else(|| ChatState {
            key: key.to_string(),
            ..ChatState::default()
        });
        change(&mut state);
        state.key = key.to_string();
        let now = now_secs();
        if let Some(path) = state.session_path.clone() {
            record_session(&conn, &path, now).await?;
        }
        save_chat(&conn, &state, now).await?;
        Ok(state)
    }

    /// Forget one chat: `/new` on a fresh workspace, or a deleted session.
    pub async fn remove(&self, key: &str) {
        let conn = self.conn.lock().await;
        if let Err(e) = conn
            .execute("DELETE FROM chats WHERE key = ?1", (key,))
            .await
        {
            warn!("cannot remove chat state: key={} error={e}", key);
        }
    }

    /// Number of sessions tgpi knows. Blocking: only used at startup and in tests.
    pub fn session_count(&self) -> i64 {
        smol::block_on(async {
            let conn = self.conn.lock().await;
            match scalar(&conn, "SELECT count(*) FROM sessions", ()).await {
                Ok(Some(count)) => count,
                Ok(None) => 0,
                Err(error) => {
                    warn!("cannot count sessions: error={error}");
                    0
                }
            }
        })
    }

    /// Delete sessions not used for `days` days and no longer bound to a chat.
    ///
    /// The session file and its directory go with the row. The directory is removed
    /// only when the session file leaves it empty, so a bootstrapped session that lives
    /// next to other files never loses them. A file that cannot be removed keeps its
    /// row, so the next start retries. `keep` is the configured bootstrap session, which
    /// must survive so the registry can reserve it after startup.
    pub async fn prune_sessions(&self, days: u32, keep: Option<&Path>) -> usize {
        if days == 0 {
            return 0;
        }
        let cutoff = now_secs() - i64::from(days) * 86_400;
        let conn = self.conn.lock().await;
        let expired = match session_paths_before(&conn, cutoff).await {
            Ok(paths) => paths,
            Err(e) => {
                warn!("cannot list expired sessions: error={e}");
                return 0;
            }
        };
        let mut removed = 0;
        for path in expired {
            let session_path = Path::new(&path);
            if keep.is_some_and(|keep| same_file(session_path, keep)) {
                continue;
            }
            // Every prompt appends to the session file, so its modification time is the
            // real last use. A row stamped before the file was written (for example while
            // status updates were off) must not authorize deleting a live transcript.
            let stamp = match file_stamp(session_path) {
                Ok(stamp) => stamp,
                Err(error) => {
                    warn!("cannot read expired session timestamp: path={path} error={error}");
                    continue;
                }
            };
            if let Some(stamp) = stamp
                && stamp >= cutoff
            {
                if let Err(e) = record_session(&conn, session_path, stamp).await {
                    warn!("cannot refresh an active session: path={path} error={e}");
                }
                continue;
            }
            if let Err(e) = remove_session_files(session_path) {
                warn!("cannot delete an expired session: path={path} error={e}");
                continue;
            }
            match conn
                .execute("DELETE FROM sessions WHERE path = ?1", (path.as_str(),))
                .await
            {
                Ok(_) => removed += 1,
                Err(e) => warn!("cannot forget an expired session: path={path} error={e}"),
            }
        }
        if removed > 0 {
            info!("pruned {removed} sessions unused for {days} days");
        }
        removed
    }

    /// Record every session file already on disk, so old ones can age out.
    fn import_sessions(&self) {
        let entries = match std::fs::read_dir(&self.sessions_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                warn!(
                    "cannot scan sessions directory: path={} error={error}",
                    self.sessions_root.display()
                );
                return;
            }
        };
        let mut imported = 0;
        smol::block_on(async {
            let conn = self.conn.lock().await;
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        warn!(
                            "cannot read sessions directory entry: path={} error={error}",
                            self.sessions_root.display()
                        );
                        continue;
                    }
                };
                let path = entry.path().join("session.jsonl");
                if !path.is_file() {
                    continue;
                }
                let known = match scalar(
                    &conn,
                    "SELECT count(*) FROM sessions WHERE path = ?1",
                    (path.to_string_lossy().to_string(),),
                )
                .await
                {
                    Ok(Some(count)) => count,
                    Ok(None) => 0,
                    Err(error) => {
                        warn!(
                            "cannot check recorded session: path={} error={error}",
                            path.display()
                        );
                        continue;
                    }
                };
                if known > 0 {
                    continue;
                }
                let stamp = match file_stamp(&path) {
                    Ok(Some(stamp)) => stamp,
                    Ok(None) => now_secs(),
                    Err(error) => {
                        warn!(
                            "cannot read session timestamp: path={} error={error}",
                            path.display()
                        );
                        now_secs()
                    }
                };
                match insert_session(&conn, &path, stamp).await {
                    Ok(()) => imported += 1,
                    Err(e) => warn!(
                        "cannot record session file: path={} error={e}",
                        path.display()
                    ),
                }
            }
        });
        if imported > 0 {
            info!(
                "recorded {imported} session files from {}",
                self.sessions_root.display()
            );
        }
    }
}

/// Unix seconds, the unit of every timestamp in the database.
fn now_secs() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(error) => {
            warn!("system clock precedes Unix epoch: error={error}");
            0
        }
    }
}

fn file_stamp(path: &Path) -> Result<Option<i64>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).stack_err("cannot read session metadata"),
    };
    let modified = metadata
        .modified()
        .stack_err("cannot read session modification time")?;
    let stamp = modified
        .duration_since(UNIX_EPOCH)
        .stack_err("session modification time precedes Unix epoch")?;
    Ok(Some(stamp.as_secs() as i64))
}

/// Whether two paths point at the same existing file, falling back to lexical equality.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The session id of a session file, in either layout.
fn session_id(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    let id = if stem == "session" {
        path.parent()
            .and_then(|dir| dir.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        stem.rsplit_once('_')
            .map(|(_, id)| id.to_string())
            .unwrap_or(stem)
    };
    if id.is_empty() {
        path.to_string_lossy().to_string()
    } else {
        id
    }
}

/// Run a one-column, one-row query.
async fn scalar<P: turso::IntoParams>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Option<i64>> {
    let mut stmt = conn
        .prepare(sql)
        .await
        .stack_err("cannot prepare a state query")?;
    let mut rows = stmt
        .query(params)
        .await
        .stack_err("cannot run a state query")?;
    match rows.next().await.stack_err("cannot read a state row")? {
        Some(row) => Ok(int_at(&row, 0)?),
        None => Ok(None),
    }
}

fn int_at(row: &Row, index: usize) -> Result<Option<i64>> {
    match row
        .get_value(index)
        .stack_err("cannot read a state column")?
    {
        Value::Null => Ok(None),
        Value::Integer(value) => Ok(Some(value)),
        other => Err(fail(format!("unexpected state column type: {other:?}"))),
    }
}

fn text_at(row: &Row, index: usize) -> Result<Option<String>> {
    match row
        .get_value(index)
        .stack_err("cannot read a state column")?
    {
        Value::Null => Ok(None),
        Value::Text(value) => Ok(Some(value)),
        Value::Integer(value) => Ok(Some(value.to_string())),
        other => Err(fail(format!("unexpected state column type: {other:?}"))),
    }
}

async fn session_paths_before(conn: &Connection, cutoff: i64) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(
            "SELECT path FROM sessions WHERE last_used_at < ?1 \
             AND path NOT IN (SELECT session_path FROM chats WHERE session_path IS NOT NULL)",
        )
        .await
        .stack_err("cannot prepare the prune query")?;
    let mut rows = stmt
        .query((cutoff,))
        .await
        .stack_err("cannot run the prune query")?;
    let mut paths = Vec::new();
    while let Some(row) = rows.next().await.stack_err("cannot read a prune row")? {
        if let Some(path) = text_at(&row, 0)? {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Remove an expired session's file and, when it leaves the directory empty, the directory.
///
/// Only an empty directory is removed: a session that points into a directory holding
/// other files keeps that directory.
fn remove_session_files(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(stacked_errors::Error::from_err(e)),
    }
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    let empty = match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            warn!(
                "cannot inspect expired session directory: path={} error={error}",
                dir.display()
            );
            false
        }
    };
    if !empty {
        return Ok(());
    }
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(stacked_errors::Error::from_err(e)),
    }
}

async fn text_scalar<P: turso::IntoParams>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Option<String>> {
    let mut stmt = conn
        .prepare(sql)
        .await
        .stack_err("cannot prepare a state query")?;
    let mut rows = stmt
        .query(params)
        .await
        .stack_err("cannot run a state query")?;
    match rows.next().await.stack_err("cannot read a state row")? {
        Some(row) => text_at(&row, 0),
        None => Ok(None),
    }
}

async fn chat_by_key(conn: &Connection, key: &str) -> Result<Option<ChatState>> {
    let mut stmt = conn
        .prepare("SELECT session_path, status_message_id, topic_name FROM chats WHERE key = ?1")
        .await
        .stack_err("cannot prepare the chat query")?;
    let mut rows = stmt
        .query((key,))
        .await
        .stack_err("cannot run the chat query")?;
    let Some(row) = rows.next().await.stack_err("cannot read the chat row")? else {
        return Ok(None);
    };
    Ok(Some(ChatState {
        key: key.to_string(),
        session_path: text_at(&row, 0)?.map(PathBuf::from),
        status_message_id: int_at(&row, 1)?,
        topic_name: text_at(&row, 2)?,
    }))
}

async fn save_chat(conn: &Connection, state: &ChatState, now: i64) -> Result<()> {
    let path = state
        .session_path
        .as_ref()
        .map(|path| path.to_string_lossy().to_string());
    let updated = conn
        .execute(
            "UPDATE chats SET session_path = ?2, status_message_id = ?3, \
             topic_name = ?4, updated_at = ?5 WHERE key = ?1",
            (
                state.key.clone(),
                path.clone(),
                state.status_message_id,
                state.topic_name.clone(),
                now,
            ),
        )
        .await
        .stack_err("cannot update a chat row")?;
    if updated > 0 {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO chats (key, session_path, status_message_id, topic_name, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (
            state.key.clone(),
            path,
            state.status_message_id,
            state.topic_name.clone(),
            now,
        ),
    )
    .await
    .stack_err("cannot insert a chat row")?;
    Ok(())
}

/// Record a session file, or refresh its last-use stamp.
async fn record_session(conn: &Connection, path: &Path, now: i64) -> Result<()> {
    let text = path.to_string_lossy().to_string();
    let known = scalar(
        conn,
        "SELECT last_used_at FROM sessions WHERE path = ?1",
        (text.clone(),),
    )
    .await?;
    match known {
        Some(last_used) if last_used >= now => Ok(()),
        Some(_) => {
            conn.execute(
                "UPDATE sessions SET last_used_at = ?2 WHERE path = ?1",
                (text, now),
            )
            .await
            .stack_err("cannot touch a session row")?;
            Ok(())
        }
        None => insert_session(conn, path, now).await,
    }
}

async fn insert_session(conn: &Connection, path: &Path, stamp: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO sessions (path, id, origin, created_at, last_used_at) \
         VALUES (?1, ?2, ?3, ?4, ?4)",
        (
            path.to_string_lossy().to_string(),
            session_id(path),
            "tgpi",
            stamp,
        ),
    )
    .await
    .stack_err("cannot insert a session row")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in_dir(dir: &tempfile::TempDir) -> ChatStore {
        ChatStore::load(dir.path().join("state.db"))
    }

    #[test]
    fn chat_state_round_trips_through_the_database() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let store = store_in_dir(&dir);
            let session = dir
                .path()
                .join("sessions")
                .join("abc")
                .join("session.jsonl");
            store
                .update("10::20", |chat| {
                    chat.session_path = Some(session.clone());
                    chat.status_message_id = Some(42);
                    chat.topic_name = Some("Build".to_string());
                })
                .await
                .expect("save chat");

            let loaded = store
                .get("10::20")
                .await
                .expect("read chat")
                .expect("stored chat");
            assert_eq!(loaded.session_path, Some(session.clone()));
            assert_eq!(loaded.status_message_id, Some(42));
            assert_eq!(loaded.topic_name.as_deref(), Some("Build"));
            assert_eq!(
                store.status_owner(42).await.map(|chat| chat.key),
                Some("10::20".to_string())
            );
            assert!(
                store
                    .session_path_conflict(&session, "10::21")
                    .await
                    .expect("check conflict")
            );
            assert!(
                !store
                    .session_path_conflict(&session, "10::20")
                    .await
                    .expect("check own path")
            );
            assert_eq!(store.session_count(), 1);
        });
    }

    #[test]
    fn chat_state_survives_a_reopen() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let session = dir
                .path()
                .join("sessions")
                .join("abc")
                .join("session.jsonl");
            {
                let store = store_in_dir(&dir);
                store
                    .update("10::20", |chat| {
                        chat.session_path = Some(session.clone());
                        chat.status_message_id = Some(7);
                    })
                    .await
                    .expect("save chat");
            }
            let reopened = store_in_dir(&dir);
            let loaded = reopened
                .get("10::20")
                .await
                .expect("read chat")
                .expect("stored chat");
            assert_eq!(loaded.session_path, Some(session));
            assert_eq!(loaded.status_message_id, Some(7));
        });
    }

    #[test]
    fn removal_forgets_only_that_chat() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let store = store_in_dir(&dir);
            store
                .update("a", |chat| {
                    chat.session_path = Some(PathBuf::from("/s/a.jsonl"))
                })
                .await
                .expect("save a");
            store
                .update("b", |chat| {
                    chat.session_path = Some(PathBuf::from("/s/b.jsonl"))
                })
                .await
                .expect("save b");
            store.remove("a").await;
            assert!(store.get("a").await.expect("read a").is_none());
            assert!(store.get("b").await.expect("read b").is_some());
        });
    }

    #[test]
    fn read_failures_are_returned_not_treated_as_missing() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let store = store_in_dir(&dir);
            store.fail_reads(true);
            let get_error = store.get("10::20").await.expect_err("get must fail");
            let conflict_error = store
                .session_path_conflict(Path::new("/s/a.jsonl"), "10::20")
                .await
                .expect_err("conflict query must fail");
            store.fail_reads(false);
            assert!(get_error.to_string().contains("injected"), "{get_error}");
            assert!(
                conflict_error.to_string().contains("injected"),
                "{conflict_error}"
            );
        });
    }

    #[test]
    fn load_creates_a_missing_state_directory() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("nested").join("data").join("state.db");
        assert!(!path.parent().expect("parent").exists());
        let store = ChatStore::load(path.clone());
        assert!(path.exists(), "the database file is created");
        assert_eq!(store.session_count(), 0);
    }

    #[test]
    fn prune_trusts_a_fresh_session_file_over_a_stale_row() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let session_dir = dir.path().join("sessions").join("used");
            std::fs::create_dir_all(&session_dir).expect("session dir");
            let file = session_dir.join("session.jsonl");
            std::fs::write(&file, "").expect("session file");
            let store = store_in_dir(&dir);
            let text = file.to_string_lossy().to_string();
            {
                let conn = smol::block_on(store.conn.lock());
                let long_ago = now_secs() - 400 * 86_400;
                smol::block_on(conn.execute(
                    "UPDATE sessions SET last_used_at = ?2 WHERE path = ?1",
                    (text.clone(), long_ago),
                ))
                .expect("backdate");
            }

            assert_eq!(
                store.prune_sessions(365, None).await,
                0,
                "a recently used file stays"
            );
            assert!(file.exists(), "the transcript must not be deleted");
            let stamp = {
                let conn = smol::block_on(store.conn.lock());
                smol::block_on(scalar(
                    &conn,
                    "SELECT last_used_at FROM sessions WHERE path = ?1",
                    (text,),
                ))
                .expect("read stamp")
            };
            assert!(
                stamp.is_some_and(|stamp| stamp > now_secs() - 86_400),
                "the row takes the file's stamp"
            );
        });
    }

    #[test]
    fn prune_keeps_the_configured_bootstrap_session() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let session_dir = dir.path().join("sessions").join("bootstrap");
            std::fs::create_dir_all(&session_dir).expect("session dir");
            let file = session_dir.join("session.jsonl");
            std::fs::write(&file, "").expect("session file");
            let long_ago = now_secs() - 400 * 86_400;
            let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(long_ago as u64);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .expect("open session file")
                .set_modified(stamp)
                .expect("backdate session file");
            let store = store_in_dir(&dir);

            assert_eq!(
                store.prune_sessions(365, Some(&file)).await,
                0,
                "the configured bootstrap session must survive"
            );
            assert!(file.exists(), "the restored session file must stay");
            assert_eq!(store.session_count(), 1, "its row must stay too");

            assert_eq!(store.prune_sessions(365, None).await, 1);
            assert!(!file.exists(), "without the exclusion it ages out");
        });
    }

    #[test]
    fn prune_skips_bound_and_recent_sessions() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let sessions = dir.path().join("sessions");
            let old = sessions.join("old");
            let bound = sessions.join("bound");
            let recent = sessions.join("recent");
            let shared = sessions.join("shared");
            let long_ago = now_secs() - 400 * 86_400;
            for path in [&old, &bound, &recent, &shared] {
                std::fs::create_dir_all(path).expect("session dir");
                let file = path.join("session.jsonl");
                std::fs::write(&file, "").expect("session file");
                if path != &recent {
                    // An old session is old on disk too, not only in its row.
                    let stamp =
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(long_ago as u64);
                    std::fs::File::options()
                        .write(true)
                        .open(&file)
                        .expect("open session file")
                        .set_modified(stamp)
                        .expect("backdate session file");
                }
            }
            // A session that shares its directory with anything else keeps the directory.
            let shared_extra = shared.join("notes.txt");
            std::fs::write(&shared_extra, "keep me").expect("extra file");
            let store = store_in_dir(&dir);
            store
                .update("10::20", |chat| {
                    chat.session_path = Some(bound.join("session.jsonl"));
                })
                .await
                .expect("bind a session");
            // Backdate the unbound ones far enough to expire, keep the bound one older still.
            {
                let conn = smol::block_on(store.conn.lock());
                for path in [&old, &bound, &shared] {
                    let text = path.join("session.jsonl").to_string_lossy().to_string();
                    smol::block_on(conn.execute(
                        "UPDATE sessions SET last_used_at = ?2 WHERE path = ?1",
                        (text, long_ago),
                    ))
                    .expect("backdate");
                }
            }

            let removed = store.prune_sessions(365, None).await;
            assert_eq!(removed, 2, "only the unbound old sessions go");
            assert_eq!(
                store.session_count(),
                2,
                "the bound and recent sessions stay"
            );
            assert!(!old.join("session.jsonl").exists());
            assert!(!old.exists(), "the emptied session directory goes too");
            assert!(!shared.join("session.jsonl").exists());
            assert!(shared_extra.exists(), "an unrelated file survives");
            assert!(
                bound.join("session.jsonl").exists(),
                "a bound session stays"
            );
            assert!(
                recent.join("session.jsonl").exists(),
                "a recent session stays"
            );
        });
    }
}
