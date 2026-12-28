use stacked_errors::StackableErr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use log::warn;
use serde_json::{Map, Value};
use smol::io::AsyncWriteExt;

use crate::error::{Result, fail};

const LOCK_STALE: Duration = Duration::from_secs(10);
const LOCK_RETRIES: usize = 10;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(20);

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        return home_dir();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(value)
}

fn agent_dir() -> PathBuf {
    match std::env::var("PI_CODING_AGENT_DIR") {
        Ok(dir) if !dir.is_empty() => expand_tilde(&dir),
        _ => home_dir().join(".pi").join("agent"),
    }
}

fn settings_path() -> PathBuf {
    agent_dir().join("settings.json")
}

pub(crate) fn parse_model_id(value: &str) -> Result<(String, String)> {
    let Some((provider, model)) = value.split_once('/') else {
        return Err(fail("Model ID must be provider/model".to_string()));
    };
    if provider.is_empty() || model.is_empty() {
        return Err(fail("Model ID must be provider/model".to_string()));
    }
    Ok((provider.to_string(), model.to_string()))
}

fn lock_dir(file: &Path) -> PathBuf {
    let mut name = file
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    file.with_file_name(name)
}

struct SettingsLock {
    dir: PathBuf,
}

impl SettingsLock {
    async fn acquire(file: &Path) -> Result<Self> {
        let dir = lock_dir(file);
        if let Some(parent) = dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            smol::fs::create_dir_all(parent).await.stack()?;
        }
        for round in 0..LOCK_RETRIES {
            match smol::fs::create_dir(&dir).await {
                Ok(()) => return Ok(Self { dir }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale(&dir).await {
                        match smol::fs::remove_dir(&dir).await {
                            Ok(()) => continue,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error).stack(),
                        }
                    }
                }
                Err(error) => return Err(error).stack(),
            }
            if round + 1 < LOCK_RETRIES {
                smol::Timer::after(LOCK_RETRY_DELAY).await;
            }
        }
        Err(fail(format!("Settings are locked: {}", file.display())))
    }
}

impl Drop for SettingsLock {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir(&self.dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "cannot release settings lock: path={} error={error}",
                self.dir.display()
            );
        }
    }
}

async fn is_stale(dir: &Path) -> bool {
    match smol::fs::metadata(dir).await {
        Ok(metadata) => match metadata.modified() {
            Ok(modified) => SystemTime::now()
                .duration_since(modified)
                .is_ok_and(|age| age > LOCK_STALE),
            Err(_) => false,
        },
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

async fn read_settings_map(path: &Path) -> Result<Map<String, Value>> {
    let text = match smol::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Map::new());
        }
        Err(error) => return Err(error).stack(),
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(&text).stack()?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| fail("Settings root must be a JSON object"))
}

fn optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
        Some(_) => Err(fail(format!("Invalid settings field: {key}"))),
    }
}

pub(crate) async fn read_default_from(path: &Path) -> Result<Option<(String, String)>> {
    let map = read_settings_map(path).await?;
    let provider = optional_string(&map, "defaultProvider")?;
    let model = optional_string(&map, "defaultModel")?;
    match (provider, model) {
        (Some(provider), Some(model)) => Ok(Some((provider, model))),
        (None, None) => Ok(None),
        _ => Err(fail("Incomplete global default model")),
    }
}

pub(crate) async fn read_default() -> Result<Option<(String, String)>> {
    read_default_from(&settings_path()).await
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `text` to a temporary file in the same directory, then rename it over `path`.
///
/// A failed write never truncates the destination: the old file stays intact and the
/// temporary file is removed.
async fn write_atomic(path: &Path, text: &str) -> Result<()> {
    write_atomic_with(path, text, |_| Ok(())).await
}

async fn write_atomic_with<F>(path: &Path, text: &str, before_rename: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_string());
    let tmp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let existing = match smol::fs::metadata(path).await {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).stack(),
    };
    let mut options = smol::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use smol::fs::unix::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).await.stack()?;
    let written = async {
        file.write_all(text.as_bytes()).await?;
        file.flush().await
    }
    .await;
    drop(file);
    if let Err(error) = written {
        remove_temp_file(&tmp).await;
        return Err(error).stack();
    }
    if let Some(metadata) = existing
        && let Err(error) = smol::fs::set_permissions(&tmp, metadata.permissions()).await
    {
        remove_temp_file(&tmp).await;
        return Err(error).stack();
    }
    if let Err(error) = before_rename(&tmp) {
        remove_temp_file(&tmp).await;
        return Err(error);
    }
    if let Err(error) = smol::fs::rename(&tmp, path).await {
        remove_temp_file(&tmp).await;
        return Err(error).stack();
    }
    Ok(())
}

async fn remove_temp_file(path: &Path) {
    if let Err(error) = smol::fs::remove_file(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "cannot remove settings temp file: path={} error={error}",
            path.display()
        );
    }
}

pub(crate) async fn write_default_to(
    path: &Path,
    provider: &str,
    model: &str,
) -> Result<()> {
    if provider.is_empty() || model.is_empty() {
        return Err(fail("Model ID must be provider/model".to_string()));
    }
    let _lock = SettingsLock::acquire(path).await?;
    let mut map = read_settings_map(path).await?;
    map.insert(
        "defaultProvider".to_string(),
        Value::String(provider.to_string()),
    );
    map.insert("defaultModel".to_string(), Value::String(model.to_string()));
    let text = serde_json::to_string_pretty(&Value::Object(map)).stack()?;
    write_atomic(path, &text).await?;

    let saved = read_default_from(path).await?;
    if saved.as_ref() != Some(&(provider.to_string(), model.to_string())) {
        return Err(fail("Global default model readback did not match"));
    }
    Ok(())
}

