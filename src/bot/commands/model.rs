//! `/model` — picker for the AI model, with a filter, ten models per page,
//! catalog refresh, and Back / Search / Next buttons.

use log::warn;
use tgbot::api::Client;
use tgbot::types::{
    AnswerCallbackQuery, CallbackQuery, ForceReply, InlineKeyboardMarkup, Message, ReplyMarkup,
    ReplyTo,
};

use crate::bot::handler::{HandlerState, ModelPicker};
use crate::bot::keyboard::{self, CB_PAGE, CB_PICK, CB_REFRESH, CB_SEARCH};
use crate::bot::tg;
use crate::bot::transport;
use crate::format::escape_html;
use crate::pi::cli_session::{CliSession, ModelInfo};

/// Search prompts kept valid at once; an older one is dropped from the list.
const MAX_SEARCH_PROMPTS: usize = 3;

/// /model [filter] — show the model picker, filtered by `filter`.
pub async fn cmd_model(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let chat_id = tg::chat_id(msg);
    let thread_id = tg::thread_id(msg);
    let key = crate::bot::state::chat_key(chat_id, thread_id);
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            transport::send_in_html(bot, chat_id, thread_id, format!("❌ Session error: {e}"))
                .await?;
            return Ok(());
        }
    };
    let current = session
        .info()
        .model
        .clone()
        .unwrap_or_else(|| "default".to_string());

    let filter = command_filter(tg::text(msg).unwrap_or_default());

    let models = match CliSession::list_models().await {
        Ok(models) if !models.is_empty() => models,
        Ok(_) => {
            transport::send_in_html(
                bot,
                chat_id,
                thread_id,
                "🤖 <code>pi --list-models</code> reported no models.".to_string(),
            )
            .await?;
            return Ok(());
        }
        Err(e) => {
            // Without the list the picker cannot work; still show what is set.
            transport::send_in_html(
                bot,
                chat_id,
                thread_id,
                format!(
                    "🤖 <b>Current model:</b> <code>{}</code>\n\n\
                     Could not list models: {}\n\n\
                     Use <code>/model &lt;name&gt;</code> to switch.",
                    escape_html(&current),
                    escape_html(&e.to_string()),
                ),
            )
            .await?;
            return Ok(());
        }
    };

    let mut picker = ModelPicker {
        models,
        filter,
        ..Default::default()
    };
    let (text, markup) = view(&picker, &current);
    let sent = transport::send_in_markup(bot, chat_id, thread_id, text, markup).await?;
    picker.message_id = Some(sent.id);
    state.set_model_picker(chat_id, thread_id, picker).await;

    Ok(())
}

/// Handle every picker callback: pick a model, change page, open search.
pub async fn handle_model_callback(
    bot: &Client,
    query: &CallbackQuery,
    state: &HandlerState,
) -> crate::error::Result<()> {
    if !tg::callback_sender_allowed(query, &state.config.telegram_allowed_user_ids) {
        answer(bot, query, "⛔ You are not authorized.").await?;
        return Ok(());
    }

    let Some(data) = query.data.clone() else {
        return Ok(());
    };
    let message = match query.message.as_ref() {
        Some(tgbot::types::MaybeInaccessibleMessage::Message(m)) => m.as_ref(),
        _ => return Ok(()),
    };
    let chat_id = tg::chat_id(message);
    let thread_id = tg::thread_id(message);

    if data == CB_SEARCH {
        return open_search(bot, query, message, chat_id, thread_id, state).await;
    }
    if data == CB_REFRESH {
        return refresh_picker(bot, query, message, chat_id, thread_id, state).await;
    }
    if let Some(rest) = data.strip_prefix(CB_PAGE) {
        let Ok(page) = rest.parse::<usize>() else {
            return Ok(());
        };
        return show_page(bot, query, message, chat_id, thread_id, page, state).await;
    }
    // Prefix order matters: `model_p…` must be checked before `model_`.
    let Some(index) = data
        .strip_prefix(CB_PICK)
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return Ok(());
    };

    let Some(picker) = state.model_picker(chat_id, thread_id).await else {
        answer(bot, query, "❌ Model list expired. Use /model again.").await?;
        return Ok(());
    };
    let matches: Vec<&ModelInfo> = matching(&picker);
    let Some(model) = matches.get(index).copied() else {
        answer(bot, query, "❌ Invalid model selection.").await?;
        return Ok(());
    };

    let model_id = model.to_string();
    let ctx =
        crate::bot::state::chat_key_to_context(&crate::bot::state::chat_key(chat_id, thread_id));
    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            answer(bot, query, &format!("❌ Session error: {e}")).await?;
            return Ok(());
        }
    };

    match session.set_model(&model_id).await {
        Ok(()) => {
            answer(bot, query, &format!("✅ Model switched to {model_id}")).await?;
            // Drop the keyboard: the picker is done.
            let _ = transport::edit_text_markup(
                bot,
                chat_id,
                message.id,
                &format!(
                    "🤖 <b>Model switched to:</b> <code>{}</code>",
                    escape_html(&model_id)
                ),
                InlineKeyboardMarkup::default(),
            )
            .await;
        }
        Err(e) => {
            answer(bot, query, &format!("❌ Failed to switch model: {e}")).await?;
        }
    }

    Ok(())
}

