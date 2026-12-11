use std::collections::HashMap;
use std::sync::Arc;

use async_compat::Compat;
use log::{error, info, warn};
use smol::channel as mpsc;

use tgbot::api::Client;
use tgbot::types::{GetFile, Message};

use crate::bot::state::{self, BotChatState, ChatKey};
use crate::bot::status;
use crate::bot::tg;
use crate::bot::transport;
use crate::config::TelePiConfig;
use crate::error::to_friendly_error;
use crate::format::{escape_html, markdown_to_telegram_html};
use crate::pi::registry::SessionRegistry;
use crate::pi::session::PiEvent;
use crate::store::ChatStore;

/// Shared state passed to all handlers.
#[derive(Clone)]
pub struct HandlerState {
    pub config: Arc<TelePiConfig>,
    pub sessions: SessionRegistry,
    pub chat_state: BotChatState,
    /// Shared HTTP client with timeouts and proxy configured.
    pub http: reqwest::Client,
    /// Model lists cached per chat for callback handling.
    pub model_lists:
        Arc<smol::lock::Mutex<HashMap<ChatKey, Vec<crate::pi::cli_session::ModelInfo>>>>,
    /// Durable chat state: session path and status message id per chat.
    pub store: Arc<ChatStore>,
}

impl HandlerState {
    pub async fn set_model_list(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        models: Vec<crate::pi::cli_session::ModelInfo>,
    ) {
        let key = state::chat_key(chat_id, thread_id);
        let mut lists = self.model_lists.lock().await;
        lists.insert(key, models);
    }

    pub async fn get_model_list(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
    ) -> Option<Vec<crate::pi::cli_session::ModelInfo>> {
        let key = state::chat_key(chat_id, thread_id);
        let lists = self.model_lists.lock().await;
        lists.get(&key).cloned()
    }
}

/// Teloxide endpoint: handle plain text messages (not commands).
pub async fn text_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let Some(text) = tg::text(msg) else {
        return Ok(());
    };
    let Some(user_id) = tg::user_id(msg) else {
        return Ok(());
    };

    if !state.config.is_allowed_user(user_id as u64) {
        warn!("rejected unauthorized user: user_id={}", user_id);
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "⛔ You are not authorized to use this bot.",
        )
        .await?;
        return Ok(());
    }

    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    if state.chat_state.is_busy(&key).await {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "⏳ Still processing the previous prompt. Use /abort to cancel.",
        )
        .await?;
        return Ok(());
    }

    let prompt_text = text.to_string();
    info!(
        "received text prompt: chat_key={} prompt_len={}",
        key,
        prompt_text.len()
    );

    state.chat_state.begin_processing(&key, &prompt_text).await;
    transport::send_typing(bot, tg::chat_id(msg), tg::thread_id(msg))
        .await
        .ok();

    let result = process_prompt(bot, msg, state, &key, &prompt_text).await;
    state.chat_state.end_processing(&key).await;

    if let Err(e) = result {
        error!("failed to process prompt: error={}", e);
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            format!("❌ {}", to_friendly_error(&e)),
        )
        .await
        .ok();
    }

    Ok(())
}

/// Download a URL with retry and exponential backoff.
async fn download_with_retry(client: &reqwest::Client, url: &str) -> crate::error::Result<Vec<u8>> {
    const MAX_RETRIES: u32 = 3;
    const BASE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

    let mut last_err = None;
    for attempt in 0..MAX_RETRIES {
        match client.get(url).send().await {
            Ok(resp) => match resp.bytes().await {
                Ok(b) => return Ok(b.to_vec()),
                Err(e) => {
                    last_err = Some(e.into());
                }
            },
            Err(e) => {
                last_err = Some(e.into());
            }
        }

        if attempt < MAX_RETRIES - 1 {
            let delay = BASE_DELAY * (attempt + 1);
            warn!(
                "download failed, retrying...: attempt={} delay={:?}",
                attempt + 1,
                delay
            );
            smol::Timer::after(delay).await;
        }
    }

    Err(last_err.unwrap())
}

