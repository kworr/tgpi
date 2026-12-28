//! `/model` — picker for the AI model, with a filter, ten models per page,
//! catalog refresh, and Back / Search / Next buttons.
use stacked_errors::StackableErr;

use std::collections::BTreeSet;

use log::warn;
use regex::RegexBuilder;
use tgbot::api::Client;
use tgbot::types::{
    AnswerCallbackQuery, CallbackQuery, ForceReply, InlineKeyboardMarkup, MaybeInaccessibleMessage,
    Message, ReplyMarkup,
};

use crate::bot::handler::HandlerState;
use crate::bot::keyboard::{self, ModelCallback};
use crate::bot::picker::{ModelPicker, RefreshStart};
use crate::bot::tg;
use crate::bot::transport;
use crate::bot::transport::{ChatId, MessageId, ThreadId};
use crate::conversation::GENERAL_THREAD_ID;
use crate::error::{Result, fail};
use crate::format::{escape_html, split_escaped};
use crate::pi::cli_session::{CliSession, ModelInfo};
use crate::pi::settings::{parse_model_id, read_default, write_default};

fn is_general_thread(chat_id: ChatId, thread_id: Option<ThreadId>) -> bool {
    chat_id < 0 && thread_id.unwrap_or(GENERAL_THREAD_ID) == GENERAL_THREAD_ID
}

async fn global_default_model() -> String {
    match read_default().await {
        Ok(Some((provider, model))) => format!("{provider}/{model}"),
        Ok(None) => "default".to_string(),
        Err(error) => {
            warn!("cannot read global default model: {error}");
            "default".to_string()
        }
    }
}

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

    let current = if is_general_thread(chat_id, thread_id) {
        global_default_model().await
    } else {
        let session = match state.sessions.get_or_create(&ctx).await {
            Ok(s) => s,
            Err(e) => {
                transport::send_in_html(bot, chat_id, thread_id, format!("❌ Session error: {e}"))
                    .await
                    .stack()?;
                return Ok(());
            }
        };
        session
            .info()
            .model
            .clone()
            .unwrap_or_else(|| "default".to_string())
    };

    let filter = command_filter(tg::text(msg).unwrap_or_default());
    let filter = (!filter.is_empty()).then_some(filter);
    let models = match CliSession::list_models().await {
        Ok(models) => models,
        Err(e) => {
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
            .await
            .stack()?;
            return Ok(());
        }
    };

    if let Err(e) = send_picker(bot, chat_id, thread_id, state, &current, models, filter).await {
        transport::send_in_html(
            bot,
            chat_id,
            thread_id,
            format!(
                "❌ Could not create model picker: {}",
                escape_html(&e.to_string())
            ),
        )
        .await
        .stack()?;
    }
    Ok(())
}