/// Force-refresh pi's model catalogs and redraw the picker.
async fn refresh_picker(
    bot: &Client,
    query: &CallbackQuery,
    message: &Message,
    chat_id: i64,
    thread_id: Option<i64>,
    state: &HandlerState,
) -> crate::error::Result<()> {
    match state
        .begin_model_refresh(chat_id, thread_id, message.id)
        .await
    {
        None => {
            answer(bot, query, "❌ Model list expired. Use /model again.").await?;
            return Ok(());
        }
        Some(false) => {
            answer(bot, query, "🔄 Refresh already in progress").await?;
            return Ok(());
        }
        Some(true) => {}
    }

    if let Err(e) = answer(bot, query, "🔄 Refreshing model catalogs…").await {
        state
            .finish_model_refresh(chat_id, thread_id, None)
            .await;
        return Err(e);
    }

    let (models, error) = match CliSession::refresh_models().await {
        Ok(models) => (Some(models), None),
        Err(error) => (None, Some(error)),
    };
    let picker = state
        .finish_model_refresh(chat_id, thread_id, models)
        .await;

    if let Some(error) = error {
        transport::send_in_html(
            bot,
            chat_id,
            thread_id,
            format!(
                "❌ Could not refresh models: {}\nUse the cached list or try again.",
                escape_html(&error.to_string())
            ),
        )
        .await?;
        return Ok(());
    }

    let Some(picker) = picker else {
        // The picker was closed while the refresh was running.
        return Ok(());
    };
    let current = current_model(message, state).await;
    let (body, markup) = view(&picker, &current);
    transport::edit_text_markup(bot, chat_id, message.id, &body, markup).await?;
    Ok(())
}

/// Set the filter from a reply to the search prompt.
///
/// Returns `true` when the message was a filter reply and must not reach pi.
/// Only a reply to the prompt the bot posted for this chat counts, so an
/// ordinary prompt is never swallowed.
pub async fn consume_filter_reply(bot: &Client, msg: &Message, state: &HandlerState) -> bool {
    if !tg::message_sender_allowed(msg, &state.config.telegram_allowed_user_ids, false) {
        return false;
    }

    let Some(text) = tg::text(msg) else {
        return false;
    };
    // A command typed as a reply still runs as a command.
    if crate::bot::commands::Command::parse(msg, state.bot_username.as_deref()).is_some() {
        return false;
    }
    let Some(reply_to) = reply_to_id(msg) else {
        return false;
    };
    let chat_id = tg::chat_id(msg);
    let thread_id = tg::thread_id(msg);
    let Some(mut picker) = state.model_picker(chat_id, thread_id).await else {
        return false;
    };
    if !picker.prompt_ids.contains(&reply_to) {
        return false;
    }

    // Every prompt for this chat is answered now.
    picker.prompt_ids.clear();
    // A lone dash clears the filter, so the keyboard can go back to the full list.
    let filter = text.trim();
    picker.filter = if filter == "-" {
        String::new()
    } else {
        filter.to_string()
    };
    picker.page = 0;
    let current = current_model(msg, state).await;
    let (body, markup) = view(&picker, &current);
    let Some(message_id) = picker.message_id else {
        return false;
    };
    state.set_model_picker(chat_id, thread_id, picker).await;
    if let Err(e) = transport::edit_text_markup(bot, chat_id, message_id, &body, markup).await {
        warn!("failed to redraw model picker: error={}", e);
    }
    true
}

/// Render page `page` of the picker into the message the callback came from.
async fn show_page(
    bot: &Client,
    query: &CallbackQuery,
    message: &Message,
    chat_id: i64,
    thread_id: Option<i64>,
    page: usize,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let Some(mut picker) = state.model_picker(chat_id, thread_id).await else {
        answer(bot, query, "❌ Model list expired. Use /model again.").await?;
        return Ok(());
    };
    picker.page = page;
    picker.message_id = Some(message.id);

    let current = current_model(message, state).await;
    let (body, markup) = view(&picker, &current);
    let (page, _, _, total_pages) = keyboard::page_slice(matching(&picker).len(), picker.page);
    state.set_model_picker(chat_id, thread_id, picker).await;

    transport::edit_text_markup(bot, chat_id, message.id, &body, markup).await?;
    answer(bot, query, &format!("Page {}/{}", page + 1, total_pages)).await?;
    Ok(())
}

