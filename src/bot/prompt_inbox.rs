use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_compat::Compat;
use log::{error, info};
use smol::Timer;

use crate::bot::actor::recovery;
use crate::bot::handler::HandlerState;
use crate::bot::state;
use crate::config::TgpiConfig;
use crate::error::TgpiError;
use crate::pi::session::SessionContext;

type Failures = HashMap<PathBuf, SystemTime>;

/// Start polling the prompt inbox directory for .txt files.
pub fn start_prompt_inbox_polling(
    config: Arc<TgpiConfig>,
    state: HandlerState,
) -> Option<smol::Task<()>> {
    let inbox_dir = config.prompt_inbox_dir.clone()?;
    let interval_ms = config.prompt_inbox_interval_ms;

    if interval_ms == 0 {
        return None;
    }

    info!(
        "starting prompt inbox polling: dir={} interval_ms={}",
        inbox_dir.display(),
        interval_ms
    );

    let handle = smol::spawn(Compat::new(async move {
        let mut failed = Failures::new();
        loop {
            Timer::after(Duration::from_millis(interval_ms)).await;
            if let Err(e) = poll_inbox_once(&inbox_dir, &state, &mut failed).await {
                error!("prompt inbox: poll failed: error={}", e);
            }
        }
    }));

    Some(handle)
}

async fn poll_inbox_once(
    inbox_dir: &Path,
    state: &HandlerState,
    failed: &mut Failures,
) -> crate::error::Result<bool> {
    if smol::fs::metadata(inbox_dir).await.is_err() {
        return Ok(false);
    }

    let mut entries = Vec::new();
    let mut dir = smol::fs::read_dir(inbox_dir).await?;

    while let Some(entry) = smol::stream::StreamExt::next(&mut dir).await {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("txt")
            && let Ok(meta) = entry.metadata().await
            && meta.len() > 0
        {
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            if failure_is_current(failed, &path, modified) {
                continue;
            }
            failed.remove(&path);
            entries.push((path, modified));
        }
    }

    if entries.is_empty() {
        return Ok(false);
    }

    entries.sort_by_key(|(_, mtime)| *mtime);
    let (path, modified) = &entries[0];
    let content = smol::fs::read_to_string(path).await?;
    let content = content.trim().to_string();

    if content.is_empty() {
        smol::fs::remove_file(path).await?;
        failed.remove(path);
        return Ok(false);
    }

    let default_key = "inbox".to_string();
    if state.chat_state.is_busy(&default_key).await {
        return Ok(false);
    }

    info!("processing inbox prompt: file={}", path.display());
    state
        .chat_state
        .begin_processing(&default_key, &content)
        .await;

    let ctx = state::chat_key_to_context(&default_key);
    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(session) => session,
        Err(error) => {
            state.chat_state.end_processing(&default_key).await;
            handle_failure(state, &ctx, error, path, *modified, failed).await;
            return Ok(false);
        }
    };

    match session.prompt(&content).await {
        Ok(_) => {
            info!("inbox prompt completed: file={}", path.display());
            state.chat_state.end_processing(&default_key).await;
            if let Err(error) = smol::fs::remove_file(path).await {
                error!(
                    "inbox prompt completed but cleanup failed: file={} error={error}; file preserved",
                    path.display()
                );
                failed.insert(path.clone(), *modified);
                return Ok(false);
            }
            failed.remove(path);
            Ok(true)
        }
        Err(error) => {
            state.chat_state.end_processing(&default_key).await;
            handle_failure(state, &ctx, error, path, *modified, failed).await;
            Ok(false)
        }
    }
}

async fn handle_failure(
    state: &HandlerState,
    ctx: &SessionContext,
    error: TgpiError,
    path: &Path,
    modified: SystemTime,
    failed: &mut Failures,
) {
    error!(
        "inbox update failed: file={} error={error}; file preserved",
        path.display()
    );
    if matches!(&error, TgpiError::PiProcess(_)) {
        match recovery::restart(state, ctx).await {
            Ok(()) => error!(
                "inbox RPC restarted; current prompt was not replayed; file preserved: file={}",
                path.display()
            ),
            Err(failure) => error!(
                "inbox RPC restart exhausted: file={} error={failure}; file preserved",
                path.display()
            ),
        }
    }
    failed.insert(path.to_path_buf(), modified);
}

fn failure_is_current(failed: &Failures, path: &Path, modified: SystemTime) -> bool {
    failed.get(path) == Some(&modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_file_is_skipped_until_its_mtime_changes() {
        let path = PathBuf::from("prompt.txt");
        let modified = std::time::UNIX_EPOCH;
        let mut failed = HashMap::new();
        failed.insert(path.clone(), modified);

        assert!(failure_is_current(&failed, &path, modified));
        assert!(!failure_is_current(
            &failed,
            &path,
            modified + Duration::from_secs(1),
        ));
    }
}
