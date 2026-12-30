use stacked_errors::StackableErr;
use std::path::Path;
use std::sync::Arc;

use log::{error, info, warn};
use smol::channel as mpsc;

use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::outbox::{Outbox, StatusRequest};
use crate::bot::picker::PickerCache;
use crate::bot::state::{self, BotChatState, ChatKey};
use crate::bot::temp_file::TempFile;
use crate::bot::tg;
use crate::bot::tool_state::{self, ToolStateGuard, ToolStateStore};
use crate::bot::transport::{ChatId, ThreadId};
use crate::bot::turn::{TurnPrinter, TurnUpdate};
use crate::config::TgpiConfig;
use crate::error::{Result, fail, to_friendly_error};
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
    /// Typed per-conversation Telegram output queue.
    pub outbox: Outbox,
    /// This bot's own username from `getMe`, used to ignore commands addressed
    /// to another bot in a shared chat. `None` when `getMe` failed at startup.
    pub bot_username: Option<String>,
    /// Whether Telegram reports private-chat topic mode enabled for this bot.
    pub private_topics_enabled: bool,
}

impl HandlerState {
    /// Resolve the Telegram thread for a message, honoring private topic mode.
    pub fn thread_id(&self, msg: &Message) -> Option<ThreadId> {
        tg::thread_id(msg, self.private_topics_enabled)
    }
}

/// Post an error into its originating thread first, then write the same
/// stacked_errors report to the log.
pub(crate) async fn report_error(
    outbox: &Outbox,
    bot: &Client,
    chat_id: ChatId,
    thread: Option<ThreadId>,
    err: &stacked_errors::Error,
) -> Result<()> {
    let text = format!("❌ {}", to_friendly_error(err));
    outbox.send_error(bot, chat_id, thread, text.clone());
    error!("{text}");
    Ok(())
}

/// Send a typing indicator without failing the turn if Telegram rejects it.
pub(crate) async fn send_typing_best_effort(
    outbox: &Outbox,
    bot: &Client,
    chat_id: ChatId,
    thread: Option<ThreadId>,
) {
    outbox.typing(bot, chat_id, thread);
}

/// Teloxide endpoint: handle plain text messages (not commands).
pub async fn text_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> Result<()> {
    let Some(text) = tg::text(msg) else {
        return Ok(());
    };
    let key = state::chat_key(tg::chat_id(msg), state.thread_id(msg));

    let prompt_text = text.to_string();
    info!(
        "received text prompt: chat_key={} prompt_len={}",
        key,
        prompt_text.len()
    );

    state.chat_state.record_prompt(&key, &prompt_text).await;
    send_typing_best_effort(&state.outbox, bot, tg::chat_id(msg), state.thread_id(msg)).await;

    if let Err(e) = process_prompt(bot, msg, state, &key, &prompt_text, prompt_gate).await {
        report_error(&state.outbox, bot, tg::chat_id(msg), state.thread_id(msg), &e).await?;
    }

    Ok(())
}

/// Download a URL with retry and exponential backoff.
async fn download_with_retry(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    const BASE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
    download_with_retry_after(client, url, BASE_DELAY).await
}

