use std::sync::Arc;

use tgbot::api::Client;
use tgbot::types::Message;

use super::BotUpdate;
use super::super::handler::HandlerState;
use super::super::temp_file::TempFile;
use super::super::{handler, state, tg, transport};
use crate::error::{Result, TgpiError};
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
        _ => Err(TgpiError::InvalidMessage(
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
    let text = tg::text(message).ok_or_else(|| {
        TgpiError::InvalidMessage("steering text message has no text".to_string())
    })?;
    transport::send_typing(bot, tg::chat_id(message), tg::thread_id(message))
        .await
        .ok();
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
    let file_id = tg::image_file_id(message).ok_or_else(|| {
        TgpiError::InvalidMessage("steering image message has no file".to_string())
    })?;
    let bytes = handler::download_telegram_file(bot, state, file_id).await?;
    let temp_file = TempFile::new("photo", "jpg");
    let path = temp_file.path().to_path_buf();
    let result = async {
        temp_file.write(&bytes).await?;
        transport::send_typing(bot, tg::chat_id(message), tg::thread_id(message))
            .await
            .ok();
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
    let file_id = tg::voice_file_id(message).ok_or_else(|| {
        TgpiError::InvalidMessage("steering voice message has no file".to_string())
    })?;
    let bytes = handler::download_telegram_file(bot, state, file_id).await?;
    let temp_file = TempFile::new("voice", "ogg");
    let transcript = async {
        temp_file.write(&bytes).await?;
        crate::voice::transcribe(temp_file.path()).await
    }
    .await;
    drop(temp_file);
    let transcript = transcript?;
    transport::send_typing(bot, tg::chat_id(message), tg::thread_id(message))
        .await
        .ok();
    remember_prompt(state, message, &transcript.text).await;
    session.steer(&transcript.text, &[]).await
}

async fn remember_prompt(state: &HandlerState, message: &Message, prompt: &str) {
    let key = state::chat_key(tg::chat_id(message), tg::thread_id(message));
    state.chat_state.record_prompt(&key, prompt).await;
}
