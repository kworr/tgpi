use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_compat::Compat;
use log::{error, info, warn};
use smol::channel as mpsc;

use tgbot::api::Client;
use tgbot::types::{GetFile, Message};

use crate::bot::progress::{self, ToolCall};
use crate::bot::state::{self, BotChatState, ChatKey};
use crate::bot::status;
use crate::bot::tg;
use crate::bot::transport;
use crate::config::TgpiConfig;
use crate::error::to_friendly_error;
use crate::format::escape_html;
use crate::pi::registry::SessionRegistry;
use crate::pi::session::{PiEvent, PiSession};
use crate::store::ChatStore;

/// Shared state passed to all handlers.
#[derive(Clone)]
pub struct HandlerState {
    pub config: Arc<TgpiConfig>,
    pub sessions: SessionRegistry,
    pub chat_state: BotChatState,
    /// Shared HTTP client with timeouts and proxy configured.
    pub http: reqwest::Client,
    /// /model pickers cached per chat for callback handling.
    pub model_pickers: Arc<smol::lock::Mutex<HashMap<ChatKey, ModelPicker>>>,
    /// Durable chat state: session path and status message id per chat.
    pub store: Arc<ChatStore>,
    /// This bot's own username from `getMe`, used to ignore commands addressed
    /// to another bot in a shared chat. `None` when `getMe` failed at startup.
    pub bot_username: Option<String>,
}

/// One chat's `/model` picker: the full list, the active filter and the page.
#[derive(Clone, Debug, Default)]
pub struct ModelPicker {
    /// Every model `pi --list-models` reported when `/model` was run.
    pub models: Vec<crate::pi::cli_session::ModelInfo>,
    /// Whether a model catalog refresh is running for this picker.
    pub refreshing: bool,
    /// Case-insensitive filter typed with `/model <text>` or in the search prompt.
    pub filter: String,
    /// Zero-based page, clamped when rendered.
    pub page: usize,
    /// Message that carries the keyboard; page and filter changes edit it.
    pub message_id: Option<transport::MessageId>,
    /// Search prompts waiting for a reply; only a reply to one sets the filter.
    pub prompt_ids: Vec<transport::MessageId>,
}

impl HandlerState {
    pub async fn set_model_picker(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        picker: ModelPicker,
    ) {
        let key = state::chat_key(chat_id, thread_id);
        let mut pickers = self.model_pickers.lock().await;
        pickers.insert(key, picker);
    }

    pub async fn model_picker(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
    ) -> Option<ModelPicker> {
        let key = state::chat_key(chat_id, thread_id);
        let pickers = self.model_pickers.lock().await;
        pickers.get(&key).cloned()
    }

    /// Mark a picker as refreshing. `None` means no picker; `Some(false)`
    /// means another refresh is already running.
    pub async fn begin_model_refresh(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        message_id: transport::MessageId,
    ) -> Option<bool> {
        let key = state::chat_key(chat_id, thread_id);
        let mut pickers = self.model_pickers.lock().await;
        let picker = pickers.get_mut(&key)?;
        if picker.refreshing {
            return Some(false);
        }
        picker.refreshing = true;
        picker.message_id = Some(message_id);
        Some(true)
    }

    /// Finish a refresh and keep the latest picker state. `models` is `None`
    /// when the refresh failed.
    pub async fn finish_model_refresh(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        models: Option<Vec<crate::pi::cli_session::ModelInfo>>,
    ) -> Option<ModelPicker> {
        let key = state::chat_key(chat_id, thread_id);
        let mut pickers = self.model_pickers.lock().await;
        let picker = pickers.get_mut(&key)?;
        picker.refreshing = false;
        if let Some(models) = models {
            picker.models = models;
        }
        Some(picker.clone())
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
    let temp_dir = std::env::temp_dir().join("tgpi");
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

    react(bot, tg::chat_id(msg), msg.id, SEEN).await;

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
    let temp_dir = std::env::temp_dir().join("tgpi");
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

    let result = session
        .prompt_with_images(&caption, std::slice::from_ref(&img_path))
        .await;

    // Cleanup temp file
    smol::fs::remove_file(&img_path).await.ok();

    state.chat_state.end_processing(&key).await;

    name_session(&info.session_path).await;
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
    } else {
        status::sync_topic(
            bot,
            state,
            &key,
            tg::chat_id(msg),
            tg::thread_id(msg),
            &info.session_path,
        )
        .await;
    }

    match result {
        Ok(response) => {
            let formatted = progress::answer_body(&response.text);
            transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), formatted).await?;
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