pub(crate) async fn write_default(provider: &str, model: &str) -> Result<()> {
    write_default_to(&settings_path(), provider, model).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_id_requires_provider_and_model() {
        assert_eq!(
            parse_model_id("provider/model/with/slashes").expect("valid model"),
            (
                "provider".to_string(),
                "model/with/slashes".to_string()
            )
        );
        assert!(parse_model_id("model-only").is_err());
        assert!(parse_model_id("/model").is_err());
        assert!(parse_model_id("provider/").is_err());
    }

    #[test]
    fn write_default_preserves_other_settings_and_verifies_readback() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");
            std::fs::write(
                &path,
                r#"{"theme":"dark","defaultProvider":"old","defaultModel":"old","nested":{"x":1}}"#,
            )
            .expect("seed settings");

            write_default_to(&path, "provider", "new-model")
                .await
                .expect("write global default");

            let raw: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&path).expect("read settings"),
            )
            .expect("parse settings");
            assert_eq!(raw["theme"], "dark");
            assert_eq!(raw["nested"]["x"], 1);
            assert_eq!(raw["defaultProvider"], "provider");
            assert_eq!(raw["defaultModel"], "new-model");
            assert_eq!(
                read_default_from(&path).await.expect("read default"),
                Some(("provider".to_string(), "new-model".to_string()))
            );
            assert!(!lock_dir(&path).exists());
            let leftovers: Vec<_> = std::fs::read_dir(dir.path())
                .expect("list dir")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "no temporary file may remain: {leftovers:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn write_default_replaces_the_settings_file_instead_of_truncating_it() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let target = dir.path().join("target.json");
            let path = dir.path().join("settings.json");
            let original = r#"{"theme":"dark"}"#;
            std::fs::write(&target, original).expect("seed target");
            std::os::unix::fs::symlink(&target, &path).expect("symlink settings");

            write_default_to(&path, "provider", "new-model")
                .await
                .expect("write global default");

            assert_eq!(
                std::fs::read_to_string(&target).expect("read target"),
                original,
                "the old destination must not be truncated in place"
            );
            assert!(
                !std::fs::symlink_metadata(&path)
                    .expect("stat settings")
                    .file_type()
                    .is_symlink(),
                "the destination is replaced by a fresh file"
            );
            assert_eq!(
                read_default_from(&path).await.expect("read default"),
                Some(("provider".to_string(), "new-model".to_string()))
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn write_default_preserves_existing_settings_permissions() {
        use std::os::unix::fs::PermissionsExt;
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");
            std::fs::write(&path, r#"{"theme":"dark"}"#).expect("seed settings");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
                .expect("restrict settings");

            write_default_to(&path, "provider", "new-model")
                .await
                .expect("write global default");

            let mode = std::fs::metadata(&path)
                .expect("stat settings")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o640, "existing permissions must be preserved");
        });
    }

    #[cfg(unix)]
    #[test]
    fn write_default_creates_a_new_settings_file_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");

            write_default_to(&path, "provider", "model")
                .await
                .expect("create global default");

            let mode = std::fs::metadata(&path)
                .expect("stat settings")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "new settings must be private");
        });
    }

    #[test]
    fn failed_write_keeps_existing_settings_intact() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");
            let original = r#"{"theme":"dark"}"#;
            std::fs::write(&path, original).expect("seed settings");

            let result = write_atomic_with(&path, "{\"theme\":\"broken", |tmp| {
                assert!(tmp.exists(), "the temporary file must exist before the failure");
                Err(fail("injected failure before rename".to_string()))
            })
            .await;

            assert!(result.is_err(), "the injected failure must fail the write");
            assert_eq!(
                std::fs::read_to_string(&path).expect("read settings"),
                original,
                "the existing settings file must stay intact"
            );
            let leftovers: Vec<_> = std::fs::read_dir(dir.path())
                .expect("list dir")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "no temporary file may remain: {leftovers:?}"
            );
        });
    }

    #[test]
    fn write_default_creates_a_missing_file() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("nested").join("settings.json");

            write_default_to(&path, "provider", "model")
                .await
                .expect("create global default");

            assert_eq!(
                read_default_from(&path).await.expect("read default"),
                Some(("provider".to_string(), "model".to_string()))
            );
        });
    }

    #[test]
    fn settings_lock_rejects_contention_and_recovers_after_release() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");
            let held = SettingsLock::acquire(&path)
                .await
                .expect("acquire first lock");

            let contention = SettingsLock::acquire(&path)
                .await
                .err()
                .expect("concurrent lock must fail");
            assert!(contention.to_string().contains("locked"));

            drop(held);
            let second = SettingsLock::acquire(&path)
                .await
                .expect("acquire after release");
            drop(second);
            assert!(!lock_dir(&path).exists());
        });
    }

    #[test]
    fn malformed_settings_are_not_overwritten() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");
            std::fs::write(&path, "{not-json").expect("seed malformed settings");

            assert!(write_default_to(&path, "provider", "model").await.is_err());
            assert_eq!(
                std::fs::read_to_string(&path).expect("read malformed settings"),
                "{not-json"
            );
        });
    }

    #[test]
    fn settings_lock_uses_pi_lock_directory_and_releases_it() {
        smol::block_on(async {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let path = dir.path().join("settings.json");
            let lock = SettingsLock::acquire(&path)
                .await
                .expect("acquire settings lock");
            assert_eq!(lock_dir(&path), dir.path().join("settings.json.lock"));
            assert!(lock_dir(&path).exists());
            drop(lock);
            assert!(!lock_dir(&path).exists());
        });
    }
}
