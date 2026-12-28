//! `/model` — picker for the AI model, with a filter, ten models per page,
//! catalog refresh, and Back / Search / Next buttons.
use stacked_errors::StackableErr;

use std::collections::BTreeSet;
use std::time::Instant;

use async_compat::Compat;
use log::warn;
use regex::RegexBuilder;
use tgbot::api::Client;
use tgbot::types::{
    AnswerCallbackQuery, CallbackQuery, ForceReply, InlineKeyboardMarkup, MaybeInaccessibleMessage,
    Message, ReplyMarkup,
};

use crate::bot::handler::HandlerState;
use crate::bot::keyboard::{self, ModelCallback};
use crate::bot::picker::{ExpireOutcome, ModelPicker, RefreshStart};
use crate::bot::state::{
    DEFAULT_QUESTION_TTL, DefaultQuestionToken, SEARCH_REPLY_TTL, SearchReplyToken,
};
use crate::bot::tg;
use crate::bot::transport;
use crate::bot::transport::{ChatId, MessageId, ThreadId};
use crate::conversation::GENERAL_THREAD_ID;
use crate::error::{Result, fail};
use crate::format::escape_html;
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

async fn is_global_default_model(model_id: &str) -> bool {
    match read_default().await {
        Ok(Some((provider, model))) => format!("{provider}/{model}") == model_id,
        Ok(None) => false,
        Err(error) => {
            warn!("cannot read global default model: error={error}");
            false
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

    let operation = state.picker_cache.lock_operation().await;
    let result = send_picker(bot, chat_id, thread_id, state, &current, models, filter).await;
    drop(operation);
    if let Err(e) = result {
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
    if let ModelCallback::Default(_, yes) = &callback {
        return handle_default_callback(bot, query, context, *yes, state).await;
    }
    let Some(context) = context else {
        answer(bot, query, "❌ Callback message is unavailable.")
            .await
            .stack()?;
        return Ok(());
    };
    let Some(picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        return expire_picker_callback(bot, query, &context).await;
    };
    let Some(thread_id) = context.resolved_thread(Some(&picker)) else {
        return expire_picker_callback(bot, query, &context).await;
    };

    match callback {
        ModelCallback::Pick(_, index) => {
            let Some(model) = picker.models.get(index) else {
                answer(bot, query, "❌ Model is no longer available.")
                    .await
                    .stack()?;
                return Ok(());
            };
            let model_id = model.to_string();
            let silent = selection_silent(&context, Some(&picker));
            select_model(
                bot, query, &context, thread_id, model_id, state, silent,
            )
            .await
        }
        ModelCallback::Page(_, generation, page) => {
            if !context.accessible {
                answer(bot, query, "❌ This message can no longer be edited.")
                    .await
                    .stack()?;
                return Ok(());
            }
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
        ModelCallback::Search(_) => {
            if picker.refreshing {
                answer(bot, query, "🔄 Refresh already in progress")
                    .await
                    .stack()?;
                return Ok(());
            }
            open_search(bot, query, &context, thread_id, state).await
        }
        ModelCallback::Refresh(_, generation) => {
            if !context.accessible {
                answer(bot, query, "❌ This message can no longer be edited.")
                    .await
                    .stack()?;
                return Ok(());
            }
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
        ModelCallback::Default(..) => unreachable!(),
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

    let key = crate::bot::state::chat_key(context.chat_id, thread_id);
    if is_general_thread(context.chat_id, thread_id) {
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
        cancel_search_prompt(bot, state, &key).await;
        state
            .picker_cache
            .remove(context.chat_id, context.message_id)
            .await;
        delete_message_best_effort(bot, context.chat_id, context.message_id).await;
        clear_pending_default_question(bot, state, context.chat_id).await;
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

    cancel_search_prompt(bot, state, &key).await;
    state
        .picker_cache
        .remove(context.chat_id, context.message_id)
        .await;
    delete_message_best_effort(bot, context.chat_id, context.message_id).await;
    clear_pending_default_question(bot, state, context.chat_id).await;
    selection_answer(
        bot,
        query,
        &format!("✅ Model switched to {model_id}"),
        silent,
    )
    .await
    .stack()?;
    if !is_global_default_model(&model_id).await
        && let Err(e) = post_default_question(
            bot,
            context.chat_id,
            thread_id,
            &model_id,
            state,
        )
        .await
    {
        warn!("failed to post default model question: error={e}");
    }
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
    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return expire_picker_callback(bot, query, context).await;
    };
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
        return expire_picker_callback(bot, query, context).await;
    }

    drop(operation);
    answer(bot, query, &format!("Page {}/{}/", page + 1, total_pages))
        .await
        .stack()?;
    Ok(())
}

/// Refresh the catalog, post a fresh picker message, and delete the old one.
async fn refresh_picker(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    picker: ModelPicker,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return expire_picker_callback(bot, query, context).await;
    };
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
    let token = match state
        .picker_cache
        .begin_refresh(
            context.chat_id,
            context.message_id,
            cached_picker.generation,
        )
        .await
    {
        RefreshStart::Started { generation } => generation,
        RefreshStart::Missing => {
            drop(operation);
            return expire_picker_callback(bot, query, context).await;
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
            state
                .picker_cache
                .cancel_refresh(context.chat_id, context.message_id, token)
                .await;
            drop(operation);
            answer(bot, query, &format!("❌ Could not refresh models: {e}"))
                .await
                .stack()?;
            return Ok(());
        }
    };

    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return expire_picker_callback(bot, query, context).await;
    };
    if !cached_picker.refreshing || cached_picker.generation != token {
        answer(bot, query, "❌ Picker changed. Use /model again.")
            .await
            .stack()?;
        return Ok(());
    }
    let current = current_model(context.chat_id, context.thread_id, state).await;
    let filter = cached_picker.filter.clone();
    let page = cached_picker.page;
    let result = post_picker(
        bot,
        context.chat_id,
        context.thread_id,
        state,
        &current,
        PickerDraft {
            models,
            filter,
            page,
        },
    )
    .await;
    match result {
        Ok(true) => {
            drop(operation);
            answer(bot, query, "✅ Models refreshed.").await.stack()?;
            Ok(())
        }
        Ok(false) => {
            drop(operation);
            answer(bot, query, "❌ No models available.").await.stack()?;
            Ok(())
        }
        Err(e) => {
            state
                .picker_cache
                .cancel_refresh(context.chat_id, context.message_id, token)
                .await;
            drop(operation);
            answer(bot, query, &format!("❌ Could not create picker: {e}"))
                .await
                .stack()?;
            Ok(())
        }
    }
}

/// Ask for a filter and remove the old picker message.
async fn open_search(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
    thread_id: Option<ThreadId>,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let operation = state.picker_cache.lock_operation().await;
    let Some(cached_picker) = state
        .picker_cache
        .get(context.chat_id, context.message_id)
        .await
    else {
        drop(operation);
        return expire_picker_callback(bot, query, context).await;
    };
    if cached_picker.refreshing {
        answer(bot, query, "🔄 Refresh already in progress")
            .await
            .stack()?;
        return Ok(());
    }
    let key = crate::bot::state::chat_key(context.chat_id, thread_id);
    let search_reply_token = state.chat_state.begin_search_reply(&key).await;
    let prompt = match transport::send_in_with_markup(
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
        Ok(prompt) => prompt,
        Err(e) => {
            state
                .chat_state
                .cancel_search_reply_if_owner(&key, search_reply_token)
                .await;
            return Err(stacked_errors::Error::from_err(e));
        }
    };
    let set = state
        .chat_state
        .set_search_prompt(&key, search_reply_token, context.chat_id, prompt.id)
        .await;
    if set {
        schedule_search_expiry(
            bot.clone(),
            state.clone(),
            key,
            search_reply_token,
        );
    } else {
        delete_message_best_effort(bot, context.chat_id, prompt.id).await;
    }
    state
        .picker_cache
        .remove(context.chat_id, context.message_id)
        .await;
    delete_message_best_effort(bot, context.chat_id, context.message_id).await;
    drop(operation);
    answer(bot, query, "Reply to the prompt with a filter")
        .await
        .stack()?;
    Ok(())
}

/// Cancel a pending search wait and delete its prompt message.
pub(crate) async fn cancel_search_prompt(
    bot: &Client,
    state: &HandlerState,
    key: &crate::bot::state::ChatKey,
) {
    if let Some(prompt) = state.chat_state.cancel_search_reply(key).await {
        delete_message_best_effort(bot, prompt.chat_id, prompt.message_id).await;
    }
}

/// Consume one pending search reply and create a new picker message.
pub async fn consume_filter_reply(bot: &Client, msg: &Message, state: &HandlerState) -> bool {
    let chat_id = tg::chat_id(msg);
    let thread_id = tg::thread_id(msg);
    let key = crate::bot::state::chat_key(chat_id, thread_id);

    // Commands and non-text messages leave search mode and use normal dispatch.
    if crate::bot::commands::Command::parse(msg, state.bot_username.as_deref()).is_some() {
        cancel_search_prompt(bot, state, &key).await;
        return false;
    }
    let Some(text) = tg::text(msg) else {
        cancel_search_prompt(bot, state, &key).await;
        return false;
    };

    let Some(reply) = state.chat_state.take_search_reply(&key).await else {
        return false;
    };
    if let Some(prompt) = reply.prompt {
        delete_message_best_effort(bot, prompt.chat_id, prompt.message_id).await;
    }
    if reply.expired {
        return false;
    }
    delete_message_best_effort(bot, chat_id, msg.id).await;

    let filter = if text.trim() == "-" {
        None
    } else {
        Some(text.trim().to_string())
    };
    let models = match CliSession::list_models().await {
        Ok(models) => models,
        Err(e) => {
            if let Err(send_error) = transport::send_in_html(
                bot,
                chat_id,
                thread_id,
                format!("❌ Could not list models: {}", escape_html(&e.to_string())),
            )
            .await
            {
                warn!("failed to report model list error: error={send_error}");
            }
            return true;
        }
    };
    let current = current_model(chat_id, thread_id, state).await;
    let operation = state.picker_cache.lock_operation().await;
    let result = send_picker(bot, chat_id, thread_id, state, &current, models, filter).await;
    drop(operation);
    if let Err(e) = result {
        warn!("failed to send model picker: error={e}");
        if let Err(send_error) = transport::send_in_html(
            bot,
            chat_id,
            thread_id,
            format!(
                "❌ Could not create model picker: {}",
                escape_html(&e.to_string())
            ),
        )
        .await
        {
            warn!("failed to report model picker error: error={send_error}");
        }
    }
    true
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
    // Keep an extremely long catalog entry from producing an unbounded picker header.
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

/// Validate an explicit filter and post a new picker message.
/// `None` means an unfiltered picker; `Some` is an explicit search.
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
    post_picker(
        bot,
        chat_id,
        thread_id,
        state,
        current,
        PickerDraft {
            models,
            filter,
            page: 0,
        },
    )
    .await
}

struct PickerDraft {
    models: Vec<ModelInfo>,
    filter: String,
    page: usize,
}

/// Post a picker message, replace the active picker view, and delete the old message.
async fn post_picker(
    bot: &Client,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    state: &HandlerState,
    current: &str,
    draft: PickerDraft,
) -> crate::error::Result<bool> {
    let PickerDraft {
        models,
        filter,
        page,
    } = draft;
    if models.is_empty() {
        if let Some((old_chat, old_message)) =
            state.picker_cache.remove_active(chat_id, thread_id).await
        {
            delete_message_best_effort(bot, old_chat, old_message).await;
        }
        transport::send_in_html(
            bot,
            chat_id,
            thread_id,
            "🤖 <code>pi --list-models</code> reported no models.",
        )
        .await
        .stack()?;
        return Ok(false);
    }
    let mut picker = ModelPicker::new(models, filter, page, thread_id);
    let (clamped, _, _, _) = keyboard::page_slice(matching(&picker).len(), picker.page);
    picker.page = clamped;
    let (text, markup) = view(&picker, current).stack()?;
    let sent = transport::send_in_markup(bot, chat_id, thread_id, text, markup)
        .await
        .stack()?;
    let old = state
        .picker_cache
        .insert(chat_id, sent.id, thread_id, picker)
        .await;
    if let Some((old_chat, old_message)) = old {
        delete_message_best_effort(bot, old_chat, old_message).await;
    }
    schedule_picker_expiry(bot.clone(), state.clone(), chat_id, sent.id);
    Ok(true)
}

/// Models that match the picker filter, with their indices in the full list.
fn matching(picker: &ModelPicker) -> Vec<(usize, &ModelInfo)> {
    picker
        .models
        .iter()
        .enumerate()
        .filter(|(_, model)| keyboard::matches_filter(model, &picker.filter))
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
        Err(error) => {
            warn!("cannot read current model: error={error}");
            "default".to_string()
        }
    }
}

/// Best-effort removal of a Telegram message; failure does not undo state changes.
async fn delete_message_best_effort(bot: &Client, chat_id: ChatId, message_id: MessageId) {
    if let Err(e) = transport::delete_message(bot, chat_id, message_id).await {
        warn!("failed to delete message: error={e}");
    }
}

fn schedule_picker_expiry(
    bot: Client,
    state: HandlerState,
    chat_id: ChatId,
    message_id: MessageId,
) {
    smol::spawn(Compat::new(async move {
        loop {
            let Some(deadline) = state
                .picker_cache
                .deadline(chat_id, message_id)
                .await
            else {
                break;
            };
            let now = Instant::now();
            if deadline > now {
                smol::Timer::after(deadline - now).await;
            }
            match state
                .picker_cache
                .expire_if_due(chat_id, message_id)
                .await
            {
                ExpireOutcome::Removed(_) => {
                    delete_message_best_effort(&bot, chat_id, message_id).await;
                    break;
                }
                ExpireOutcome::NotDue(_) => continue,
                ExpireOutcome::Gone => break,
            }
        }
    }))
    .detach();
}

fn schedule_search_expiry(
    bot: Client,
    state: HandlerState,
    key: String,
    token: SearchReplyToken,
) {
    smol::spawn(Compat::new(async move {
        smol::Timer::after(SEARCH_REPLY_TTL).await;
        if let Some(prompt) = state
            .chat_state
            .cancel_search_reply_if_owner(&key, token)
            .await
        {
            delete_message_best_effort(&bot, prompt.chat_id, prompt.message_id).await;
        }
    }))
    .detach();
}

fn schedule_default_question_expiry(
    bot: Client,
    state: HandlerState,
    chat_id: ChatId,
    token: DefaultQuestionToken,
) {
    smol::spawn(Compat::new(async move {
        smol::Timer::after(DEFAULT_QUESTION_TTL).await;
        if let Some(question) = state
            .chat_state
            .expire_default_question(chat_id, token)
            .await
        {
            delete_message_best_effort(&bot, question.chat_id, question.message_id).await;
        }
    }))
    .detach();
}

async fn clear_pending_default_question(bot: &Client, state: &HandlerState, chat_id: ChatId) {
    if let Some(question) = state.chat_state.take_default_question(chat_id).await {
        delete_message_best_effort(bot, question.chat_id, question.message_id).await;
    }
}

async fn post_default_question(
    bot: &Client,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    model_id: &str,
    state: &HandlerState,
) -> Result<()> {
    let markup = keyboard::default_question_keyboard().stack()?;
    let sent = transport::send_in_markup(
        bot,
        chat_id,
        thread_id,
        "Make this model default?",
        markup,
    )
    .await
    .stack()?;
    let token = state
        .chat_state
        .set_default_question(chat_id, sent.id, thread_id, model_id.to_string())
        .await;
    schedule_default_question_expiry(bot.clone(), state.clone(), chat_id, token);
    Ok(())
}

async fn handle_default_callback(
    bot: &Client,
    query: &CallbackQuery,
    context: Option<CallbackContext>,
    yes: bool,
    state: &HandlerState,
) -> Result<()> {
    let Some(context) = context else {
        answer(bot, query, "❌ Question expired.").await.stack()?;
        return Ok(());
    };
    let Some(question) = state
        .chat_state
        .take_default_question_for_message(context.chat_id, context.message_id)
        .await
    else {
        answer(bot, query, "❌ Question expired.").await.stack()?;
        delete_message_best_effort(bot, context.chat_id, context.message_id).await;
        return Ok(());
    };
    let answer_text = if yes {
        match parse_model_id(&question.model_id) {
            Ok((provider, model)) => match write_default(&provider, &model).await {
                Ok(()) => format!("✅ Global default model set to {}", question.model_id),
                Err(error) => format!("❌ Could not save global default: {error}"),
            },
            Err(error) => format!("❌ {error}"),
        }
    } else {
        "Model default unchanged.".to_string()
    };
    answer(bot, query, &answer_text).await.stack()?;
    delete_message_best_effort(bot, context.chat_id, context.message_id).await;
    Ok(())
}

async fn expire_picker_callback(
    bot: &Client,
    query: &CallbackQuery,
    context: &CallbackContext,
) -> Result<()> {
    answer(bot, query, "❌ Picker expired. Use /model again.").await.stack()?;
    delete_message_best_effort(bot, context.chat_id, context.message_id).await;
    Ok(())
}

/// Acknowledge a callback without displaying a toast.
async fn answer_silent(bot: &Client, query: &CallbackQuery) {
    if let Err(error) = bot
        .execute(AnswerCallbackQuery::new(query.id.clone()))
        .await
        .map(|_: bool| ())
    {
        warn!("failed to acknowledge callback query: error={error}");
    }
}

/// Accessible picker taps report their result.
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
    use tgbot::types::{InlineKeyboardButton, InlineKeyboardButtonType};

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

    fn callback_data(button: &InlineKeyboardButton) -> &str {
        match button.button_type() {
            InlineKeyboardButtonType::CallbackData(data) => data,
            other => panic!("unexpected button type: {other:?}"),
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
    fn filtered_view_keeps_full_list_indices() {
        let (_, markup) = view(&picker("model-46", 0, 47), "default").unwrap();
        let rows: Vec<Vec<InlineKeyboardButton>> = markup.into();
        assert_eq!(
            ModelCallback::decode(callback_data(&rows[0][0])).unwrap(),
            ModelCallback::pick(46)
        );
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
    fn selection_silence_only_for_inaccessible_or_missing_cache() {
        let context = CallbackContext {
            chat_id: 1,
            message_id: 2,
            thread_id: None,
            accessible: true,
        };
        let picker = ModelPicker::default();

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