    react(bot, tg::chat_id(msg), msg.id, ANSWERED).await;
    Ok(())
}

/// Record a failed streaming edit instead of discarding it silently.
fn log_edit(result: Result<(), tgbot::api::ExecuteError>) {
    if let Err(e) = result {
        warn!("streaming edit failed: error={}", e);
    }
}

/// Reaction on a prompt while its turn runs.
const SEEN: &str = "👀";
/// Reaction on a prompt whose turn is finished.
const ANSWERED: &str = "👌";

/// React to a prompt, replacing an earlier reaction; a failure is not fatal.
async fn react(bot: &Client, chat_id: i64, message_id: transport::MessageId, emoji: &str) {
    if let Err(e) = transport::react(bot, chat_id, message_id, emoji).await {
        warn!("failed to react to the prompt: emoji={} error={}", emoji, e);
    }
}

/// A tool call that the stream shows as its own notification.
struct ActiveTool {
    call: ToolCall,
    tail: Vec<String>,
    /// The first command chunk, kept to rebuild the message when the call ends.
    first_chunk: Option<String>,
    /// The first message of the notification, `None` while nothing is posted.
    message_id: Option<transport::MessageId>,
}

impl ActiveTool {
    fn new(call: ToolCall) -> Self {
        Self {
            call,
            tail: Vec::new(),
            first_chunk: None,
            message_id: None,
        }
    }
}

/// Post a tool call as its own notification; return its first message.
///
/// A command too long for one message goes out as several messages, so the
/// whole command line stays visible. The first message carries the header and
/// is the one later edited to show the result.
async fn send_tool(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    call: &ToolCall,
    tail: &[String],
    verbosity: crate::config::ToolVerbosity,
) -> Option<(transport::MessageId, Option<String>)> {
    let chunks = progress::command_chunks(call.summary.as_deref());
    if chunks.is_empty() {
        let text = progress::tool_message(call, None, tail, verbosity);
        return match transport::send_in_html(bot, chat_id, thread_id, text).await {
            Ok(message) => Some((message.id, None)),
            Err(e) => {
                warn!("failed to post a tool call: error={}", e);
                None
            }
        };
    }

    let mut first = None;
    for (index, chunk) in chunks.iter().enumerate() {
        let text = if index == 0 {
            progress::tool_message(call, Some(chunk), tail, verbosity)
        } else {
            progress::command_message(chunk)
        };
        match transport::send_in_html(bot, chat_id, thread_id, text).await {
            Ok(message) => {
                if index == 0 {
                    first = Some((message.id, Some(chunk.clone())));
                }
            }
            Err(e) => {
                warn!("failed to post a tool call: error={}", e);
                break;
            }
        }
    }
    first
}

/// Post one piece of the streamed answer as its own message.
///
/// There is no placeholder and no edit: a piece that went out stays as it is and
/// the next piece is a new message, so the latest text is always at the bottom.
/// Returns whether the piece reached the chat.
async fn post_answer(bot: &Client, chat_id: i64, thread_id: Option<i64>, text: &str) -> bool {
    match transport::send_html_split(bot, chat_id, thread_id, text).await {
        Ok(Some(message)) => {
            info!(
                "answer piece posted: message_id={} text_len={}",
                message.id,
                text.len()
            );
            true
        }
        Ok(None) => false,
        Err(e) => {
            warn!("failed to post an answer piece: error={}", e);
            false
        }
    }
}

/// Post the text left in the buffer, when there is any.
async fn flush_text(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    pending: &mut String,
    posted: &AtomicBool,
) {
    if pending.trim().is_empty() {
        pending.clear();
        return;
    }
    let text = progress::answer_body(&std::mem::take(pending));
    if !text.is_empty() && post_answer(bot, chat_id, thread_id, &text).await {
        posted.store(true, Ordering::Relaxed);
    }
}

