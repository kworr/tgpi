use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::status as status_message;
use crate::bot::{tg, transport};

/// /status — Post or refresh this chat's pinned status message.
pub async fn cmd_status(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = state.sessions.get_or_create(&ctx).await?;
    let info = session.info();

    let message_id = status_message::ensure(
        bot,
        state,
        &key,
        tg::chat_id(msg),
        tg::thread_id(msg),
        &info.session_path,
    )
    .await;

    let text = match message_id {
        Some(_) if state.config.status_pin => "✅ Status message updated and pinned.",
        Some(_) => "✅ Status message updated.",
        None => "⚠️ The status message is disabled in the config ([status] enabled = false).",
    };
    transport::send_in(bot, tg::chat_id(msg), tg::thread_id(msg), text).await?;

    Ok(())
}