async fn download_with_retry_after(
    client: &reqwest::Client,
    url: &str,
    base_delay: std::time::Duration,
) -> Result<Vec<u8>> {
    const MAX_RETRIES: u32 = 3;

    let mut last_err = None;
    for attempt in 0..MAX_RETRIES {
        match client.get(url).send().await {
            Ok(resp) => match resp.bytes().await {
                Ok(b) => return Ok(b.to_vec()),
                Err(e) => {
                    last_err = Some(stacked_errors::Error::from_err(e));
                }
            },
            Err(e) => {
                last_err = Some(stacked_errors::Error::from_err(e.without_url()));
            }
        }

        if attempt < MAX_RETRIES - 1 {
            let delay = base_delay * (attempt + 1);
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

/// Remove a secret from text that is shown to a user or written to logs.
fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "[REDACTED]")
}

fn telegram_file_url(bot_token: &str, path: Option<String>) -> Result<String> {
    let path = path
        .ok_or_else(|| crate::error::fail("GetFile returned no file path"))
        .stack()?;
    Ok(format!(
        "https://api.telegram.org/file/bot{bot_token}/{path}"
    ))
}

pub(crate) async fn download_telegram_file(
    bot: &Client,
    state: &HandlerState,
    file_id: &str,
) -> Result<Vec<u8>> {
    let file_path = state.outbox.get_file_path(bot, file_id).await?;
    let url = telegram_file_url(&state.config.telegram_bot_token, file_path)?;
    download_with_retry(&state.http, &url).await
}

/// Teloxide endpoint: handle voice/audio messages.
pub async fn voice_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> Result<()> {
    let key = state::chat_key(tg::chat_id(msg), state.thread_id(msg));
    let chat_id = tg::chat_id(msg);
    let thread_id = state.thread_id(msg);

    let progress = state.outbox.voice_progress_start(
        bot,
        chat_id,
        thread_id,
        "🎙️ Downloading voice message...",
    );

    // Download the voice/audio file
    let file_id = if let Some(id) = tg::voice_file_id(msg) {
        id.to_string()
    } else {
        state
            .outbox
            .voice_progress_finish(bot, chat_id, progress, "❌ No voice data found.");
        return Ok(());
    };

    // Download from Telegram
    let temp_file = TempFile::new("voice", "ogg");
    let ogg_path = temp_file.path().to_path_buf();
    let resp = match download_telegram_file(bot, state, &file_id).await {
        Ok(b) => b,
        Err(e) => {
            let text = redact_secret(
                &format!("❌ Download failed: {e}"),
                &state.config.telegram_bot_token,
            );
            state
                .outbox
                .voice_progress_finish(bot, chat_id, progress, text.clone());
            error!("{text}");
            return Ok(());
        }
    };
    if let Err(e) = temp_file.write(&resp).await {
        let text = format!("❌ File write failed: {e}");
        state
            .outbox
            .voice_progress_finish(bot, chat_id, progress, text.clone());
        error!("{text}");
        return Ok(());
    }

    info!("voice file downloaded: path={}", ogg_path.display());

    // Transcribe
    state
        .outbox
        .voice_progress_edit(bot, chat_id, progress, "🎙️ Transcribing...");

    match crate::voice::transcribe(&ogg_path, state.config.as_ref()).await {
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
            state.outbox.voice_progress_finish(
                bot,
                chat_id,
                progress,
                format!("🎙️ <b>Transcribed:</b>\n{}", escape_html(&preview)),
            );

            // Now process the transcript as a prompt
            state.chat_state.record_prompt(&key, &transcript.text).await;
            send_typing_best_effort(&state.outbox, bot, chat_id, thread_id).await;

            if let Err(e) =
                process_prompt(bot, msg, state, &key, &transcript.text, prompt_gate).await
            {
                report_error(&state.outbox, bot, chat_id, thread_id, &e).await?;
            }
        }
        Err(e) => {
            let text = format!("❌ Transcription failed: {e}");
            state
                .outbox
                .voice_progress_finish(bot, chat_id, progress, text.clone());
            error!("{text}");
        }
    }

    Ok(())
}