/// Handle every picker callback: pick a model, change page, open search, or refresh.
pub async fn handle_model_callback(
    bot: &Client,
    query: &CallbackQuery,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let Some(data) = query.data.clone() else {
        answer(bot, query, "❌ Invalid callback.").await.stack()?;
        return Ok(());
    };
    let callback = match ModelCallback::decode(&data) {
        Ok(callback) => callback,
        Err(_) => {
            answer(bot, query, "❌ Invalid callback.").await.stack()?;
            return Ok(());
        }
    };
    let context = CallbackContext::from_query(query);
    let cached = match &context {
        Some(context) => {
            state
                .picker_cache
                .get(context.chat_id, context.message_id)
                .await
        }
        None => None,
    };
    let retired = cached.as_ref().is_some_and(|picker| picker.retired);

    // Selection does not require a cached picker when the target is known.
    // Unknown inaccessible context is rejected instead of selecting General.
    if let ModelCallback::Pick(_, model_id) = &callback {
        let Some(context) = context else {
            answer_silent(bot, query).await;
            return Ok(());
        };
        let Some(thread_id) = context.resolved_thread(cached.as_ref()) else {
            answer(bot, query, "❌ Picker expired. Use /model again.")
                .await
                .stack()?;
            return Ok(());
        };
        let silent = selection_silent(&context, cached.as_ref());
        return select_model(
            bot,
            query,
            &context,
            thread_id,
            model_id.clone(),
            state,
            silent,
        )
        .await;
    }

    let Some(context) = context else {
        answer(bot, query, "❌ Callback message is unavailable.")
            .await
            .stack()?;
        return Ok(());
    };
    if retired {
        answer(bot, query, "❌ Picker closed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    let Some(thread_id) = context.resolved_thread(cached.as_ref()) else {
        answer(bot, query, "❌ Picker expired. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    };

    match callback {
        ModelCallback::Pick(..) => unreachable!(),
        ModelCallback::Page(_, generation, page) => {
            if !context.accessible {
                answer(bot, query, "❌ This message can no longer be edited.")
                    .await
                    .stack()?;
                return Ok(());
            }
            let Some(picker) = cached else {
                // The filter is only available in the cached picker.
                answer(bot, query, "❌ Picker expired. Use /model again.")
                    .await
                    .stack()?;
                return Ok(());
            };
            if picker.generation != generation {
                answer(bot, query, "❌ Picker changed. Use /model again.")
                    .await
                    .stack()?;
                return Ok(());
            }
            if picker.refreshing {
                answer(bot, query, "🔄 Refresh already in progress")
                    .await
                    .stack()?;
                return Ok(());
            }
            show_page(bot, query, &context, picker, page, state).await
        }
        ModelCallback::Search(_) => open_search(bot, query, &context, thread_id, state).await,
        ModelCallback::Refresh(_, generation) => {
            if !context.accessible {
                answer(bot, query, "❌ This message can no longer be edited.")
                    .await
                    .stack()?;
                return Ok(());
            }
            let Some(picker) = cached else {
                // The filter is only available in the cached picker.
                answer(bot, query, "❌ Picker expired. Use /model again.")
                    .await
                    .stack()?;
                return Ok(());
            };
            if picker.generation != generation {
                answer(bot, query, "❌ Picker changed. Use /model again.")
                    .await
                    .stack()?;
                return Ok(());
            }
            if picker.refreshing {
                answer(bot, query, "🔄 Refresh already in progress")
                    .await
                    .stack()?;
                return Ok(());
            }
            refresh_picker(bot, query, &context, picker, state).await
        }
    }
}

/// Select a model by its stable ID, then verify tgpi's locally stored selection.
async fn select_model(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    thread_id: Option<ThreadId>,
    model_id: String,
    state: &HandlerState,
    silent: bool,
) -> crate::error::Result<()> {
    if !callback_fits_model_id(&model_id) {
        selection_answer(
            bot,
            query,
            "❌ Model ID is too long for Telegram callbacks.",
            silent,
        )
        .await
        .stack()?;
        return Ok(());
    }

    // Keep selection ordered with redraw/recovery operations. The readback is
    // deliberately local: it does not claim provider-level confirmation.
    let _operation = state.picker_cache.lock_operation().await;
    let models = match CliSession::list_models().await {
        Ok(models) => models,
        Err(e) => {
            selection_answer(
                bot,
                query,
                &format!("❌ Could not list models: {e}"),
                silent,
            )
            .await
            .stack()?;
            return Ok(());
        }
    };
    if !models
        .iter()
        .any(|model| model.to_string() == model_id.as_str())
    {
        selection_answer(bot, query, "❌ Model is no longer available.", silent)
            .await
            .stack()?;
        return Ok(());
    }

    if is_general_thread(context.chat_id, thread_id) {
        let key = crate::bot::state::chat_key(context.chat_id, thread_id);
        let (provider, model) = match parse_model_id(&model_id) {
            Ok(parsed) => parsed,
            Err(error) => {
                selection_answer(bot, query, &format!("❌ {error}"), silent)
                    .await
                    .stack()?;
                return Ok(());
            }
        };
        if let Err(error) = write_default(&provider, &model).await {
            selection_answer(
                bot,
                query,
                &format!("❌ Could not save global default: {error}"),
                silent,
            )
            .await
            .stack()?;
            return Ok(());
        }
        state.chat_state.cancel_search_reply(&key).await;
        state
            .picker_cache
            .retire(context.chat_id, context.message_id, thread_id)
            .await;
        delete_message_best_effort(bot, context.chat_id, context.message_id).await;
        selection_answer(
            bot,
            query,
            &format!("✅ Global default model set to {model_id}"),
            silent,
        )
        .await
        .stack()?;
        return Ok(());
    }

    let key = crate::bot::state::chat_key(context.chat_id, thread_id);
    let ctx = crate::bot::state::chat_key_to_context(&key);
    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(session) => session,
        Err(e) => {
            selection_answer(bot, query, &format!("❌ Session error: {e}"), silent)
                .await
                .stack()?;
            return Ok(());
        }
    };
    if let Err(e) = session.set_model(&model_id).await {
        selection_answer(
            bot,
            query,
            &format!("❌ Failed to switch model: {e}"),
            silent,
        )
        .await
        .stack()?;
        return Ok(());
    }
    if session.selected_model().await.as_deref() != Some(model_id.as_str()) {
        selection_answer(bot, query, "❌ Model did not change.", silent)
            .await
            .stack()?;
        return Ok(());
    }

    state.chat_state.cancel_search_reply(&key).await;
    state
        .picker_cache
        .retire(context.chat_id, context.message_id, thread_id)
        .await;
    delete_message_best_effort(bot, context.chat_id, context.message_id).await;
    selection_answer(
        bot,
        query,
        &format!("✅ Model switched to {model_id}"),
        silent,
    )
    .await
    .stack()?;
    Ok(())
}

/// Change the page of the picker that owns the callback's source message.
async fn show_page(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    picker: ModelPicker,
    page: usize,
    state: &HandlerState,
) -> crate::error::Result<()> {
    if !context.accessible {
        answer(bot, query, "❌ This message can no longer be edited.")
            .await
            .stack()?;
        return Ok(());
    }

    // Recheck and edit/update while other picker mutations are excluded. If the
    // edit fails, the cache is untouched; if the update fails afterward, recover
    // by replacing the message rather than leaving the two states inconsistent.
    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return recover_picker(bot, query, context, context.thread_id, picker.filter, state).await;
    };
    if cached_picker.retired {
        answer(bot, query, "❌ Picker closed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    if cached_picker.generation != picker.generation {
        answer(bot, query, "❌ Picker changed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    if cached_picker.refreshing {
        answer(bot, query, "🔄 Refresh already in progress")
            .await
            .stack()?;
        return Ok(());
    }

    let expected_generation = cached_picker.generation;
    let mut preview = cached_picker.clone();
    preview.page = page;
    preview.generation = expected_generation.wrapping_add(1);
    let (page, _, _, total_pages) = keyboard::page_slice(matching(&preview).len(), preview.page);
    preview.page = page;
    let current = current_model(context.chat_id, context.thread_id, state).await;
    let (text, markup) = match view(&preview, &current) {
        Ok(view) => view,
        Err(e) => {
            answer(bot, query, &format!("❌ {e}")).await.stack()?;
            return Ok(());
        }
    };
    if let Err(e) =
        transport::edit_text_markup(bot, context.chat_id, context.message_id, &text, markup).await
    {
        answer(bot, query, &format!("❌ Could not update picker: {e}"))
            .await
            .stack()?;
        return Ok(());
    }

    if state
        .picker_cache
        .update(
            context.chat_id,
            context.message_id,
            expected_generation,
            |picker| {
                picker.page = page;
            },
        )
        .await
        .is_err()
    {
        drop(operation);
        return recover_picker(
            bot,
            query,
            context,
            context.thread_id,
            cached_picker.filter,
            state,
        )
        .await;
    }

    drop(operation);
    answer(bot, query, &format!("Page {}/{}/", page + 1, total_pages))
        .await
        .stack()?;
    Ok(())
}

/// Refresh the catalog and redraw only the picker that started the refresh.
async fn refresh_picker(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    picker: ModelPicker,
    state: &HandlerState,
) -> crate::error::Result<()> {
    if !context.accessible {
        answer(bot, query, "❌ This message can no longer be edited.")
            .await
            .stack()?;
        return Ok(());
    }

    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return recover_picker(bot, query, context, context.thread_id, picker.filter, state).await;
    };
    if cached_picker.retired {
        answer(bot, query, "❌ Picker closed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    if cached_picker.generation != picker.generation {
        answer(bot, query, "❌ Picker changed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    if cached_picker.refreshing {
        answer(bot, query, "🔄 Refresh already in progress")
            .await
            .stack()?;
        return Ok(());
    }

    let (token, mut preview) = match state
        .picker_cache
        .begin_refresh(
            context.chat_id,
            context.message_id,
            cached_picker.generation,
        )
        .await
    {
        RefreshStart::Started {
            generation,
            preview,
        } => (generation, preview),
        RefreshStart::Missing => {
            drop(operation);
            return recover_picker(
                bot,
                query,
                context,
                context.thread_id,
                cached_picker.filter,
                state,
            )
            .await;
        }
        RefreshStart::Stale => {
            answer(bot, query, "❌ Picker changed. Use /model again.")
                .await
                .stack()?;
            return Ok(());
        }
        RefreshStart::AlreadyInProgress => {
            answer(bot, query, "🔄 Refresh already in progress")
                .await
                .stack()?;
            return Ok(());
        }
    };
    drop(operation);

    // Do not hold the operation lock during the potentially slow catalog update.
    let models = match CliSession::refresh_models().await {
        Ok(models) => models,
        Err(e) => {
            let operation = state.picker_cache.lock_operation().await;
            let _ = state
                .picker_cache
                .finish_refresh(context.chat_id, context.message_id, token, None)
                .await;
            drop(operation);
            answer(bot, query, &format!("❌ Could not refresh models: {e}"))
                .await
                .stack()?;
            return Ok(());
        }
    };
    let (models, skipped) = partition_models(models);
    report_skipped_models(bot, context.chat_id, context.thread_id, &skipped).await;
    preview.models = models.clone();

    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return recover_picker(bot, query, context, context.thread_id, picker.filter, state).await;
    };
    if cached_picker.retired {
        answer(bot, query, "❌ Picker closed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    if !cached_picker.refreshing || cached_picker.generation != token {
        answer(bot, query, "❌ Picker changed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }

    let current = current_model(context.chat_id, context.thread_id, state).await;
    let (text, markup) = match view(&preview, &current) {
        Ok(view) => view,
        Err(e) => {
            let _ = state
                .picker_cache
                .finish_refresh(context.chat_id, context.message_id, token, None)
                .await;
            answer(bot, query, &format!("❌ {e}")).await.stack()?;
            return Ok(());
        }
    };
    if let Err(e) =
        transport::edit_text_markup(bot, context.chat_id, context.message_id, &text, markup).await
    {
        let _ = state
            .picker_cache
            .finish_refresh(context.chat_id, context.message_id, token, None)
            .await;
        answer(bot, query, &format!("❌ Could not update picker: {e}"))
            .await
            .stack()?;
        return Ok(());
    }

    if state
        .picker_cache
        .finish_refresh(context.chat_id, context.message_id, token, Some(models))
        .await
        .is_none()
    {
        let retired = state
            .picker_cache
            .get(context.chat_id, context.message_id)
            .await
            .is_some_and(|picker| picker.retired);
        drop(operation);
        if retired {
            answer(bot, query, "❌ Picker closed. Use /model again.")
                .await
                .stack()?;
        } else {
            recover_picker(
                bot,
                query,
                context,
                context.thread_id,
                cached_picker.filter,
                state,
            )
            .await?;
        }
        return Ok(());
    }

    drop(operation);
    answer(bot, query, "✅ Models refreshed.").await.stack()?;
    Ok(())
}

/// Ask for a filter without depending on an existing picker message.
async fn open_search(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    thread_id: Option<ThreadId>,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(context.chat_id, thread_id);
    let search_reply_token = state.chat_state.begin_search_reply(&key).await;
    if let Err(e) = transport::send_in_with_markup(
        bot,
        context.chat_id,
        thread_id,
        "🔍 Reply with a filter: part of <code>provider/model</code>.\n\
         Reply <code>-</code> or send <code>/model</code> to clear it.",
        ReplyMarkup::ForceReply(
            ForceReply::new(true).with_input_field_placeholder("e.g. claude or mistral/"),
        ),
    )
    .await
    {
        state
            .chat_state
            .cancel_search_reply_if_owner(&key, search_reply_token)
            .await;
        return Err(stacked_errors::Error::from_err(e));
    }
    answer(bot, query, "Reply to the prompt with a filter")
        .await
        .stack()?;
    Ok(())
}

/// Consume one pending search reply and create a new picker message.
pub async fn consume_filter_reply(bot: &Client, msg: &Message, state: &HandlerState) -> bool {
    let chat_id = tg::chat_id(msg);
    let thread_id = tg::thread_id(msg);
    let key = crate::bot::state::chat_key(chat_id, thread_id);

    // Commands and non-text messages leave search mode and use normal dispatch.
    if crate::bot::commands::Command::parse(msg, state.bot_username.as_deref()).is_some() {
        state.chat_state.cancel_search_reply(&key).await;
        return false;
    }
    let Some(text) = tg::text(msg) else {
        state.chat_state.cancel_search_reply(&key).await;
        return false;
    };

    if !state.chat_state.take_search_reply(&key).await {
        return false;
    }

    let filter = if text.trim() == "-" {
        None
    } else {
        Some(text.trim().to_string())
    };
    let models = match CliSession::list_models().await {
        Ok(models) => models,
        Err(e) => {
            let _ = transport::send_in_html(
                bot,
                chat_id,
                thread_id,
                format!("❌ Could not list models: {}", escape_html(&e.to_string())),
            )
            .await;
            return true;
        }
    };
    let current = current_model(chat_id, thread_id, state).await;
    if let Err(e) = send_picker(bot, chat_id, thread_id, state, &current, models, filter).await {
        warn!("failed to send model picker: error={e}");
        let _ = transport::send_in_html(
            bot,
            chat_id,
            thread_id,
            format!(
                "❌ Could not create model picker: {}",
                escape_html(&e.to_string())
            ),
        )
        .await;
    }
    true
}

/// Whether a model ID fits in Telegram's callback data limit.
fn callback_fits_model_id(model_id: &str) -> bool {
    ModelCallback::pick(model_id).encode().is_ok()
}

/// Split the catalog into models that can be selected and IDs that must be reported.
fn partition_models(models: Vec<ModelInfo>) -> (Vec<ModelInfo>, Vec<String>) {
    let (selectable, skipped): (Vec<_>, Vec<_>) = models
        .into_iter()
        .partition(|model| callback_fits_model_id(&model.to_string()));
    let skipped = skipped.iter().map(|model| model.to_string()).collect();
    (selectable, skipped)
}

/// Report models omitted from the selector in the chat's General topic.
async fn report_skipped_models(
    bot: &Client,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    skipped: &[String],
) {
    if skipped.is_empty() {
        return;
    }
    let text = format!(
        "❌ Skipped models with IDs too long for Telegram callbacks:\n{}",
        skipped.join("\n")
    );
    for chunk in skipped_report_chunks(&text) {
        if let Err(e) = transport::send_error(bot, chat_id, thread_id, &chunk).await {
            warn!("failed to report skipped model IDs: error={e}");
        }
    }
}

fn skipped_report_chunks(text: &str) -> Vec<String> {
    // Leave room for the wrapper added by send_error.
    split_escaped(
        text,
        transport::TELEGRAM_MESSAGE_LIMIT - "<pre></pre>".len(),
    )
}

/// Validate an explicit search against the current catalog.
///
/// The expression checks only length and character membership. It deliberately
/// does not require a provider/model format. Empty catalogs are left to the
/// normal empty-catalogue response.
fn validate_filter(filter: &str, models: &[ModelInfo]) -> Result<()> {
    if models.is_empty() {
        return Ok(());
    }

    let mut allowed = BTreeSet::new();
    let mut max_chars = 1;
    for model in models {
        let id = model.to_string();
        max_chars = max_chars.max(id.chars().count());
        allowed.extend(id.chars());
    }
    // Callback-safe IDs are bounded; the cap also keeps a long catalog entry
    // from producing an unbounded picker header.
    let max_chars = max_chars.clamp(1, keyboard::MAX_CALLBACK_DATA_LEN);
    let allowed = allowed
        .into_iter()
        .map(|ch| regex::escape(&ch.to_string()))
        .collect::<Vec<_>>()
        .join("");
    let pattern = format!(r"^[{allowed}]{{1,{max_chars}}}$");
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .stack_err("cannot build model filter validator")?;

    if regex.is_match(filter) {
        Ok(())
    } else {
        Err(fail(format!(
            "filter must contain 1..={max_chars} characters from the current model catalog"
        )))
    }
}

/// Send and cache a new picker message.
/// `None` means an unfiltered picker; `Some` is an explicit search.
/// Returns whether a picker was created, or `false` after an empty-catalogue report.
async fn send_picker(
    bot: &Client,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    state: &HandlerState,
    current: &str,
    models: Vec<ModelInfo>,
    filter: Option<String>,
) -> crate::error::Result<bool> {
    let filter = match filter {
        Some(filter) => {
            validate_filter(&filter, &models).stack()?;
            filter
        }
        None => String::new(),
    };
    let (models, skipped) = partition_models(models);
    report_skipped_models(bot, chat_id, thread_id, &skipped).await;

    if models.is_empty() {
        let message = if skipped.is_empty() {
            "🤖 <code>pi --list-models</code> reported no models."
        } else {
            "❌ No selectable models remain after skipping IDs too long for Telegram callbacks."
        };
        transport::send_in_html(bot, chat_id, thread_id, message)
            .await
            .stack()?;
        return Ok(false);
    }
    let picker = ModelPicker::new(models, filter, 0, thread_id);
    let (text, markup) = view(&picker, current).stack()?;
    let sent = transport::send_in_markup(bot, chat_id, thread_id, text, markup)
        .await
        .stack()?;
    state
        .picker_cache
        .insert(chat_id, sent.id, thread_id, picker)
        .await;
    Ok(true)
}

/// Replace an expired picker with a fresh message.
async fn recover_picker(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    thread_id: Option<ThreadId>,
    filter: String,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let models = match CliSession::list_models().await {
        Ok(models) => models,
        Err(e) => {
            answer(bot, query, &format!("❌ Could not list models: {e}"))
                .await
                .stack()?;
            return Ok(());
        }
    };
    let current = current_model(context.chat_id, thread_id, state).await;
    let operation = state.picker_cache.lock_operation().await;

    // A selection may have completed while the catalog was being read.
    if state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
        .is_some_and(|picker| picker.retired)
    {
        drop(operation);
        answer(bot, query, "❌ Picker closed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }

    // Send first so a rendering/transport failure leaves the old picker intact.
    let created = match send_picker(
        bot,
        context.chat_id,
        thread_id,
        state,
        &current,
        models,
        (!filter.is_empty()).then_some(filter),
    )
    .await
    {
        Ok(created) => created,
        Err(e) => {
            drop(operation);
            answer(bot, query, &format!("❌ Could not create picker: {e}"))
                .await
                .stack()?;
            return Ok(());
        }
    };
    if !created {
        drop(operation);
        answer(bot, query, "❌ Picker expired. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    state
        .picker_cache
        .retire(context.chat_id, context.message_id, thread_id)
        .await;
    delete_message_best_effort(bot, context.chat_id, context.message_id).await;
    drop(operation);
    answer(bot, query, "🔄 Picker refreshed.").await.stack()?;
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
fn view(picker: &ModelPicker, current: &str) -> Result<(String, InlineKeyboardMarkup)> {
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

    let markup = keyboard::model_keyboard(
        &matches[start..end],
        page,
        total_pages,
        current,
        picker.generation,
    )?;
    Ok((text, markup))
}

/// Filter typed after `/model`, or empty when the command had no argument.
fn command_filter(text: &str) -> String {
    text.split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Model set in this chat, or `default`.
async fn current_model(
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    state: &HandlerState,
) -> String {
    if is_general_thread(chat_id, thread_id) {
        return global_default_model().await;
    }
    let key = crate::bot::state::chat_key(chat_id, thread_id);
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

/// Best-effort removal of a picker message; failure does not undo a selection.
async fn delete_message_best_effort(bot: &Client, chat_id: ChatId, message_id: MessageId) {
    if let Err(e) = transport::delete_message(bot, chat_id, message_id).await {
        warn!("failed to delete picker message: error={e}");
    }
}

/// Acknowledge a callback without displaying a toast.
async fn answer_silent(bot: &Client, query: &CallbackQuery) {
    let _ = bot
        .execute(AnswerCallbackQuery::new(query.id.clone()))
        .await
        .map(|_: bool| ());
}

/// Accessible picker taps report their result, even when the picker is retired.
/// Silence is reserved for unavailable source messages or missing cache context.
fn selection_silent(context: &CallbackContext, cached: Option<&ModelPicker>) -> bool {
    !context.accessible || cached.is_none()
}

/// Show selection feedback normally, or only acknowledge silently in best-effort mode.
async fn selection_answer(
    bot: &Client,
    query: &CallbackQuery,
    text: &str,
    silent: bool,
) -> Result<()> {
    if silent {
        answer_silent(bot, query).await;
        Ok(())
    } else {
        answer(bot, query, text).await
    }
}

/// Answer a callback query with a short toast text.
pub(crate) async fn answer(bot: &Client, query: &CallbackQuery, text: &str) -> Result<()> {
    bot.execute(AnswerCallbackQuery::new(query.id.clone()).with_text(text))
        .await
        .map(|_: bool| ())
        .stack()
}

/// The source message identity needed to route a callback.
#[derive(Clone, Copy)]
struct CallbackContext {
    chat_id: ChatId,
    message_id: MessageId,
    thread_id: Option<ThreadId>,
    accessible: bool,
}

impl CallbackContext {
    fn from_query(query: &CallbackQuery) -> Option<Self> {
        match query.message.as_ref()? {
            MaybeInaccessibleMessage::Message(message) => Some(Self {
                chat_id: tg::chat_id(message),
                message_id: message.id,
                thread_id: tg::thread_id(message),
                accessible: true,
            }),
            MaybeInaccessibleMessage::InaccessibleMessage(message) => Some(Self {
                chat_id: i64::from(message.chat.get_id()),
                message_id: message.message_id,
                thread_id: None,
                accessible: false,
            }),
        }
    }

    /// Returns `Some(thread)` for a known topic, `Some(None)` for known General,
    /// and `None` for unknown context.
    fn resolved_thread(&self, cached: Option<&ModelPicker>) -> Option<Option<ThreadId>> {
        if self.accessible {
            Some(self.thread_id)
        } else {
            cached.map(|picker| picker.thread_id)
        }
    }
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
    fn general_thread_scope_includes_wire_general_and_canonical_general() {
        assert!(is_general_thread(-1001, None));
        assert!(is_general_thread(-1001, Some(GENERAL_THREAD_ID)));
        assert!(!is_general_thread(-1001, Some(20)));
        assert!(!is_general_thread(10, None));
        assert!(!is_general_thread(10, Some(GENERAL_THREAD_ID)));
    }

    #[test]
    fn models_with_oversized_callbacks_are_skipped() {
        let short = model("groq", "a");
        let long_name = "x".repeat(100);
        let long = model("groq", &long_name);
        let (selectable, skipped) = partition_models(vec![short, long]);

        assert_eq!(selectable.len(), 1);
        assert_eq!(selectable[0].to_string(), "groq/a");
        assert_eq!(skipped, vec![format!("groq/{long_name}")]);
    }

    #[test]
    fn skipped_report_chunks_fit_formatted_messages() {
        let text = format!(
            "❌ Skipped models with IDs too long for Telegram callbacks:\n{}",
            vec!["x".repeat(105); 40].join("\n")
        );
        let chunks = skipped_report_chunks(&text);

        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), text);
        for chunk in chunks {
            let formatted = crate::format::preformatted(&chunk).unwrap();
            assert!(formatted.len() <= transport::TELEGRAM_MESSAGE_LIMIT);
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
    fn filter_validation_checks_length_and_allowed_characters() {
        let models = vec![model("a.b", "c-d")];
        assert!(validate_filter("a", &models).is_ok());
        assert!(validate_filter("A.B/C-D", &models).is_ok());
        assert!(validate_filter("", &models).is_err());
        assert!(validate_filter("a b", &models).is_err());
        assert!(validate_filter("a!", &models).is_err());

        let models = vec![model("provider", &"x".repeat(100))];
        assert!(validate_filter(&"x".repeat(64), &models).is_ok());
        assert!(validate_filter(&"x".repeat(65), &models).is_err());
    }

    #[test]
    fn view_reports_counts_and_pages() {
        let (text, _) = view(&picker("", 0, 47), "groq/model-0").unwrap();
        assert!(text.contains("Current model:</b> <code>groq/model-0</code>"));
        assert!(text.contains("47 models — page 1/5"));
        let (text, _) = view(&picker("model-1", 0, 47), "groq/model-0").unwrap();
        assert!(text.contains("11 of 47 models, page 1/2"));
    }

    #[test]
    fn view_without_matches_says_so() {
        let (text, markup) = view(&picker("nothing-like-this", 0, 47), "default").unwrap();
        assert!(text.contains("No model matches"));
        let rows: Vec<Vec<InlineKeyboardButton>> = markup.into();
        assert_eq!(rows.len(), 1, "only the nav row is left");
    }

    #[test]
    fn page_shows_at_most_ten_models() {
        let (_, markup) = view(&picker("", 4, 47), "default").unwrap();
        let rows: Vec<Vec<InlineKeyboardButton>> = markup.into();
        assert_eq!(rows.len(), 8, "7 models on the last page plus the nav row");
    }

    #[test]
    fn callback_context_handles_inaccessible_messages() {
        let query: CallbackQuery = serde_json::from_str(
            r#"{"id":"q","from":{"id":5,"is_bot":false,"first_name":"A"},"message":{"message_id":7,"date":0,"chat":{"id":-1001,"type":"supergroup","title":"T","is_forum":true}}}"#,
        )
        .unwrap();
        let context = CallbackContext::from_query(&query).unwrap();
        assert!(!context.accessible);
        assert_eq!(context.chat_id, -1001);
        assert_eq!(context.message_id, 7);
        assert_eq!(context.resolved_thread(None), None);

        let general_picker = ModelPicker::new(vec![], String::new(), 0, None);
        assert_eq!(context.resolved_thread(Some(&general_picker)), Some(None));

        let picker = ModelPicker::new(vec![], String::new(), 0, Some(9));
        assert_eq!(context.resolved_thread(Some(&picker)), Some(Some(9)));

        let accessible_general = CallbackContext {
            thread_id: None,
            accessible: true,
            ..context
        };
        assert_eq!(accessible_general.resolved_thread(None), Some(None));
    }

    #[test]
    fn accessible_retired_picker_selection_reports_feedback() {
        let context = CallbackContext {
            chat_id: 1,
            message_id: 2,
            thread_id: None,
            accessible: true,
        };
        let picker = ModelPicker {
            retired: true,
            ..Default::default()
        };

        assert!(!selection_silent(&context, Some(&picker)));
        assert!(selection_silent(&context, None));
        assert!(selection_silent(
            &CallbackContext {
                accessible: false,
                ..context
            },
            Some(&picker)
        ));
    }
}
