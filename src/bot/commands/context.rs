use stacked_errors::StackableErr;
use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::tg;
use crate::bot::transport;

/// /context — Show context window usage
pub async fn cmd_context(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            transport::send_error(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                &format!("❌ Session error: {e}"),
            )
            .await
            .stack()?;
            return Ok(());
        }
    };

    let stats = session.stats().await;

    let text = format!(
        "📊 <b>Context Window Usage</b>\n\n\
         Session: <code>{}</code>\n\
         Messages: {}\n\
         Tokens: {} in / {} out",
        stats.session_id, stats.total_messages, stats.tokens_in, stats.tokens_out,
    );

    transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text)
        .await
        .stack()?;

    Ok(())
}