/// Ask for a filter string with a ForceReply prompt and remember its id.
async fn open_search(
    bot: &Client,
    query: &CallbackQuery,
    message: &Message,
    chat_id: i64,
    thread_id: Option<i64>,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let Some(mut picker) = state.model_picker(chat_id, thread_id).await else {
        answer(bot, query, "❌ Model list expired. Use /model again.").await?;
        return Ok(());
    };
    // The prompt answers into the topic of the callback message.
    let sent = transport::send_in_with_markup(
        bot,
        chat_id,
        thread_id,
        "🔍 Reply with a filter: part of <code>provider/model</code>.\n\
         Reply <code>-</code> or send <code>/model</code> to clear it.",
        ReplyMarkup::ForceReply(
            ForceReply::new(true).with_input_field_placeholder("e.g. claude or mistral/"),
        ),
    )
    .await?;

    picker.prompt_ids.push(sent.id);
    // Older prompts stay valid only briefly: keep the last few replies.
    if picker.prompt_ids.len() > MAX_SEARCH_PROMPTS {
        picker.prompt_ids.remove(0);
    }
    picker.message_id = Some(message.id);
    state.set_model_picker(chat_id, thread_id, picker).await;
    answer(bot, query, "Reply to the prompt with a filter").await?;
    Ok(())
}

/// Models that match the picker filter, in list order.
fn matching(picker: &ModelPicker) -> Vec<&ModelInfo> {
    picker
        .models
        .iter()
        .filter(|model| keyboard::matches_filter(model, &picker.filter))
        .collect()
}

/// Text and keyboard for one page of the picker.
fn view(picker: &ModelPicker, current: &str) -> (String, InlineKeyboardMarkup) {
    let matches = matching(picker);
    let (page, start, end, total_pages) = keyboard::page_slice(matches.len(), picker.page);

    let mut text = format!(
        "🤖 <b>Current model:</b> <code>{}</code>\n",
        escape_html(current)
    );
    if picker.filter.trim().is_empty() {
        text.push_str(&format!(
            "{} models — page {}/{}\n",
            matches.len(),
            page + 1,
            total_pages
        ));
    } else {
        text.push_str(&format!(
            "🔍 <code>{}</code> — {} of {} models, page {}/{}\n",
            escape_html(picker.filter.trim()),
            matches.len(),
            picker.models.len(),
            page + 1,
            total_pages
        ));
    }
    if matches.is_empty() {
        text.push_str("No model matches. Tap Search to change the filter.\n");
    } else {
        text.push_str("Tap a model to switch:\n");
    }

    let markup = keyboard::model_keyboard(&matches[start..end], page, start, total_pages, current);
    (text, markup)
}

/// Filter typed after `/model`, or empty when the command had no argument.
fn command_filter(text: &str) -> String {
    text.split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Model set in this chat, or `default`.
async fn current_model(msg: &Message, state: &HandlerState) -> String {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);
    match state.sessions.get_or_create(&ctx).await {
        Ok(session) => session
            .info()
            .model
            .clone()
            .unwrap_or_else(|| "default".to_string()),
        Err(_) => "default".to_string(),
    }
}

/// Id of the message this message replies to.
fn reply_to_id(msg: &Message) -> Option<transport::MessageId> {
    match msg.reply_to.as_ref() {
        Some(ReplyTo::Message(replied)) => Some(replied.id),
        _ => None,
    }
}

/// Answer a callback query with a short toast text.
pub(crate) async fn answer(
    bot: &Client,
    query: &CallbackQuery,
    text: &str,
) -> Result<(), crate::error::TgpiError> {
    bot.execute(AnswerCallbackQuery::new(query.id.clone()).with_text(text))
        .await
        .map(|_: bool| ())
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tgbot::types::InlineKeyboardButton;

    fn model(provider: &str, name: &str) -> ModelInfo {
        ModelInfo {
            provider: provider.to_string(),
            model: name.to_string(),
            context_window: "128K".to_string(),
            max_output: "8K".to_string(),
            supports_thinking: false,
            supports_images: false,
        }
    }

    fn picker(filter: &str, page: usize, count: usize) -> ModelPicker {
        ModelPicker {
            models: (0..count)
                .map(|i| model("groq", &format!("model-{i}")))
                .collect(),
            filter: filter.to_string(),
            page,
            ..Default::default()
        }
    }

    #[test]
    fn command_filter_takes_the_rest_of_the_line() {
        assert_eq!(command_filter("/model"), "");
        assert_eq!(command_filter("/model@bot"), "");
        assert_eq!(command_filter("/model claude"), "claude");
        assert_eq!(
            command_filter("/model  mistral / large "),
            "mistral / large"
        );
    }

    #[test]
    fn view_reports_counts_and_pages() {
        let (text, _) = view(&picker("", 0, 47), "groq/model-0");
        assert!(text.contains("Current model:</b> <code>groq/model-0</code>"));
        assert!(text.contains("47 models — page 1/5"));
        let (text, _) = view(&picker("model-1", 0, 47), "groq/model-0");
        assert!(text.contains("11 of 47 models, page 1/2"));
    }

    #[test]
    fn view_without_matches_says_so() {
        let (text, markup) = view(&picker("nothing-like-this", 0, 47), "default");
        assert!(text.contains("No model matches"));
        let rows: Vec<Vec<InlineKeyboardButton>> = markup.into();
        assert_eq!(rows.len(), 1, "only the nav row is left");
    }

    #[test]
    fn page_shows_at_most_ten_models() {
        let (_, markup) = view(&picker("", 4, 47), "default");
        let rows: Vec<Vec<InlineKeyboardButton>> = markup.into();
        assert_eq!(rows.len(), 8, "7 models on the last page plus the nav row");
    }
}
