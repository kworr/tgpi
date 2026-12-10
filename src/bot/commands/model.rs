use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::tg;
use tgbot::types::{
    AnswerCallbackQuery, CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup,
};

use crate::bot::handler::HandlerState;
use crate::bot::transport;
use crate::pi::cli_session::CliSession;

/// /model — Show or switch the AI model with inline keyboard picker
pub async fn cmd_model(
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
                format!("❌ Session error: {e}"),
            )
            .await?;
            return Ok(());
        }
    };

    let info = session.info();
    let current_model = info.model.clone().unwrap_or_else(|| "default".to_string());

    // Try to list available models
    match CliSession::list_models().await {
        Ok(models) if !models.is_empty() => {
            let text = format!(
                "🤖 <b>Current model:</b> <code>{}</code>\n\nSelect a model to switch:\n",
                current_model
            );

            let mut keyboard_rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

            for (i, model) in models.iter().take(20).enumerate() {
                let label = if format!("{}/{}", model.provider, model.model) == current_model {
                    format!(
                        "✅ {}/{} ({})",
                        model.provider, model.model, model.context_window
                    )
                } else {
                    format!(
                        "{}/{} ({})",
                        model.provider, model.model, model.context_window
                    )
                };

                keyboard_rows.push(vec![InlineKeyboardButton::for_callback_data(
                    &label,
                    format!("model_{}", i),
                )]);
            }

            // Store models in state for callback handling
            state
                .set_model_list(tg::chat_id(msg), tg::thread_id(msg), models)
                .await;

            let keyboard = InlineKeyboardMarkup::from(keyboard_rows);

            transport::send_in_markup(bot, tg::chat_id(msg), tg::thread_id(msg), text, keyboard)
                .await?;
        }
        _ => {
            // Fallback: just show current model
            let text = match &info.model {
                Some(model) => format!(
                    "🤖 Current model: <code>{model}</code>\n\n\
                     Use <code>/model &lt;name&gt;</code> to switch.",
                ),
                None => "🤖 No model set (using default).\n\n\
                         Use <code>/model &lt;name&gt;</code> to set one."
                    .to_string(),
            };

            transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text).await?;
        }
    }

    Ok(())
}

/// Handle model selection callback queries.
pub async fn handle_model_callback(
    bot: &Client,
    query: &CallbackQuery,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let data = match &query.data {
        Some(d) => d.clone(),
        None => return Ok(()),
    };

    // Parse "model_<index>"
    let index: usize = match data.strip_prefix("model_").and_then(|s| s.parse().ok()) {
        Some(i) => i,
        None => return Ok(()),
    };

    let message = match query.message.as_ref() {
        Some(tgbot::types::MaybeInaccessibleMessage::Message(m)) => m.as_ref(),
        _ => return Ok(()),
    };

    let chat_id = tg::chat_id(message);
    let thread_id = tg::thread_id(message);

    // Get the model list from state
    let models = match state.get_model_list(chat_id, thread_id).await {
        Some(m) => m,
        None => {
            answer(bot, query, "❌ Model list expired. Use /model again.").await?;
            return Ok(());
        }
    };

    let model = match models.get(index) {
        Some(m) => m.clone(),
        None => {
            answer(bot, query, "❌ Invalid model selection.").await?;
            return Ok(());
        }
    };

    let key = crate::bot::state::chat_key(chat_id, thread_id);
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            answer(bot, query, &format!("❌ Session error: {e}")).await?;
            return Ok(());
        }
    };

    // Set the model
    let model_id = format!("{}/{}", model.provider, model.model);
    match session.set_model(&model_id).await {
        Ok(()) => {
            answer(bot, query, &format!("✅ Model switched to {model_id}")).await?;

            // Edit the original message to show the new selection
            let _ = transport::edit_text(
                bot,
                chat_id,
                message.id,
                &format!("🤖 <b>Model switched to:</b> <code>{model_id}</code>"),
            )
            .await;
        }
        Err(e) => {
            answer(bot, query, &format!("❌ Failed to switch model: {e}")).await?;
        }
    }

    Ok(())
}

/// Answer a callback query with a short toast text.
async fn answer(
    bot: &Client,
    query: &CallbackQuery,
    text: &str,
) -> Result<(), crate::error::TelePiError> {
    bot.execute(AnswerCallbackQuery::new(query.id.clone()).with_text(text))
        .await
        .map(|_: bool| ())
        .map_err(Into::into)
}
