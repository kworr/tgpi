use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::tg;
use crate::bot::transport;

/// /new — Create a new Pi session for this chat
pub async fn cmd_new(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    state.sessions.remove(&ctx).await;
    // /new must not resume the stored session, so forget the old path first.
    state
        .store
        .update(&key, |chat| chat.session_path = None)
        .await;
    match state.sessions.get_or_create(&ctx).await {
        Ok(session) => {
            let info = session.info();
            // The new session replaces the old status message: /new posts the fresh
            // status line itself instead of a separate "New Session created" reply.
            let posted = crate::bot::status::reset(
                bot,
                state,
                &key,
                tg::chat_id(msg),
                tg::thread_id(msg),
                &info.session_path,
            )
            .await;
            if posted.is_none() {
                // Without a posted status message (feature off, or Telegram refused it),
                // /new still has to confirm itself.
                state
                    .store
                    .update(&key, |chat| {
                        chat.session_path = Some(info.session_path.clone())
                    })
                    .await;
                transport::send_in_html(
                    bot,
                    tg::chat_id(msg),
                    tg::thread_id(msg),
                    format!(
                        "✅ New session created.\nWorkspace: <code>{}</code>",
                        info.workspace.display()
                    ),
                )
                .await?;
            }
        }
        Err(e) => {
            transport::send_in_html(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                crate::format::preformatted(&format!("❌ Failed to create session: {e}")),
            )
            .await?;
        }
    }

    Ok(())
}

/// /sessions — List all sessions
pub async fn cmd_sessions(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let sessions = state.sessions.list().await;

    if sessions.is_empty() {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "No active sessions.",
        )
        .await?;
        return Ok(());
    }

    let mut text = String::from("<b>Active Sessions:</b>\n\n");
    for (i, info) in sessions.iter().enumerate() {
        text.push_str(&format!(
            "{}. <code>{}</code> — {}\n",
            i + 1,
            info.session_id,
            info.workspace.display(),
        ));
    }

    transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text).await?;

    Ok(())
}

/// /handback — Resume session in terminal
pub async fn cmd_handback(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            transport::send_in_html(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                crate::format::preformatted(&format!("❌ Session error: {e}")),
            )
            .await?;
            return Ok(());
        }
    };

    let info = session.info();

    let text = format!(
        "🔄 To resume this session in your terminal:\n\n\
         <code>PI_SESSION_PATH={} pi</code>\n\n\
         Or use <code>/handoff</code> from the Pi CLI.",
        info.session_path.display(),
    );

    transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text).await?;

    Ok(())
}