/// Teloxide endpoint: handle photo/document messages.
pub async fn photo_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> Result<()> {
    let key = state::chat_key(tg::chat_id(msg), state.thread_id(msg));

    react(bot, msg, state, &key, SEEN).await;

    // Get the caption as prompt text, or use a default
    let caption = tg::caption(msg)
        .unwrap_or("What's in this image?")
        .to_string();

    // Download the image (largest photo size, or the document)
    let Some(file_id) = tg::image_file_id(msg).map(str::to_string) else {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "❌ No image found.",
        );
        return Ok(());
    };

    let chat_id = tg::chat_id(msg);
    let thread_id = state.thread_id(msg);
    let (update_tx, update_rx) = mpsc::unbounded::<TurnUpdate>();
    send_update(
        &update_tx,
        TurnUpdate::Photo {
            id: "photo".to_string(),
            file_id: file_id.clone(),
        },
    );

    let printer_bot = bot.clone();
    let printer_outbox = state.outbox.clone();
    let verbosity = state.config.tool_verbosity;
    let printer = async move {
        TurnPrinter::new(printer_bot, printer_outbox, chat_id, thread_id, verbosity)
            .run(update_rx)
            .await
    };

    let temp_file = TempFile::new("photo", "jpg");
    let img_path = temp_file.path().to_path_buf();
    let work_bot = bot.clone();
    let work_state = state.clone();
    let work_key = key.clone();
    let work_caption = caption.clone();
    let work_file_id = file_id.clone();
    let work_gate = prompt_gate.clone();
    let work = async move {
        let resp = match download_telegram_file(&work_bot, &work_state, &work_file_id).await {
            Ok(bytes) => bytes,
            Err(e) => {
                let text = redact_secret(
                    &format!("Download failed: {e}"),
                    &work_state.config.telegram_bot_token,
                );
                send_update(&update_tx, TurnUpdate::Error(text.clone()));
                send_update(
                    &update_tx,
                    TurnUpdate::Finish {
                        fallback_text: String::new(),
                    },
                );
                return (None, Some(text));
            }
        };
        if let Err(e) = temp_file.write(&resp).await {
            let text = format!("File write failed: {e}");
            send_update(&update_tx, TurnUpdate::Error(text.clone()));
            send_update(
                &update_tx,
                TurnUpdate::Finish {
                    fallback_text: String::new(),
                },
            );
            return (None, Some(text));
        }
        info!("photo file downloaded: path={}", img_path.display());

        work_state
            .chat_state
            .record_prompt(&work_key, &work_caption)
            .await;
        send_typing_best_effort(&work_state.outbox, &work_bot, chat_id, thread_id).await;

        let ctx = state::chat_key_to_context(&work_key);
        let session = match work_state.sessions.get_or_create(&ctx).await {
            Ok(session) => session,
            Err(e) => {
                let text = format!("Session error: {e}");
                send_update(&update_tx, TurnUpdate::Error(text.clone()));
                send_update(
                    &update_tx,
                    TurnUpdate::Finish {
                        fallback_text: String::new(),
                    },
                );
                return (None, Some(text));
            }
        };

        let info = session.info();
        work_state.outbox.ensure_status(
            &work_bot,
            StatusRequest::new(
                &work_state.config,
                &work_state.store,
                &work_key,
                chat_id,
                thread_id,
                &info.session_path,
            ),
            true,
        );

        let result = smol::future::or(
            async {
                Some(
                    session
                        .prompt_with_images_gated(
                            &work_caption,
                            std::slice::from_ref(&img_path),
                            &work_gate,
                        )
                        .await,
                )
            },
            async {
                update_tx.closed().await;
                None
            },
        )
        .await;
        let result = match result {
            Some(result) => result,
            None => {
                warn!("turn printer stopped; aborting image prompt");
                if let Err(error) = session.abort().await {
                    warn!("failed to abort image prompt after printer error: {error}");
                }
                Err(fail("turn printer stopped"))
            }
        };

        let mut work_error = None;
        match result {
            Ok(response) => {
                if !response.text.trim().is_empty() {
                    send_update(&update_tx, TurnUpdate::Text(response.text));
                }
            }
            Err(e) => {
                let text = to_friendly_error(&e);
                send_update(&update_tx, TurnUpdate::Error(text.clone()));
                work_error = Some(text);
            }
        }
        send_update(
            &update_tx,
            TurnUpdate::Finish {
                fallback_text: String::new(),
            },
        );
        (Some(session), work_error)
    };

    let ((work_result, work_error), printer_result) = smol::future::zip(work, printer).await;
    let printer_result = match printer_result {
        Ok(()) => Ok(()),
        Err(error) => report_error(&state.outbox, bot, chat_id, thread_id, &error).await,
    };
    if let Some(session) = work_result {
        finish_turn(bot, state, &key, chat_id, thread_id, &session).await;
    }
    if let Some(text) = work_error {
        error!("failed to process image prompt: {text}");
    }
    printer_result?;

    Ok(())
}