/// Teloxide endpoint: handle voice/audio messages.
pub async fn voice_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let Some(user_id) = tg::user_id(msg) else {
        return Ok(());
    };
    if !state.config.is_allowed_user(user_id as u64) {
        return Ok(());
    }

    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    if state.chat_state.is_busy(&key).await {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "⏳ Still processing. Use /abort to cancel.",
        )
        .await?;
        return Ok(());
    }

    state.chat_state.begin_transcribing(&key).await;

    let status_msg = transport::send_in(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg),
        "🎙️ Downloading voice message...",
    )
    .await?;

    // Download the voice/audio file
    let file_id = if let Some(id) = tg::voice_file_id(msg) {
        id.to_string()
    } else {
        state.chat_state.end_transcribing(&key).await;
        transport::edit_text(
            bot,
            tg::chat_id(msg),
            status_msg.id,
            "❌ No voice data found.",
        )
        .await
        .ok();
        return Ok(());
    };

    // Download from Telegram
    let temp_dir = std::env::temp_dir().join("telepi");
    smol::fs::create_dir_all(&temp_dir).await.ok();
    let ogg_path = temp_dir.join(format!("voice_{}.ogg", msg.id));
    let tg_file = bot.execute(GetFile::new(file_id.as_str())).await?;
    let Some(path) = tg_file.file_path else {
        return Ok(());
    };
    let url = format!(
        "https://api.telegram.org/file/bot{}/{}",
        state.config.telegram_bot_token, path
    );

    let resp = match download_with_retry(&state.http, &url).await {
        Ok(b) => b,
        Err(e) => {
            state.chat_state.end_transcribing(&key).await;
            transport::edit_text(
                bot,
                tg::chat_id(msg),
                status_msg.id,
                &format!("❌ Download failed: {e}"),
            )
            .await
            .ok();
            return Ok(());
        }
    };
    if let Err(e) = smol::fs::write(&ogg_path, &resp).await {
        state.chat_state.end_transcribing(&key).await;
        transport::edit_text(
            bot,
            tg::chat_id(msg),
            status_msg.id,
            &format!("❌ File write failed: {e}"),
        )
        .await
        .ok();
        return Ok(());
    }

    info!("voice file downloaded: path={}", ogg_path.display());

    // Transcribe
    transport::edit_text(bot, tg::chat_id(msg), status_msg.id, "🎙️ Transcribing...")
        .await
        .ok();

    match crate::voice::transcribe(&ogg_path).await {
        Ok(transcript) => {
            info!("transcription complete: len={}", transcript.text.len());
            let preview = if transcript.text.chars().count() > 100 {
                format!(
                    "{}...",
                    transcript.text.chars().take(100).collect::<String>()
                )
            } else {
                transcript.text.clone()
            };
            transport::edit_text(
                bot,
                tg::chat_id(msg),
                status_msg.id,
                &format!("🎙️ <b>Transcribed:</b>\n{}", escape_html(&preview)),
            )
            .await
            .ok();

            // Now process the transcript as a prompt
            state.chat_state.end_transcribing(&key).await;
            state
                .chat_state
                .begin_processing(&key, &transcript.text)
                .await;
            transport::send_typing(bot, tg::chat_id(msg), tg::thread_id(msg))
                .await
                .ok();

            let result = process_prompt(bot, msg, state, &key, &transcript.text).await;
            state.chat_state.end_processing(&key).await;

            if let Err(e) = result {
                error!("failed to process voice prompt: error={}", e);
                transport::send_in(
                    bot,
                    tg::chat_id(msg),
                    tg::thread_id(msg),
                    format!("❌ {}", to_friendly_error(&e)),
                )
                .await
                .ok();
            }
        }
        Err(e) => {
            error!("transcription failed: error={}", e);
            state.chat_state.end_transcribing(&key).await;
            transport::edit_text(
                bot,
                tg::chat_id(msg),
                status_msg.id,
                &format!("❌ Transcription failed: {e}"),
            )
            .await
            .ok();
        }
    }

    // Cleanup temp file
    smol::fs::remove_file(&ogg_path).await.ok();

    Ok(())
}

