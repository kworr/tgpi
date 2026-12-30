use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::tg;


/// /context — Show context window usage
pub async fn cmd_context(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), state.thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            state.outbox.send_error(
                bot,
                tg::chat_id(msg),
                state.thread_id(msg),
                format!("❌ Session error: {e}"),
            );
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

    state.outbox.send_in_html(
        bot,
        tg::chat_id(msg),
        state.thread_id(msg),
        text,
    );

    Ok(())
}