/// Reaction on a prompt while its turn runs.
const SEEN: &str = "👀";

/// React to a prompt and retain its identity for every cleanup path.
async fn react(bot: &Client, msg: &Message, state: &HandlerState, key: &ChatKey, emoji: &str) {
    let chat_id = tg::chat_id(msg);
    state.chat_state.track_reaction(key, chat_id, msg.id).await;
    state.outbox.react(bot, chat_id, msg.id, emoji);
}

/// Overall time budget for best-effort reaction cleanup during shutdown and recovery.
#[cfg(test)]
const REACTION_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Remove a tracked reaction after normal work, actor stop, or Router recovery.
pub(crate) async fn clear_tracked_reaction(
    outbox: &Outbox,
    bot: &Client,
    chat_state: &BotChatState,
    key: &ChatKey,
) {
    if let Some((chat_id, message_id)) = chat_state.take_reaction(key).await {
        outbox.clear_reaction(bot, chat_id, message_id);
    }
}

#[cfg(test)]
async fn clear_tracked_reaction_with<F, Fut>(chat_state: &BotChatState, key: &ChatKey, clear: F)
where
    F: FnOnce((i64, i64)) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    clear_tracked_reaction_with_timeout(chat_state, key, REACTION_CLEANUP_TIMEOUT, clear).await;
}

#[cfg(test)]
async fn clear_tracked_reaction_with_timeout<F, Fut>(
    chat_state: &BotChatState,
    key: &ChatKey,
    timeout: std::time::Duration,
    clear: F,
) where
    F: FnOnce((i64, i64)) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let Some(target) = chat_state.take_reaction(key).await else {
        return;
    };
    let result = smol::future::or(
        async { Some(clear(target).await) },
        async {
            smol::Timer::after(timeout).await;
            None
        },
    )
    .await;
    match result {
        Some(Ok(())) => {}
        Some(Err(error)) => warn!(
            "failed to clear tracked reaction: key={key} chat_id={} message_id={} error={error}",
            target.0, target.1
        ),
        None => warn!(
            "failed to clear tracked reaction: key={key} chat_id={} message_id={} error=timed out after {:?}",
            target.0, target.1, timeout
        ),
    }
}

/// Whether an event marks LLM activity and refreshes counters mid-run.
fn status_activity_event(event: &PiEvent) -> bool {
    matches!(event, PiEvent::TurnStart | PiEvent::Usage { .. })
}

enum TurnEventOutcome {
    Consumed,
    Answer(String),
    Other(PiEvent),
}

/// Apply an answer lifecycle event, or return an unrelated event to the caller.
fn apply_turn_event(pending: &mut TurnBuffer, event: PiEvent) -> TurnEventOutcome {
    match event {
        PiEvent::TurnStart => {
            pending.start();
            TurnEventOutcome::Consumed
        }
        PiEvent::TextDelta { delta } => {
            pending.push_delta(&delta);
            TurnEventOutcome::Consumed
        }
        PiEvent::TurnEnd { text } => {
            pending.set_final_text(Some(text));
            TurnEventOutcome::Answer(pending.finish())
        }
        event => TurnEventOutcome::Other(event),
    }
}

fn send_update(tx: &mpsc::Sender<TurnUpdate>, update: TurnUpdate) {
    if tx.try_send(update).is_err() {
        warn!("turn update dropped: printer stopped");
    }
}