/// Post one reasoning block: each chunk becomes a folded blockquote message.
async fn flush_thinking(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    buffer: &mut String,
) {
    let text = std::mem::take(buffer);
    for message in progress::thinking_messages(&text) {
        if let Err(e) = transport::send_in_html(bot, chat_id, thread_id, message).await {
            warn!("failed to post reasoning: error={}", e);
        }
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
    react(bot, tg::chat_id(msg), msg.id, SEEN).await;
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

    // Create event channel
    let (tx, rx) = mpsc::bounded::<PiEvent>(256);

    // Spawn the task that posts reasoning, tool calls and answer pieces
    let bot_clone = bot.clone();
    let status_state = state.clone();
    let status_path = info.session_path.clone();
    let status_every = state.config.status_update_every;
    let verbosity = state.config.tool_verbosity;
    let chat_key = key.clone();
    let posted = Arc::new(AtomicBool::new(false));
    let posted_flag = posted.clone();
    // Posts go out over tgbot/reqwest, so the task needs the Tokio reactor that
    // Compat provides on a smol worker thread.
    let edit_task = smol::spawn(Compat::new(async move {
        let posted = posted_flag;
        // Text that arrived but was not posted yet: it is posted at the next
        // paragraph break, after a pause, and at the end of the turn.
        let mut pending = String::new();
        let mut thinking = String::new();
        let mut saw_delta = false;
        let mut last_post = std::time::Instant::now();
        let mut current: Option<ActiveTool> = None;
        let mut tool_steps: u64 = 0; // counts calls, not the two events one call sends

        while let Ok(event) = rx.recv().await {
            match event {
                PiEvent::ThinkingDelta { delta } => {
                    // Posted as a folded blockquote when the block ends.
                    thinking.push_str(&delta);
                }
                PiEvent::ThinkingEnd => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                }
                PiEvent::TextDelta { delta } => {
                    // Text closes a reasoning block that came without an end event.
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    saw_delta = true;
                    pending.push_str(&delta);

                    // A finished paragraph goes out at once; a pause flushes a
                    // smaller piece. Nothing is ever edited afterwards.
                    let now = std::time::Instant::now();
                    let idle = last_post.elapsed() >= std::time::Duration::from_secs(4);
                    let piece = progress::take_text_chunk(&mut pending).or_else(|| {
                        (idle && pending.len() >= progress::TEXT_CHUNK_MIN)
                            .then(|| std::mem::take(&mut pending))
                    });
                    if let Some(piece) = piece {
                        let formatted = progress::answer_body(&piece);
                        if !formatted.is_empty()
                            && post_answer(&bot_clone, chat_id, thread_id, &formatted).await
                        {
                            posted.store(true, Ordering::Relaxed);
                        }
                        last_post = now;
                    }
                }
                PiEvent::ToolStart { tool_name, tool_call_id, summary } => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    // One call sends two events: the streaming announcement, which
                    // names the tool, and the execution start, which adds its
                    // arguments. Only the first one counts as a new tool step.
                    let repeated = current
                        .as_ref()
                        .is_some_and(|tool| tool.call.id == tool_call_id);
                    let summary = summary.or_else(|| {
                        current
                            .as_ref()
                            .filter(|tool| tool.call.id == tool_call_id)
                            .and_then(|tool| tool.call.summary.clone())
                    });
                    if !repeated {
                        tool_steps += 1;
                        current =
                            Some(ActiveTool::new(ToolCall::new(tool_call_id, tool_name, summary)));
                    } else if let Some(tool) = current.as_mut() {
                        // The execution start carries the full arguments.
                        tool.call.summary = summary;
                    }

                    // Every `status_every` tool steps the pinned status line follows.
                    if !repeated
                        && let Some(message_id) = status_id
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

                    // Post the call once, on the event that carries its arguments.
                    let should_post = current.as_ref().is_some_and(|tool| {
                        tool.message_id.is_none()
                            && (repeated || tool.call.summary.is_some())
                            && progress::is_visible(verbosity, &tool.call)
                    });
                    if should_post
                        && let Some(tool) = current.as_mut()
                    {
                        let posted = send_tool(
                            &bot_clone,
                            chat_id,
                            thread_id,
                            &tool.call,
                            &tool.tail,
                            verbosity,
                        )
                        .await;
                        if let Some((message_id, first_chunk)) = posted {
                            tool.message_id = Some(message_id);
                            tool.first_chunk = first_chunk;
                        }
                    }
                }
                PiEvent::ToolEnd { tool_call_id, is_error, duration_ms } => {
                    // A verdict only comes from the execution event; the streaming one
                    // closes the same call without one.
                    if is_error.is_none() {
                        continue;
                    }
                    let Some(tool) = current.as_mut().filter(|tool| tool.call.id == tool_call_id)
                    else {
                        continue;
                    };
                    tool.call.is_error = is_error;
                    tool.call.duration_ms = duration_ms;
                    if let Some(message_id) = tool.message_id {
                        let text = progress::tool_message(
                            &tool.call,
                            tool.first_chunk.as_deref(),
                            &tool.tail,
                            verbosity,
                        );
                        log_edit(
                            transport::edit_text(&bot_clone, chat_id, message_id, &text).await,
                        );
                    } else if progress::is_visible(verbosity, &tool.call) {
                        // `errors-only` posts a failed call only now, with its output.
                        let posted = send_tool(
                            &bot_clone,
                            chat_id,
                            thread_id,
                            &tool.call,
                            &tool.tail,
                            verbosity,
                        )
                        .await;
                        if let Some((message_id, first_chunk)) = posted {
                            tool.message_id = Some(message_id);
                            tool.first_chunk = first_chunk;
                        }
                    }
                }
                PiEvent::ToolOutput { output, .. } => {
                    if let Some(tool) = current.as_mut() {
                        progress::push_tail(&mut tool.tail, &output);
                    }
                }
                PiEvent::Usage { .. } => {
                    // Could store this for /context command
                }
                PiEvent::TurnEnd { text } => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    // Streamed text is already posted piece by piece: only the
                    // unposted tail is left. A provider that streams no deltas
                    // leaves the whole answer here instead.
                    flush_text(&bot_clone, chat_id, thread_id, &mut pending, &posted).await;
                    if !saw_delta && !text.trim().is_empty() {
                        let formatted = progress::answer_body(&text);
                        if post_answer(&bot_clone, chat_id, thread_id, &formatted).await {
                            posted.store(true, Ordering::Relaxed);
                        }
                    }
                }
                PiEvent::Error { message } => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    // Posted pieces stay as they are; the failure is its own line.
                    flush_text(&bot_clone, chat_id, thread_id, &mut pending, &posted).await;
                    let err_text = format!("❌ <i>{}</i>", escape_html(&message));
                    if post_answer(&bot_clone, chat_id, thread_id, &err_text).await {
                        posted.store(true, Ordering::Relaxed);
                    }
                }
            }
        }

        // The channel closed: post whatever text and reasoning are left.
        flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
        flush_text(&bot_clone, chat_id, thread_id, &mut pending, &posted).await;
    }));

    // Run the streaming prompt
    let result = session.prompt_streaming(prompt, tx).await;

    // Wait for the streaming task to drain. It may still be sending tool and
    // reasoning messages when the turn ends; cancelling it early would drop the
    // answer, so it gets a generous bound and a drop is logged.
    let drained = smol::future::or(
        async {
            smol::Timer::after(std::time::Duration::from_secs(60)).await;
            None
        },
        async {
			let _: () = edit_task.await;
			Some(())
		},
    )
    .await;
    if drained.is_none() {
        warn!("streaming task did not finish within 60s; posting only what was not sent");
    }

    // The streaming task posted nothing: deliver the whole answer at once.
    if !posted.load(Ordering::Relaxed)
        && let Ok(response) = &result
        && !response.text.trim().is_empty()
    {
        let formatted = progress::answer_body(&response.text);
        if post_answer(bot, chat_id, thread_id, &formatted).await {
            posted.store(true, Ordering::Relaxed);
        }
    }

    // The turn is over: bring the status line up to date, also after a failure.
    // A fresh session takes its name from the first prompt, which renames its topic.
    name_session(&info.session_path).await;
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
    } else {
        status::sync_topic(bot, state, key, chat_id, thread_id, &info.session_path).await;
    }

    react(bot, chat_id, msg.id, ANSWERED).await;
    result?;

    Ok(())
}

/// Name the session after its first prompt, unless it already has a name.
///
/// pi does that only in ACP mode; in `--mode json` the topic would stay untitled.
async fn name_session(session_path: &std::path::Path) {
    let path = session_path.to_path_buf();
    smol::unblock(move || crate::title::auto_title(&path)).await;
}

/// Leave the abort where the next turn sees it: pi writes `stopReason: aborted`
/// but drops the empty assistant message from the model context, so the agent
/// would hunt for an error cause instead of knowing the user cancelled the work.
async fn mark_aborted_turn(session: &Arc<dyn PiSession>) {
    let path = session.info().session_path;
    let note_path = path.clone();
    match smol::unblock(move || crate::pi::note::append_abort_note(&note_path)).await {
        Ok(true) => info!("abort note added: path={}", path.display()),
        Ok(false) => warn!("no aborted turn to mark: path={}", path.display()),
        Err(e) => warn!(
            "cannot add the abort note: path={} error={}",
            path.display(),
            e
        ),
    }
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
        Ok(session) => match session.abort().await {
            Ok(()) => mark_aborted_turn(&session).await,
            Err(e) => warn!("abort failed: error={}", e),
        },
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