/// Teloxide endpoint: handle photo/document messages.
pub async fn photo_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let Some(user_id) = tg::user_id(msg) else {
        return Ok(());
    };
    if !state.config.is_allowed_user(user_id as u64) {
        return Ok(());
    };

    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    if state.chat_state.is_busy(&key).await {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "⏳ Still processing. Use /abort to cancel.",
        )
        .await?;
        return Ok(());
    }

    // Get the caption as prompt text, or use a default
    let caption = tg::caption(msg)
        .unwrap_or("What's in this image?")
        .to_string();

    // Download the image (largest photo size, or the document)
    let Some(file_id) = tg::image_file_id(msg).map(str::to_string) else {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "❌ No image found.",
        )
        .await?;
        return Ok(());
    };

    let status_msg = transport::send_in(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg),
        "📸 Downloading image...",
    )
    .await?;

    // Download from Telegram
    let temp_dir = std::env::temp_dir().join("telepi");
    smol::fs::create_dir_all(&temp_dir).await.ok();
    let img_path = temp_dir.join(format!("photo_{}.jpg", msg.id));
    let tg_file = bot.execute(GetFile::new(file_id.as_str())).await?;
    let Some(path) = tg_file.file_path else {
        return Ok(());
    };
    let url = format!(
        "https://api.telegram.org/file/bot{}/{}",
        state.config.telegram_bot_token, path
    );

    let resp = match download_with_retry(&state.http, &url).await {
        Ok(b) => b,
        Err(e) => {
            state.chat_state.end_processing(&key).await;
            transport::edit_text(
                bot,
                tg::chat_id(msg),
                status_msg.id,
                &format!("❌ Download failed: {e}"),
            )
            .await
            .ok();
            return Ok(());
        }
    };
    if let Err(e) = smol::fs::write(&img_path, &resp).await {
        state.chat_state.end_processing(&key).await;
        transport::edit_text(
            bot,
            tg::chat_id(msg),
            status_msg.id,
            &format!("❌ File write failed: {e}"),
        )
        .await
        .ok();
        return Ok(());
    };

    info!("photo file downloaded: path={}", img_path.display());

    state.chat_state.begin_processing(&key, &caption).await;
    transport::edit_text(
        bot,
        tg::chat_id(msg),
        status_msg.id,
        "📸 Processing image...",
    )
    .await
    .ok();
    transport::send_typing(bot, tg::chat_id(msg), tg::thread_id(msg))
        .await
        .ok();

    // Process with image
    let ctx = state::chat_key_to_context(&key);
    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            state.chat_state.end_processing(&key).await;
            transport::edit_text(
                bot,
                tg::chat_id(msg),
                status_msg.id,
                &format!("❌ Session error: {e}"),
            )
            .await
            .ok();
            return Ok(());
        }
    };

    let info = session.info();
    let status_id = status::ensure(
        bot,
        state,
        &key,
        tg::chat_id(msg),
        tg::thread_id(msg),
        &info.session_path,
    )
    .await;

    let thinking_msg =
        transport::send_in(bot, tg::chat_id(msg), tg::thread_id(msg), "🤔 Thinking...").await?;

    let result = session
        .prompt_with_images(&caption, std::slice::from_ref(&img_path))
        .await;

    // Cleanup temp file
    smol::fs::remove_file(&img_path).await.ok();

    state.chat_state.end_processing(&key).await;

    if let Some(message_id) = status_id {
        status::refresh(
            bot,
            state,
            &key,
            tg::chat_id(msg),
            tg::thread_id(msg),
            message_id,
            &info.session_path,
        )
        .await;
    }

    match result {
        Ok(response) => {
            let formatted = format!("<b>Pi:</b>\n{}", markdown_to_telegram_html(&response.text));
            transport::edit_text(bot, tg::chat_id(msg), thinking_msg.id, &formatted).await?;
        }
        Err(e) => {
            error!("failed to process image prompt: error={}", e);
            transport::send_in(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                format!("❌ {}", to_friendly_error(&e)),
            )
            .await
            .ok();
        }
    }

    Ok(())
}

