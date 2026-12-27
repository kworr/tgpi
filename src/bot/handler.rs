use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use log::{error, info, warn};
use smol::channel as mpsc;

use tgbot::api::Client;
use tgbot::types::{GetFile, Message};

use crate::bot::picker::PickerCache;
use crate::bot::progress::{self, ToolCall};
use crate::bot::state::{self, BotChatState, ChatKey};
use crate::bot::status;
use crate::bot::temp_file::TempFile;
use crate::bot::tg;
use crate::bot::tool_state::{self, ToolStateGuard, ToolStateStore};
use crate::bot::transport::{self, ChatId, MessageId, ThreadId};
use crate::config::TgpiConfig;
use crate::error::to_friendly_error;
use crate::format::escape_html;
use crate::pi::registry::SessionRegistry;
use crate::pi::session::{PiEvent, PiSession, PromptGate, TurnBuffer};
use crate::store::ChatStore;

/// Shared state passed to all handlers.
#[derive(Clone)]
pub struct HandlerState {
    pub config: Arc<TgpiConfig>,
    pub sessions: SessionRegistry,
    pub chat_state: BotChatState,
    /// Shared HTTP client with timeouts and proxy configured.
    pub http: reqwest::Client,
    /// Temporary model-picker views keyed by chat and message ID.
    pub picker_cache: PickerCache,
    /// Active tool messages checked out by the current actor and restored on drop.
    pub(crate) tool_state: ToolStateStore,
    /// Durable chat state: session path and status message id per chat.
    pub store: Arc<ChatStore>,
    /// This bot's own username from `getMe`, used to ignore commands addressed
    /// to another bot in a shared chat. `None` when `getMe` failed at startup.
    pub bot_username: Option<String>,
}

