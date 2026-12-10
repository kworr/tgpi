use std::path::PathBuf;
use std::sync::Arc;

use async_compat::Compat;
use log::{error, info};
use smol::Timer;
use std::time::Duration;

use crate::bot::handler::HandlerState;
use crate::bot::state;
use crate::config::TelePiConfig;

/// Start polling the prompt inbox directory for .txt files.
pub fn start_prompt_inbox_polling(
    config: Arc<TelePiConfig>,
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

    // The inbox poller calls back into handlers that use reqwest (tgbot), so it
    // needs the Tokio reactor that Compat provides.
    let handle = smol::spawn(Compat::new(async move {
        loop {
            Timer::after(Duration::from_millis(interval_ms)).await;
            if let Err(e) = poll_inbox_once(&inbox_dir, &state).await {
                error!("prompt inbox: poll failed: error={}", e);
            }
        }
    }));

    Some(handle)
}

async fn poll_inbox_once(inbox_dir: &PathBuf, state: &HandlerState) -> crate::error::Result<bool> {
    if smol::fs::metadata(inbox_dir).await.is_err() {
        return Ok(false);
    }

    let mut entries = Vec::new();
    let mut dir = smol::fs::read_dir(inbox_dir).await?;

    while let Some(entry) = smol::stream::StreamExt::next(&mut dir).await {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("txt") {
            if let Ok(meta) = entry.metadata().await {
                if meta.len() > 0 {
                    entries.push((path, meta.modified().unwrap_or(std::time::UNIX_EPOCH)));
                }
            }
        }
    }

    if entries.is_empty() {
        return Ok(false);
    }

    entries.sort_by_key(|(_, mtime)| *mtime);
    let (path, _) = &entries[0];

    let content = smol::fs::read_to_string(path).await?;
    let content = content.trim().to_string();

    if content.is_empty() {
        smol::fs::remove_file(path).await?;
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
        Ok(s) => s,
        Err(e) => {
            error!("failed to get session for inbox: error={}", e);
            state.chat_state.end_processing(&default_key).await;
            smol::fs::remove_file(path).await?;
            return Ok(false);
        }
    };

    match session.prompt(&content).await {
        Ok(_) => info!("inbox prompt completed"),
        Err(e) => error!("inbox prompt failed: error={}", e),
    }

    state.chat_state.end_processing(&default_key).await;
    smol::fs::remove_file(path).await?;

    Ok(true)
}