/// Record a failed streaming edit instead of discarding it silently.
fn log_edit(result: Result<(), tgbot::api::ExecuteError>) {
    if let Err(e) = result {
        warn!("streaming edit failed: error={}", e);
    }
}

/// Process a text prompt through the Pi session with streaming.
async fn process_prompt(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    key: &ChatKey,
    prompt: &str,
) -> crate::error::Result<()> {
    let ctx = state::chat_key_to_context(key);
    let session = state.sessions.get_or_create(&ctx).await?;

    // The pinned status message mirrors pi's status line for this chat.
    let info = session.info();
    let chat_id = tg::chat_id(msg);
    let thread_id = tg::thread_id(msg);
    let status_id = status::ensure(
        bot,
        state,
        key,
        chat_id,
        thread_id,
        &info.session_path,
    )
    .await;

    // Send initial message
    let thinking_msg = transport::send_in(bot, chat_id, thread_id, "🤔 Thinking...").await?;

    // Create event channel
    let (tx, rx) = mpsc::bounded::<PiEvent>(256);

    // Spawn a task to handle streaming edits
    let bot_clone = bot.clone();
    let msg_id = thinking_msg.id;
    let status_state = state.clone();
    let status_path = info.session_path.clone();
    let status_every = state.config.status_update_every;
    let chat_key = key.clone();
    // Streaming edits go out over tgbot/reqwest, so the task needs the Tokio
    // reactor that Compat provides on a smol worker thread.
    let edit_task = smol::spawn(Compat::new(async move {
        let mut accumulated = String::new();
        let mut last_edit_time = std::time::Instant::now();
        let mut last_edit_text = String::new();
        let debounce_ms = 4000; // Edit at most every 4s: faster bursts hit Telegram rate limits
        let mut _current_tool: Option<String> = None;
        let mut tool_output_lines: Vec<String> = Vec::new();
        let mut tool_steps: u64 = 0;

        while let Ok(event) = rx.recv().await {
            match event {
                PiEvent::ThinkingDelta { .. } => {
                    // Don't show thinking in Telegram — too noisy
                }
                PiEvent::TextDelta { delta } => {
                    accumulated.push_str(&delta);

                    // Debounced editing: only edit if enough time has passed
                    let now = std::time::Instant::now();
                    if now.duration_since(last_edit_time).as_millis() >= debounce_ms {
                        let display =
                            format!("<b>Pi:</b> 🔄\n{}", markdown_to_telegram_html(&accumulated));
                        // Only edit if text actually changed
                        if display != last_edit_text {
                            log_edit(
                                transport::edit_text(&bot_clone, chat_id, msg_id, &display).await,
                            );
                            last_edit_text = display;
                            last_edit_time = now;
                        }
                    }
                }
                PiEvent::ToolStart { tool_name, .. } => {
                    _current_tool = Some(tool_name.clone());
                    tool_output_lines.clear();

                    // Every `status_every` tool steps the pinned status line follows.
                    tool_steps += 1;
                    if let Some(message_id) = status_id
                        && status_every > 0
                        && tool_steps.is_multiple_of(status_every)
                    {
                        status::refresh(
                            &bot_clone,
                            &status_state,
                            &chat_key,
                            chat_id,
                            thread_id,
                            message_id,
                            &status_path,
                        )
                        .await;
                    }

                    // Show tool call indicator
                    let indicator = if accumulated.is_empty() {
                        format!("🔧 <i>{}</i>...", escape_html(&tool_name))
                    } else {
                        format!(
                            "<b>Pi:</b> 🔄\n{}\n\n🔧 <i>{}</i>...",
                            markdown_to_telegram_html(&accumulated),
                            escape_html(&tool_name)
                        )
                    };
                    log_edit(transport::edit_text(&bot_clone, chat_id, msg_id, &indicator).await);
                    last_edit_text = indicator;
                    last_edit_time = std::time::Instant::now();
                }
                PiEvent::ToolEnd { .. } => {
                    _current_tool = None;
                    tool_output_lines.clear();

                    // Restore to accumulated text
                    let display =
                        format!("<b>Pi:</b> 🔄\n{}", markdown_to_telegram_html(&accumulated));
                    log_edit(transport::edit_text(&bot_clone, chat_id, msg_id, &display).await);
                    last_edit_text = display;
                    last_edit_time = std::time::Instant::now();
                }
                PiEvent::ToolOutput { output, .. } => {
                    tool_output_lines.push(output);
                }
                PiEvent::Usage {
                    tokens_in,
                    tokens_out,
                    cost,
                    ..
                } => {
                    // Could store this for /context command
                    let _ = (tokens_in, tokens_out, cost);
                }
                PiEvent::TurnEnd { text } => {
                    // Final edit with complete text
                    let formatted = format!("<b>Pi:</b>\n{}", markdown_to_telegram_html(&text));
                    if let Err(e) =
                        transport::edit_text(&bot_clone, chat_id, msg_id, &formatted).await
                    {
                        // This edit is the only copy of the answer: send it as a new
                        // message rather than leave the chat on a partial stream.
                        warn!(
                            "final edit failed, sending the answer as a new message: error={}",
                            e
                        );
                        transport::send_text(&bot_clone, chat_id, thread_id, None, &formatted)
                            .await
                            .ok();
                    }
                }
                PiEvent::Error { message } => {
                    let err_text = format!(
                        "<b>Pi:</b>\n{}\n\n❌ <i>{}</i>",
                        markdown_to_telegram_html(&accumulated),
                        escape_html(&message)
                    );
                    log_edit(transport::edit_text(&bot_clone, chat_id, msg_id, &err_text).await);
                }
            }
        }
    }));

    // Run the streaming prompt
    let result = session.prompt_streaming(prompt, tx).await;

    // Wait for the edit task to finish processing remaining events
    let _ = smol::future::or(
        async {
            smol::Timer::after(std::time::Duration::from_secs(5)).await;
            None
        },
        async { Some(edit_task.await) },
    )
    .await;

    // The turn is over: bring the status line up to date, also after a failure.
    if let Some(message_id) = status_id {
        status::refresh(
            bot,
            state,
            key,
            chat_id,
            thread_id,
            message_id,
            &info.session_path,
        )
        .await;
    }

    result?;

    Ok(())
}