/// Teloxide endpoint: handle plain text messages (not commands).
pub async fn text_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> crate::error::Result<()> {
    let Some(text) = tg::text(msg) else {
        return Ok(());
    };
    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    let prompt_text = text.to_string();
    info!(
        "received text prompt: chat_key={} prompt_len={}",
        key,
        prompt_text.len()
    );

    state.chat_state.record_prompt(&key, &prompt_text).await;
    transport::send_typing(bot, tg::chat_id(msg), tg::thread_id(msg))
        .await
        .ok();

    let result = process_prompt(bot, msg, state, &key, &prompt_text, prompt_gate).await;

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

fn telegram_file_url(
    bot_token: &str,
    path: Option<String>,
) -> crate::error::Result<String> {
    let path = path.ok_or_else(|| {
        crate::error::TgpiError::Telegram("GetFile returned no file path".to_string())
    })?;
    Ok(format!(
        "https://api.telegram.org/file/bot{bot_token}/{path}"
    ))
}

pub(crate) async fn download_telegram_file(
    bot: &Client,
    state: &HandlerState,
    file_id: &str,
) -> crate::error::Result<Vec<u8>> {
    let tg_file = bot.execute(GetFile::new(file_id)).await?;
    let url = telegram_file_url(&state.config.telegram_bot_token, tg_file.file_path)?;
    download_with_retry(&state.http, &url).await
}

/// Teloxide endpoint: handle voice/audio messages.
pub async fn voice_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> crate::error::Result<()> {
    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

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
    let temp_file = TempFile::new("voice", "ogg");
    let ogg_path = temp_file.path().to_path_buf();
    let resp = match download_telegram_file(bot, state, &file_id).await {
        Ok(b) => b,
        Err(e) => {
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
    if let Err(e) = temp_file.write(&resp).await {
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
            state.chat_state.record_prompt(&key, &transcript.text).await;
            transport::send_typing(bot, tg::chat_id(msg), tg::thread_id(msg))
                .await
                .ok();

            let result =
                process_prompt(bot, msg, state, &key, &transcript.text, prompt_gate).await;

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
    prompt_gate: Arc<PromptGate>,
) -> crate::error::Result<()> {
    let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));

    react(bot, msg, state, &key, SEEN).await;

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
    let temp_file = TempFile::new("photo", "jpg");
    let img_path = temp_file.path().to_path_buf();
    let resp = match download_telegram_file(bot, state, &file_id).await {
        Ok(b) => b,
        Err(e) => {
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
    if let Err(e) = temp_file.write(&resp).await {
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

    state.chat_state.record_prompt(&key, &caption).await;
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
        true,
    )
    .await;

    let result = session
        .prompt_with_images_gated(
            &caption,
            std::slice::from_ref(&img_path),
            &prompt_gate,
        )
        .await;

    // Cleanup temp file
    smol::fs::remove_file(&img_path).await.ok();

    // The answer goes out before the post-turn housekeeping: compaction may wait minutes, and
    // the user would keep reading "Processing image" for a response that already exists.
    let delivered = match result {
        Ok(response) => {
            let formatted = progress::answer_body(&response.text);
            // Transport has already reported chunk errors to General or the logs.
            transport::send_html_split(bot, tg::chat_id(msg), tg::thread_id(msg), &formatted)
                .await
                .is_ok()
        }
        Err(e) => {
            error!("failed to process image prompt: error={}", e);
            match transport::send_in(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                format!("❌ {}", to_friendly_error(&e)),
            )
            .await
            {
                Ok(_) => true,
                Err(send_error) => {
                    warn!("failed to send photo prompt error: error={send_error}");
                    false
                }
            }
        }
    };

    // Delete the progress message only after the answer or the failure is in the chat;
    // when delivery failed Telegram is unreachable and the delete would fail too.
    if delivered
        && let Err(e) = transport::delete_message(bot, tg::chat_id(msg), status_msg.id).await
    {
        warn!("failed to delete photo progress message: error={e}");
    }

    finish_turn(
        bot,
        state,
        &key,
        tg::chat_id(msg),
        tg::thread_id(msg),
        &session,
        status_id,
    )
    .await;

    Ok(())
}

/// Record a streaming edit result and report whether publication succeeded.
fn log_edit(result: Result<(), tgbot::api::ExecuteError>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) => {
            warn!("streaming edit failed: error={}", e);
            false
        }
    }
}

/// Reaction on a prompt while its turn runs.
const SEEN: &str = "👀";
/// React to a prompt and retain its identity for every cleanup path.
async fn react(bot: &Client, msg: &Message, state: &HandlerState, key: &ChatKey, emoji: &str) {
    let chat_id = tg::chat_id(msg);
    state.chat_state.track_reaction(key, chat_id, msg.id).await;
    if let Err(e) = transport::react(bot, chat_id, msg.id, emoji).await {
        warn!("failed to react to the prompt: emoji={} error={}", emoji, e);
    }
}

/// Remove a tracked reaction after normal work, actor stop, or Router recovery.
pub(crate) async fn clear_tracked_reaction(
    bot: &Client,
    chat_state: &BotChatState,
    key: &ChatKey,
) {
    clear_tracked_reaction_with(chat_state, key, |(chat_id, message_id)| {
        transport::clear_reaction(bot, chat_id, message_id)
    })
    .await;
}

async fn clear_tracked_reaction_with<F, Fut, E>(
    chat_state: &BotChatState,
    key: &ChatKey,
    clear: F,
) where
    F: FnOnce((i64, i64)) -> Fut,
    Fut: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    let Some(target) = chat_state.take_reaction(key).await else {
        return;
    };
    if let Err(error) = clear(target).await {
        warn!(
            "failed to clear tracked reaction: key={key} chat_id={} message_id={} error={error}",
            target.0, target.1
        );
    }
}

/// Post a tool call and return every published message ID plus the first chunk.
///
/// A command too long for one message goes out as several messages, so the
/// whole command line stays visible. The first message carries the header and
/// is the one later edited to show the result.
/// Report how long a chat-visible post took, so Telegram throttling shows up in the log.
///
/// Activity is posted from the same task that consumes Pi's stream, so a slow send is
/// also chat-visible lag: the model may already be several steps ahead of the messages.
fn log_post(kind: &str, started: Instant, written: usize) {
    let elapsed = started.elapsed();
    if elapsed >= Duration::from_secs(1) {
        warn!(
            "slow {kind} post: messages={written} ms={}",
            elapsed.as_millis()
        );
    } else {
        info!(
            "{kind} posted: messages={written} ms={}",
            elapsed.as_millis()
        );
    }
}

async fn send_tool(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    call: &ToolCall,
    tail: &[String],
    verbosity: crate::config::ToolVerbosity,
) -> Option<(Vec<transport::MessageId>, Option<String>)> {
    let started = Instant::now();
    let result = post_tool(bot, chat_id, thread_id, call, tail, verbosity).await;
    let written = result.as_ref().map_or(0, |(ids, _)| ids.len());
    log_post("tool", started, written);
    result
}

async fn post_tool(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    call: &ToolCall,
    tail: &[String],
    verbosity: crate::config::ToolVerbosity,
) -> Option<(Vec<transport::MessageId>, Option<String>)> {
    let chunks = progress::command_chunks(call.summary.as_deref());
    if chunks.is_empty() {
        let text = progress::tool_message(call, None, tail, verbosity);
        return match transport::send_in_html(bot, chat_id, thread_id, text).await {
            Ok(message) => Some((vec![message.id], None)),
            Err(e) => {
                warn!("failed to post a tool call: error={}", e);
                None
            }
        };
    }

    let mut message_ids = Vec::new();
    let mut first_chunk = None;
    for (index, chunk) in chunks.iter().enumerate() {
        let text = if index == 0 {
            progress::tool_message(call, Some(chunk), tail, verbosity)
        } else {
            progress::command_message(chunk)
        };
        match transport::send_in_html(bot, chat_id, thread_id, text).await {
            Ok(message) => {
                message_ids.push(message.id);
                if index == 0 {
                    first_chunk = Some(chunk.clone());
                }
            }
            Err(e) => {
                warn!("failed to post a tool call: error={}", e);
                break;
            }
        }
    }
    (!message_ids.is_empty()).then_some((message_ids, first_chunk))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AnswerDelivery {
    Complete,
    NotDelivered,
    Incomplete,
}

impl AnswerDelivery {
    fn suppresses_fallback(self) -> bool {
        matches!(self, Self::Complete | Self::Incomplete)
    }
}

/// Post one prepared answer and report whether a full fallback is safe.
async fn post_answer(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    text: &str,
) -> AnswerDelivery {
    let started = Instant::now();
    let result = transport::send_html_split(bot, chat_id, thread_id, text).await;

    match result {
        Ok(Some(message)) => {
            info!(
                "answer chunk posted: message_id={} text_len={} ms={}",
                message.id,
                text.len(),
                started.elapsed().as_millis()
            );
            AnswerDelivery::Complete
        }
        Ok(None) => AnswerDelivery::NotDelivered,
        Err(_) => {
            // All chunks were attempted and reported. A full fallback could duplicate accepted chunks.
            AnswerDelivery::Incomplete
        }
    }
}

/// Post the text left in the buffer, when there is any.
async fn flush_text(
    bot: &Client,
    chat_id: i64,
    thread_id: Option<i64>,
    pending: &mut TurnBuffer,
    posted: &AtomicBool,
) {
    let pending = pending.take_partial();
    if pending.trim().is_empty() {
        return;
    }
    let text = progress::answer_body(&pending);
    if !text.is_empty()
        && post_answer(bot, chat_id, thread_id, &text)
            .await
            .suppresses_fallback()
    {
        posted.store(true, Ordering::Relaxed);
    }
}

/// Whether an event marks LLM activity and refreshes counters mid-run.
fn status_activity_event(event: &PiEvent) -> bool {
    matches!(event, PiEvent::TurnStart | PiEvent::Usage { .. })
}

/// Apply an answer lifecycle event, or return an unrelated event to the caller.
fn apply_turn_event(
    pending: &mut TurnBuffer,
    event: PiEvent,
) -> Result<Option<String>, PiEvent> {
    match event {
        PiEvent::TurnStart => {
            pending.start();
            Ok(None)
        }
        PiEvent::TextDelta { delta } => {
            pending.push_delta(&delta);
            Ok(None)
        }
        PiEvent::TurnEnd { text } => {
            pending.set_final_text(Some(text));
            Ok(Some(pending.finish()))
        }
        event => Err(event),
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
    let started = Instant::now();
    let mut written = 0;
    for message in progress::thinking_messages(&text) {
        match transport::send_in_html(bot, chat_id, thread_id, message).await {
            Ok(_) => written += 1,
            Err(e) => warn!("failed to post reasoning: error={}", e),
        }
    }
    log_post("reasoning", started, written);
}

/// Process a text prompt through the Pi session with streaming.
async fn process_prompt(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    key: &ChatKey,
    prompt: &str,
    prompt_gate: Arc<PromptGate>,
) -> crate::error::Result<()> {
    let ctx = state::chat_key_to_context(key);
    react(bot, msg, state, key, SEEN).await;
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
        true,
    )
    .await;

    // Create event channel
    let (tx, rx) = mpsc::bounded::<PiEvent>(256);

    // Build the event consumer in the same owning task as the prompt.
    let bot_clone = bot.clone();
    let status_state = state.clone();
    let status_path = info.session_path.clone();
    let verbosity = state.config.tool_verbosity;
    let chat_key = key.clone();
    let posted = Arc::new(AtomicBool::new(false));
    let posted_flag = posted.clone();
    let edit_task = async move {
        let posted = posted_flag;
        // Each Pi turn owns one answer buffer, posted complete at turn_end.
        let mut pending = TurnBuffer::default();
        let mut thinking = String::new();
        let mut tools = ToolStateGuard::new(status_state.tool_state.clone(), &chat_key);

        while let Ok(event) = rx.recv().await {
            if status_activity_event(&event)
                && let Some(message_id) = status_id
            {
                status::refresh(
                    &bot_clone,
                    &status_state,
                    status::StatusRefreshArgs {
                        key: &chat_key,
                        chat: chat_id,
                        thread: thread_id,
                        message_id,
                        session_path: &status_path,
                        active: true,
                    },
                )
                .await;
            }
            if matches!(&event, PiEvent::TextDelta { .. }) {
                // Text closes a reasoning block that came without an end event.
                flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
            }
            let event = match apply_turn_event(&mut pending, event) {
                Ok(None) => continue,
                Ok(Some(text)) => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    if !text.trim().is_empty() {
                        let formatted = progress::answer_body(&text);
                        if post_answer(&bot_clone, chat_id, thread_id, &formatted)
                            .await
                            .suppresses_fallback()
                        {
                            posted.store(true, Ordering::Relaxed);
                        }
                    }
                    continue;
                }
                Err(event) => event,
            };
            match event {
                PiEvent::ThinkingDelta { delta } => {
                    // Posted as a folded blockquote when the block ends.
                    thinking.push_str(&delta);
                }
                PiEvent::ThinkingEnd => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                }
                PiEvent::ToolStart { tool_name, tool_call_id, summary } => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    // The execution start enriches the same call with full arguments.
                    let repeated = tool_state::start(
                        &mut tools,
                        tool_call_id.clone(),
                        tool_name,
                        summary,
                    );

                    // Post the call once, on the event that carries its arguments.
                    let should_post = tools.get(&tool_call_id).is_some_and(|tool| {
                        tool.message_ids.is_empty()
                            && (repeated || tool.call.summary.is_some())
                            && progress::is_visible(verbosity, &tool.call)
                    });
                    if should_post
                        && let Some(tool) = tools.get_mut(&tool_call_id)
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
                        if let Some((message_ids, first_chunk)) = posted {
                            tool.message_ids = message_ids;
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
                    let published = {
                        let Some(tool) = tools.get_mut(&tool_call_id) else {
                            continue;
                        };
                        tool.call.is_error = is_error;
                        tool.call.duration_ms = duration_ms;
                        if let Some(message_id) = tool.message_ids.first().copied() {
                            let text = progress::tool_message(
                                &tool.call,
                                tool.first_chunk.as_deref(),
                                &tool.tail,
                                verbosity,
                            );
                            log_edit(
                                transport::edit_text(&bot_clone, chat_id, message_id, &text).await,
                            )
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
                            if let Some((message_ids, first_chunk)) = posted {
                                tool.message_ids = message_ids;
                                tool.first_chunk = first_chunk;
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        }
                    };
                    tool_state::finish(&mut tools, &tool_call_id, published);
                }
                PiEvent::ToolOutput {
                    tool_call_id,
                    output,
                    ..
                } => {
                    tool_state::output(&mut tools, &tool_call_id, &output);
                }
                PiEvent::Usage { .. } => {
                    // Could store this for /context command
                }
                PiEvent::TurnStart | PiEvent::TextDelta { .. } | PiEvent::TurnEnd { .. } => {
                    unreachable!("answer events are handled before tool dispatch");
                }
                PiEvent::Error { message } => {
                    flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
                    // Keep the existing error-path behavior for partial text.
                    flush_text(&bot_clone, chat_id, thread_id, &mut pending, &posted).await;
                    let err_text = format!("❌ <i>{}</i>", escape_html(&message));
                    if post_answer(&bot_clone, chat_id, thread_id, &err_text)
                        .await
                        .suppresses_fallback()
                    {
                        posted.store(true, Ordering::Relaxed);
                    }
                }
            }
        }

        // The channel closed: post whatever text and reasoning are left.
        flush_thinking(&bot_clone, chat_id, thread_id, &mut thinking).await;
        flush_text(&bot_clone, chat_id, thread_id, &mut pending, &posted).await;
    };

    // Poll prompt production and Telegram consumption in the same task. Dropping
    // this future during recovery therefore drops both sides and cannot leave a
    // detached sender behind.
    let (result, ()) = smol::future::zip(
        session.prompt_streaming_gated(prompt, tx, &prompt_gate),
        edit_task,
    )
    .await;

    // The streaming task posted nothing: deliver the whole answer at once.
    if !posted.load(Ordering::Relaxed)
        && let Ok(response) = &result
        && !response.text.trim().is_empty()
    {
        let formatted = progress::answer_body(&response.text);
        let delivery = post_answer(bot, chat_id, thread_id, &formatted).await;
        if delivery.suppresses_fallback() {
            posted.store(true, Ordering::Relaxed);
        } else if let Err(e) = transport::send_in(
            bot,
            chat_id,
            thread_id,
            "❌ Answer delivery failed. Please retry.",
        )
        .await
        {
            warn!("failed to report answer delivery failure: error={e}");
        }
    }

    // The turn is over: the answer is out, so compact a large context and bring the status
    // line up to date, also after a failure.
    finish_turn(bot, state, key, chat_id, thread_id, &session, status_id).await;

    result?;

    Ok(())
}

/// Post-turn housekeeping for every prompt path, run only once the answer is delivered.
///
/// The answer must not wait for it: compaction is a model call with a ten-minute timeout, so
/// delivering afterwards would stall a finished turn. A fresh session takes its name from the
/// first prompt here, which renames its topic. A compaction failure is logged and never fails
/// the turn.
async fn finish_turn(
    bot: &Client,
    state: &HandlerState,
    key: &ChatKey,
    chat: ChatId,
    thread: Option<ThreadId>,
    session: &Arc<dyn PiSession>,
    status_id: Option<MessageId>,
) {
    let info = session.info();
    let session_path = info.session_path.as_path();
    name_session(session_path).await;
    if let Err(error) = session.compact_if_large().await {
        warn!("automatic compaction failed: error={error}");
    }
    if let Some(message_id) = status_id {
        status::refresh(
            bot,
            state,
            status::StatusRefreshArgs {
                key,
                chat,
                thread,
                message_id,
                session_path,
                active: false,
            },
        )
        .await;
    } else {
        status::sync_topic(bot, state, key, chat, thread, session_path).await;
    }
}

/// Name the session after its first prompt, unless it already has a name.
///
/// pi does that only in ACP mode; in `--mode json` the topic would stay untitled.
async fn name_session(session_path: &Path) {
    let path = session_path.to_path_buf();
    smol::unblock(move || crate::title::auto_title(&path)).await;
}

/// Leave the abort where the next turn sees it: pi writes `stopReason: aborted`
/// but drops the empty assistant message from the model context, so the agent
/// would hunt for an error cause instead of knowing the user cancelled the work.
pub(crate) async fn mark_aborted_turn(session: &Arc<dyn PiSession>) {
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

/// Handle `/abort` when the conversation actor is idle. Active aborts stay in the actor.
pub async fn abort_handler(bot: &Client, msg: &Message) -> crate::error::Result<()> {
    transport::send_in(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg),
        "Nothing to abort.",
    )
    .await?;
    Ok(())
}

/// Teloxide endpoint: handle /retry command.
pub async fn retry_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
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

    let result = process_prompt(bot, msg, state, &key, &last, prompt_gate).await;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_answer_delivery_suppresses_full_fallback() {
        assert!(AnswerDelivery::Complete.suppresses_fallback());
        assert!(AnswerDelivery::Incomplete.suppresses_fallback());
        assert!(!AnswerDelivery::NotDelivered.suppresses_fallback());
    }

    #[test]
    fn missing_telegram_file_path_is_an_error() {
        assert!(telegram_file_url("test-token", None).is_err());
    }

    #[test]
    fn telegram_file_url_uses_returned_path() {
        assert_eq!(
            telegram_file_url("test-token", Some("dir/file.ogg".to_string()))
                .expect("Telegram file URL"),
            "https://api.telegram.org/file/bottest-token/dir/file.ogg"
        );
    }

    #[test]
    fn status_activity_refreshes_only_on_llm_events() {
        assert!(status_activity_event(&PiEvent::TurnStart));
        assert!(status_activity_event(&PiEvent::Usage {
            tokens_in: 1,
            tokens_out: 1,
            cost: 0.0,
            model: String::new(),
        }));
        assert!(!status_activity_event(&PiEvent::ToolStart {
            tool_name: "bash".to_string(),
            tool_call_id: "call".to_string(),
            summary: None,
        }));
        assert!(!status_activity_event(&PiEvent::TurnEnd {
            text: String::new(),
        }));
    }

    #[test]
    fn tracked_reaction_is_cleared_once() {
        smol::block_on(async {
            let chat_state = BotChatState::new();
            let key = state::chat_key(10, Some(20));
            chat_state.track_reaction(&key, 10, 42).await;
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));

            for _ in 0..2 {
                let calls = calls.clone();
                clear_tracked_reaction_with(&chat_state, &key, move |target| {
                    calls.lock().expect("call log").push(target);
                    async { Ok::<(), String>(()) }
                })
                .await;
            }

            assert_eq!(*calls.lock().expect("call log"), vec![(10, 42)]);
        });
    }

    #[test]
    fn answer_events_separate_turns_around_tool_calls() {
        let mut pending = TurnBuffer::default();
        let events = vec![
            PiEvent::TurnStart,
            PiEvent::TextDelta {
                delta: "first ".to_string(),
            },
            PiEvent::TextDelta {
                delta: "answer".to_string(),
            },
            PiEvent::ToolStart {
                tool_name: "bash".to_string(),
                tool_call_id: "call-1".to_string(),
                summary: Some("cargo test".to_string()),
            },
            PiEvent::ToolOutput {
                tool_call_id: "call-1".to_string(),
                output: "ok".to_string(),
                is_error: false,
            },
            PiEvent::ToolEnd {
                tool_call_id: "call-1".to_string(),
                is_error: Some(false),
                duration_ms: Some(10),
            },
            PiEvent::TurnEnd {
                text: String::new(),
            },
            PiEvent::TurnStart,
            PiEvent::TextDelta {
                delta: "second answer".to_string(),
            },
            PiEvent::TurnEnd {
                text: "final second answer".to_string(),
            },
        ];

        let mut answers = Vec::new();
        for event in events {
            match apply_turn_event(&mut pending, event) {
                Ok(Some(text)) => answers.push(text),
                Ok(None) => {}
                Err(event) => assert!(matches!(
                    event,
                    PiEvent::ToolStart { .. }
                        | PiEvent::ToolOutput { .. }
                        | PiEvent::ToolEnd { .. }
                )),
            }
        }

        assert_eq!(
            answers,
            vec!["first answer".to_string(), "final second answer".to_string()]
        );
        assert_eq!(pending.take_partial(), "");
    }
}
