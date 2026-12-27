use stacked_errors::StackableErr;
use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::tg;
use crate::bot::transport;

/// /clear — Create a fresh Pi session for the current forum topic.
pub async fn cmd_clear(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    match state.sessions.create_new(&ctx).await {
        Ok(session) => {
            let info = session.info();
            // The new session replaces the old status message: /clear posts the fresh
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
                // /clear still has to confirm itself.
                state
                    .store
                    .update(&key, |chat| {
                        chat.session_path = Some(info.session_path.clone())
                    })
                    .await?;
                transport::send_in_html(
                    bot,
                    tg::chat_id(msg),
                    tg::thread_id(msg),
                    format!(
                        "✅ New session created.\nWorkspace: <code>{}</code>",
                        info.workspace.display()
                    ),
                )
                .await
                .stack()?;
            }
        }
        Err(e) => {
            transport::send_error(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                &format!("❌ Failed to create session: {e}"),
            )
            .await
            .stack()?;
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
        .await
        .stack()?;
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

    transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text)
        .await
        .stack()?;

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

    let info = session.info();

    let text = format!(
        "🔄 To resume this session in your terminal:\n\n\
         <code>PI_SESSION_PATH={} pi</code>\n\n\
         Or use <code>/handoff</code> from the Pi CLI.",
        info.session_path.display(),
    );

    transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text)
        .await
        .stack()?;

    Ok(())
}