fn flush_thinking(tx: &mpsc::Sender<TurnUpdate>, buffer: &mut String) {
    let text = std::mem::take(buffer);
    if !text.trim().is_empty() {
        send_update(tx, TurnUpdate::Thinking(text));
    }
}

/// Process a text prompt through the Pi session with streaming.
async fn process_prompt(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    key: &ChatKey,
    prompt: &str,
    prompt_gate: Arc<PromptGate>,
) -> Result<()> {
    let ctx = state::chat_key_to_context(key);
    react(bot, msg, state, key, SEEN).await;
    let session = state.sessions.get_or_create(&ctx).await?;

    // The pinned status message mirrors pi's status line for this chat.
    let info = session.info();
    let chat_id = tg::chat_id(msg);
    let thread_id = state.thread_id(msg);
    state.outbox.ensure_status(
        bot,
        StatusRequest::new(
            &state.config,
            &state.store,
            key,
            chat_id,
            thread_id,
            &info.session_path,
        ),
        true,
    );

    let (update_tx, update_rx) = mpsc::unbounded::<TurnUpdate>();
    let printer_bot = bot.clone();
    let printer_outbox = state.outbox.clone();
    let verbosity = state.config.tool_verbosity;
    let printer = async move {
        TurnPrinter::new(printer_bot, printer_outbox, chat_id, thread_id, verbosity)
            .run(update_rx)
            .await
    };

    let session_bot = bot.clone();
    let status_state = state.clone();
    let status_path = info.session_path.clone();
    let chat_key = key.clone();
    let session_for_prompt = session.clone();
    let prompt_owned = prompt.to_string();
    let session_task = async move {
        let (tx, rx) = mpsc::unbounded::<PiEvent>();
        let forward_tx = update_tx.clone();
        let abort_session = session_for_prompt.clone();
        let forward = async move {
            // Each Pi turn owns one answer buffer; its text joins the turn transcript.
            let mut pending = TurnBuffer::default();
            let mut thinking = String::new();
            let mut tools = ToolStateGuard::new(status_state.tool_state.clone(), &chat_key);

            loop {
                let received = smol::future::or(async { Some(rx.recv().await) }, async {
                    forward_tx.closed().await;
                    None
                })
                .await;
                let Some(event) = received else {
                    warn!("turn printer stopped; aborting prompt");
                    if let Err(error) = abort_session.abort().await {
                        warn!("failed to abort prompt after printer error: {error}");
                    }
                    break;
                };
                let Ok(event) = event else {
                    break;
                };
                if status_activity_event(&event) {
                    status_state.outbox.refresh_status(
                        &session_bot,
                        StatusRequest::new(
                            &status_state.config,
                            &status_state.store,
                            &chat_key,
                            chat_id,
                            None,
                            &status_path,
                        ),
                        true,
                    );
                }
                if matches!(&event, PiEvent::TextDelta { .. }) {
                    // Text closes a reasoning block that came without an end event.
                    flush_thinking(&forward_tx, &mut thinking);
                }
                let event = match apply_turn_event(&mut pending, event) {
                    TurnEventOutcome::Consumed => continue,
                    TurnEventOutcome::Answer(text) => {
                        flush_thinking(&forward_tx, &mut thinking);
                        if !text.trim().is_empty() {
                            send_update(&forward_tx, TurnUpdate::Text(text));
                        }
                        continue;
                    }
                    TurnEventOutcome::Other(event) => event,
                };
                match event {
                    PiEvent::ThinkingDelta { delta } => {
                        thinking.push_str(&delta);
                    }
                    PiEvent::ThinkingEnd => {
                        flush_thinking(&forward_tx, &mut thinking);
                    }
                    PiEvent::ToolStart {
                        tool_name,
                        tool_call_id,
                        summary,
                    } => {
                        flush_thinking(&forward_tx, &mut thinking);
                        // The execution start enriches the same call with full arguments.
                        tool_state::start(
                            &mut tools,
                            tool_call_id.clone(),
                            tool_name.clone(),
                            summary.clone(),
                        );
                        send_update(
                            &forward_tx,
                            TurnUpdate::ToolStart {
                                id: tool_call_id,
                                name: tool_name,
                                summary,
                            },
                        );
                    }
                    PiEvent::ToolEnd {
                        tool_call_id,
                        is_error,
                        duration_ms,
                    } => {
                        // A verdict only comes from the execution event; the streaming one
                        // closes the same call without one.
                        if is_error.is_none() {
                            continue;
                        }
                        if let Some(tool) = tools.get_mut(&tool_call_id) {
                            tool.call.is_error = is_error;
                            tool.call.duration_ms = duration_ms;
                        }
                        send_update(
                            &forward_tx,
                            TurnUpdate::ToolEnd {
                                id: tool_call_id.clone(),
                                is_error,
                                duration_ms,
                            },
                        );
                        tool_state::finish(&mut tools, &tool_call_id, true);
                    }
                    PiEvent::ToolOutput {
                        tool_call_id,
                        output,
                        ..
                    } => {
                        tool_state::output(&mut tools, &tool_call_id, &output);
                        send_update(
                            &forward_tx,
                            TurnUpdate::ToolOutput {
                                id: tool_call_id,
                                output,
                            },
                        );
                    }
                    PiEvent::Usage { .. } => {
                        // Could store this for /context command
                    }
                    PiEvent::Steer => {
                        flush_thinking(&forward_tx, &mut thinking);
                        send_update(&forward_tx, TurnUpdate::Steer);
                    }
                    PiEvent::TurnStart | PiEvent::TextDelta { .. } | PiEvent::TurnEnd { .. } => {
                        unreachable!("answer events are handled before tool dispatch");
                    }
                    PiEvent::Error { message } => {
                        flush_thinking(&forward_tx, &mut thinking);
                        let pending_text = pending.take_partial();
                        if !pending_text.trim().is_empty() {
                            send_update(&forward_tx, TurnUpdate::Text(pending_text));
                        }
                        send_update(&forward_tx, TurnUpdate::Error(message));
                    }
                }
            }

            if forward_tx.is_closed() {
                return;
            }
            // The channel closed: keep whatever text and reasoning are left for the close.
            flush_thinking(&forward_tx, &mut thinking);
            let pending_text = pending.take_partial();
            if !pending_text.trim().is_empty() {
                send_update(&forward_tx, TurnUpdate::Text(pending_text));
            }
        };

        let (result, ()) = smol::future::zip(
            session_for_prompt.prompt_streaming_gated(&prompt_owned, tx, &prompt_gate),
            forward,
        )
        .await;
        match result {
            Ok(response) => {
                send_update(
                    &update_tx,
                    TurnUpdate::Finish {
                        fallback_text: response.text,
                    },
                );
                None
            }
            Err(e) => {
                send_update(&update_tx, TurnUpdate::Error(to_friendly_error(&e)));
                send_update(
                    &update_tx,
                    TurnUpdate::Finish {
                        fallback_text: String::new(),
                    },
                );
                Some(e)
            }
        }
    };

    // Prompt production and Telegram printing run as two concurrent tasks.
    let (prompt_error, printer_result) = smol::future::zip(session_task, printer).await;

    let printer_result = match printer_result {
        Ok(()) => Ok(()),
        Err(error) => report_error(&state.outbox, bot, chat_id, thread_id, &error).await,
    };

    // The turn is over: compact a large context and bring the status line up to date.
    finish_turn(bot, state, key, chat_id, thread_id, &session).await;

    if let Some(error) = prompt_error {
        error!("failed to process prompt: {}", to_friendly_error(&error));
    }
    printer_result?;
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
) {
    let info = session.info();
    let session_path = info.session_path.as_path();
    name_session(session_path).await;
    if let Err(error) = session.compact_if_large().await {
        warn!("automatic compaction failed: error={error}");
    }
    state.outbox.refresh_status(
        bot,
        StatusRequest::new(
            &state.config,
            &state.store,
            key,
            chat,
            thread,
            session_path,
        ),
        false,
    );
    state.outbox.sync_topic(
        bot,
        StatusRequest::new(
            &state.config,
            &state.store,
            key,
            chat,
            thread,
            session_path,
        ),
    );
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
pub async fn abort_handler(state: &HandlerState, bot: &Client, msg: &Message) -> Result<()> {
    state.outbox.send_in(
        bot,
        tg::chat_id(msg),
        state.thread_id(msg),
        "Nothing to abort.",
    );
    Ok(())
}

/// Teloxide endpoint: handle /retry command.
pub async fn retry_handler(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> Result<()> {
    let key = state::chat_key(tg::chat_id(msg), state.thread_id(msg));

    let Some(last) = state.chat_state.last_prompt(&key).await else {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "No previous prompt to retry.",
        );
        return Ok(());
    };

    info!("retrying last prompt: chat_key={}", key);

    if let Err(e) = process_prompt(bot, msg, state, &key, &last, prompt_gate).await {
        report_error(&state.outbox, bot, tg::chat_id(msg), state.thread_id(msg), &e).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn download_send_error_does_not_include_bot_token_url() {
        smol::block_on(async_compat::Compat::new(async {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let address = listener.local_addr().expect("address");
            drop(listener);
            let token = "123:secret-token";
            let url = format!("http://{address}/file/bot{token}/voice.ogg");
            let client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client");
            let error = download_with_retry_after(
                &client,
                &url,
                std::time::Duration::ZERO,
            )
            .await
            .expect_err("closed port must fail");
            let text = error.to_string();
            assert!(!text.contains(token), "token leaked: {text}");
            assert!(!text.contains(&address.to_string()), "url leaked: {text}");
        }));
    }

    #[test]
    fn redaction_removes_the_bot_token() {
        let text = redact_secret(
            "Download failed: error sending request for url (https://api.telegram.org/file/bot123:secret/voice.ogg)",
            "123:secret",
        );
        assert_eq!(
            text,
            "Download failed: error sending request for url (https://api.telegram.org/file/bot[REDACTED]/voice.ogg)"
        );
        assert_eq!(redact_secret("plain", ""), "plain");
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
                    async { Ok::<(), stacked_errors::Error>(()) }
                })
                .await;
            }

            assert_eq!(*calls.lock().expect("call log"), vec![(10, 42)]);
        });
    }

    #[test]
    fn tracked_reaction_cleanup_times_out() {
        smol::block_on(async {
            let chat_state = BotChatState::new();
            let key = state::chat_key(10, Some(20));
            chat_state.track_reaction(&key, 10, 42).await;
            let started = std::time::Instant::now();

            clear_tracked_reaction_with_timeout(
                &chat_state,
                &key,
                std::time::Duration::from_millis(20),
                |_| async {
                    smol::Timer::after(std::time::Duration::from_secs(60)).await;
                    Ok::<(), stacked_errors::Error>(())
                },
            )
            .await;

            assert!(started.elapsed() < std::time::Duration::from_secs(1));
            assert!(chat_state.take_reaction(&key).await.is_none());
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
                TurnEventOutcome::Answer(text) => answers.push(text),
                TurnEventOutcome::Consumed => {}
                TurnEventOutcome::Other(event) => assert!(matches!(
                    event,
                    PiEvent::ToolStart { .. }
                        | PiEvent::ToolOutput { .. }
                        | PiEvent::ToolEnd { .. }
                )),
            }
        }

        assert_eq!(
            answers,
            vec![
                "first answer".to_string(),
                "final second answer".to_string()
            ]
        );
        assert_eq!(pending.take_partial(), "");
    }
}
