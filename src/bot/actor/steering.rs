use stacked_errors::StackableErr;
use std::sync::Arc;

use tgbot::api::Client;
use tgbot::types::Message;

use super::super::handler::HandlerState;
use super::super::temp_file::TempFile;
use super::super::{handler, state, tg};
use super::BotUpdate;
use crate::error::{Result, fail};
use crate::pi::session::PiSession;

pub(super) async fn steer(
    bot: &Client,
    state: &HandlerState,
    update: &BotUpdate,
    session: Arc<dyn PiSession>,
) -> Result<()> {
    match update {
        BotUpdate::Text(message) => text(bot, state, message, session).await,
        BotUpdate::Photo(message) => photo(bot, state, message, session).await,
        BotUpdate::Voice(message) => voice(bot, state, message, session).await,
        _ => Err(fail(
            "only text, photo, and voice updates can be steered".to_string(),
        )),
    }
}

async fn text(
    bot: &Client,
    state: &HandlerState,
    message: &Message,
    session: Arc<dyn PiSession>,
) -> Result<()> {
    let text = tg::text(message)
        .ok_or_else(|| fail("steering text message has no text"))
        .stack()?;
    handler::send_typing_best_effort(&state.outbox, bot, tg::chat_id(message), state.thread_id(message)).await;
    remember_prompt(state, message, text).await;
    session.steer(text, &[]).await
}

async fn photo(
    bot: &Client,
    state: &HandlerState,
    message: &Message,
    session: Arc<dyn PiSession>,
) -> Result<()> {
    let caption = tg::caption(message).unwrap_or("What's in this image?");
    let file_id = tg::image_file_id(message)
        .ok_or_else(|| fail("steering image message has no file"))
        .stack()?;
    let bytes = handler::download_telegram_file(bot, state, file_id).await?;
    let temp_file = TempFile::new("photo", "jpg");
    let path = temp_file.path().to_path_buf();
    let result = async {
        temp_file.write(&bytes).await?;
        handler::send_typing_best_effort(&state.outbox, bot, tg::chat_id(message), state.thread_id(message)).await;
        remember_prompt(state, message, caption).await;
        session.steer(caption, std::slice::from_ref(&path)).await
    }
    .await;
    drop(temp_file);
    result
}

async fn voice(
    bot: &Client,
    state: &HandlerState,
    message: &Message,
    session: Arc<dyn PiSession>,
) -> Result<()> {
    let file_id = tg::voice_file_id(message)
        .ok_or_else(|| fail("steering voice message has no file"))
        .stack()?;
    let bytes = handler::download_telegram_file(bot, state, file_id).await?;
    let temp_file = TempFile::new("voice", "ogg");
    let transcript = async {
        temp_file.write(&bytes).await?;
        crate::voice::transcribe(temp_file.path(), state.config.as_ref()).await
    }
    .await;
    drop(temp_file);
    let transcript = transcript?;
    handler::send_typing_best_effort(&state.outbox, bot, tg::chat_id(message), state.thread_id(message)).await;
    remember_prompt(state, message, &transcript.text).await;
    session.steer(&transcript.text, &[]).await
}

async fn remember_prompt(state: &HandlerState, message: &Message, prompt: &str) {
    let key = state::chat_key(tg::chat_id(message), state.thread_id(message));
    state.chat_state.record_prompt(&key, prompt).await;
}