/// Teloxide endpoint: handle /abort command.
pub async fn abort_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    if !state.chat_state.is_busy(&key).await {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "Nothing to abort.",
        )
        .await?;
        return Ok(());
    }

    // Get the session and abort it
    let ctx = state::chat_key_to_context(&key);
    match state.sessions.get_or_create(&ctx).await {
        Ok(session) => {
            if let Err(e) = session.abort().await {
                warn!("abort failed: error={}", e);
            }
        }
        Err(e) => {
            warn!("could not get session for abort: error={}", e);
        }
    }

    state.chat_state.end_processing(&key).await;
    transport::send_in(bot, tg::chat_id(msg), tg::thread_id(msg), "🛑 Aborted.").await?;

    Ok(())
}

/// Teloxide endpoint: handle /retry command.
pub async fn retry_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    let Some(last) = state.chat_state.last_prompt(&key).await else {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "No previous prompt to retry.",
        )
        .await?;
        return Ok(());
    };

    info!("retrying last prompt: chat_key={}", key);

    state.chat_state.begin_processing(&key, &last).await;
    let result = process_prompt(bot, msg, state, &key, &last).await;
    state.chat_state.end_processing(&key).await;

    if let Err(e) = result {
        error!("retry failed: error={}", e);
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            format!("❌ {}", to_friendly_error(&e)),
        )
        .await
        .ok();
    }

    Ok(())
}
