pub mod commands;
pub mod handler;
pub mod keyboard;
pub mod progress;
pub mod prompt_inbox;
pub mod state;
pub mod status;
pub mod tg;
pub mod topic;
pub mod transport;

use std::collections::HashMap;
use std::sync::Arc;

use async_compat::Compat;
use log::{info, warn};
use tgbot::handler::{LongPoll, UpdateHandler};
use tgbot::types::{CallbackQuery, DeleteWebhook, GetBot, Message, Update, UpdateType};

use crate::config::TgpiConfig;
use crate::pi::registry::SessionRegistry;
use crate::store::ChatStore;

use handler::HandlerState;

/// Maximum retry attempts before giving up on polling.
const MAX_POLL_RETRIES: u32 = 5;
/// Delay between polling retries.
const POLL_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// Update handler: hands every update to a task so one conversation cannot
/// block another, while the busy state keeps a single chat sequential.
#[derive(Clone)]
struct BotHandler {
    tg: tgbot::api::Client,
    state: HandlerState,
}

impl UpdateHandler for BotHandler {
    async fn handle(&self, update: Update) {
        let this = self.clone();
        // Every spawned task needs its own Compat wrapper: the smol worker that
        // polls it has no Tokio reactor, and tgbot/reqwest need one.
        smol::spawn(Compat::new(async move {
            this.dispatch(update).await;
        }))
        .detach();
    }
}

impl BotHandler {
    async fn dispatch(&self, update: Update) {
        match update.update_type {
            UpdateType::Message(msg) => self.dispatch_message(&msg).await,
            UpdateType::CallbackQuery(query) => self.dispatch_callback(&query).await,
            _ => {}
        }
    }

    async fn dispatch_message(&self, msg: &Message) {
        let service = tg::pinned_message_id(msg).is_some() || tg::topic_name(msg).is_some();
        if !tg::message_sender_allowed(
            msg,
            &self.state.config.telegram_allowed_user_ids,
            service,
        ) {
            if let Err(e) = transport::send_in(
                &self.tg,
                tg::chat_id(msg),
                tg::thread_id(msg),
                "⛔ You are not authorized.",
            )
            .await
            {
                warn!("failed to send authorization error: error={e}");
            }
            return;
        }

        // Service messages that only mirror bot actions: the pin notice is deleted, and a
        // topic title is kept for the rename check. Neither is a prompt.
        if let Some(pinned) = tg::pinned_message_id(msg) {
            status::drop_pin_notice(&self.tg, &self.state, msg, pinned).await;
            return;
        }
        if let Some(name) = tg::topic_name(msg) {
            let key = state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
            topic::remember(&self.state, &key, name).await;
            return;
        }

        // A reply to the /model search prompt is a filter, never a prompt for pi.
        if commands::model::consume_filter_reply(&self.tg, msg, &self.state).await {
            return;
        }

        let result = match commands::Command::parse(msg, self.state.bot_username.as_deref()) {
            Some(cmd) => commands::dispatch(&self.tg, msg, cmd, &self.state).await,
            None if tg::is_voice(msg) => handler::voice_handler(&self.tg, msg, &self.state).await,
            None if tg::is_image(msg) => handler::photo_handler(&self.tg, msg, &self.state).await,
            None if tg::text(msg).is_some() => {
                handler::text_handler(&self.tg, msg, &self.state).await
            }
            None => Ok(()),
        };

        if let Err(e) = result {
            warn!("update handling failed: error={}", e);
        }
    }

    async fn dispatch_callback(&self, query: &CallbackQuery) {
        if !tg::callback_sender_allowed(query, &self.state.config.telegram_allowed_user_ids) {
            if let Err(e) = commands::model::answer(
                &self.tg,
                query,
                "⛔ You are not authorized.",
            )
            .await
            {
                warn!("failed to answer unauthorized callback: error={e}");
            }
            return;
        }
        if let Err(e) = commands::model::handle_model_callback(&self.tg, query, &self.state).await {
            warn!("callback handling failed: error={}", e);
        }
    }
}

/// Build and run the Telegram bot.
pub async fn run(config: TgpiConfig) -> crate::error::Result<()> {
    // Build shared HTTP client with timeouts and proxy
    let mut http_builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120));
    if let Some(ref proxy) = config.proxy {
        match reqwest::Proxy::all(proxy) {
            Ok(p) => {
                http_builder = http_builder.proxy(p);
            }
            Err(e) => {
                warn!("invalid proxy, ignoring: proxy={} error={}", proxy, e);
            }
        }
    }
    let http_client = http_builder
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let tg = tgbot::api::Client::new(config.telegram_bot_token.clone())
        .map_err(|e| crate::error::TgpiError::Telegram(format!("bad bot token: {e}")))?;
    let config = Arc::new(config);

    // Startup: retry until Telegram is reachable (network/proxy may be temporarily down)
    let bot_username: Option<String> = {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let result = async {
                tg.execute(DeleteWebhook::default()).await?;
                info!("cleared existing webhook");
                commands::register_menu(&tg).await?;
                info!("registered telegram bot commands");
                // Our own @username: a command addressed to another bot is not ours.
                let username = match tg.execute(GetBot).await {
                    Ok(bot) => bot.username,
                    Err(e) => {
                        warn!(
                            "cannot read the bot username, commands addressed to another bot are accepted: error={}",
                            e
                        );
                        None
                    }
                };
                Ok::<_, crate::error::TgpiError>(username)
            }
            .await;

            match result {
                Ok(username) => break username,
                Err(e) => {
                    let delay = std::time::Duration::from_secs(4u64.saturating_pow(attempt.min(6)));
                    warn!(
                        "startup failed, retrying...: error={} attempt={} retry_in={}",
                        e,
                        attempt,
                        delay.as_secs()
                    );
                    smol::Timer::after(delay).await;
                }
            }
        }
    };

    let store = Arc::new(ChatStore::load(ChatStore::default_path()));
    let sessions = SessionRegistry::new(config.clone(), store.clone());
    let chat_state = state::BotChatState::new();

    let handler_state = HandlerState {
        config: config.clone(),
        sessions,
        chat_state,
        http: http_client,
        model_pickers: Arc::new(smol::lock::Mutex::new(HashMap::new())),
        store,
        bot_username,
    };

    let bot_handler = BotHandler {
        tg: tg.clone(),
        state: handler_state,
    };

    // Start prompt inbox polling if configured
    if let Some(task) =
        prompt_inbox::start_prompt_inbox_polling(config.clone(), bot_handler.state.clone())
    {
        task.detach();
    }

    let mut attempt = 0;
    loop {
        attempt += 1;
        info!("starting bot polling: attempt={}", attempt);

        LongPoll::new(tg.clone(), bot_handler.clone()).run().await;

        if attempt >= MAX_POLL_RETRIES {
            warn!("polling stopped after max retries: attempts={}", attempt);
            break;
        }

        info!(
            "polling stopped, retrying after delay: attempt={} delay_secs={}",
            attempt,
            POLL_RETRY_DELAY.as_secs()
        );
        smol::Timer::after(POLL_RETRY_DELAY).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chat_key_from_update_message() {
        let update: Update = serde_json::from_str(
            r#"{"update_id":1,"message":{"message_id":3,"date":1700000000,"chat":{"id":-1001,"type":"supergroup","title":"T","is_forum":true},"message_thread_id":7,"is_topic_message":true,"from":{"id":5,"is_bot":false,"first_name":"A"},"text":"hi"}}"#,
        )
        .expect("valid update json");
        let UpdateType::Message(msg) = update.update_type else {
            panic!("expected a message update")
        };
        assert_eq!(tg::chat_id(&msg), -1001);
        assert_eq!(tg::thread_id(&msg), Some(7));
        assert_eq!(tg::user_id(&msg), Some(5));
        assert_eq!(tg::text(&msg), Some("hi"));
    }

    /// The bot's own username, as `getMe` reports it.
    const ME: Option<&str> = Some("mauliebot");

    /// Build a message; `entities` is the raw JSON of the `entities` field.
    fn message(text: &str, entities: Option<&str>) -> Message {
        let text = serde_json::to_string(text).expect("json text");
        let entities = match entities {
            Some(entities) => format!(r#","entities":{entities}"#),
            None => String::new(),
        };
        serde_json::from_str(&format!(
            r#"{{"message_id":1,"date":1700000000,"chat":{{"id":-1001,"type":"supergroup","title":"T","is_forum":true}},"message_thread_id":7,"is_topic_message":true,"from":{{"id":5,"is_bot":false,"first_name":"A"}},"text":{text}{entities}}}"#
        ))
        .expect("valid message json")
    }

    /// A message whose leading word Telegram marked as a `bot_command`.
    fn command(text: &str) -> Message {
        let length = text
            .split_whitespace()
            .next()
            .map_or(0, |head| head.encode_utf16().count());
        message(
            text,
            Some(&format!(
                r#"[{{"type":"bot_command","offset":0,"length":{length}}}]"#
            )),
        )
    }

    #[test]
    fn test_sender_authorization() {
        let msg = message("hello", None);
        assert_eq!(tg::sender_user_id(&msg), Some(5));
        assert!(tg::message_sender_allowed(&msg, &[5], false));
        assert!(!tg::message_sender_allowed(&msg, &[6], false));
        assert!(!tg::message_sender_allowed(&msg, &[6], true));

        let chat_msg: Message = serde_json::from_str(
            r#"{"message_id":1,"date":1700000000,"chat":{"id":-1001,"type":"supergroup","title":"T"},"sender_chat":{"id":-1001,"type":"supergroup","title":"T"},"text":"hello"}"#,
        )
        .expect("valid chat message");
        assert_eq!(tg::sender_user_id(&chat_msg), None);
        assert!(!tg::message_sender_allowed(&chat_msg, &[], false));
        assert!(!tg::message_sender_allowed(&chat_msg, &[], true));

        let system_msg: Message = serde_json::from_str(
            r#"{"message_id":1,"date":1700000000,"chat":{"id":-1001,"type":"supergroup","title":"T"},"text":"hello"}"#,
        )
        .expect("valid system message");
        assert!(!tg::message_sender_allowed(&system_msg, &[], false));
        assert!(tg::message_sender_allowed(&system_msg, &[], true));

        let bot_msg: Message = serde_json::from_str(
            r#"{"message_id":1,"date":1700000000,"chat":{"id":-1001,"type":"supergroup","title":"T"},"from":{"id":99,"is_bot":true,"first_name":"Bot"},"text":"hello"}"#,
        )
        .expect("valid bot message");
        assert!(!tg::message_sender_allowed(&bot_msg, &[99], false));
        assert!(tg::message_sender_allowed(&bot_msg, &[], true));
    }

    #[test]
    fn test_callback_sender_authorization() {
        let query: CallbackQuery = serde_json::from_str(
            r#"{"id":"q","from":{"id":5,"is_bot":false,"first_name":"A"},"data":"model_0"}"#,
        )
        .expect("valid callback query");
        assert!(tg::callback_sender_allowed(&query, &[5]));
        assert!(!tg::callback_sender_allowed(&query, &[6]));

        let bot_query: CallbackQuery = serde_json::from_str(
            r#"{"id":"q","from":{"id":99,"is_bot":true,"first_name":"Bot"},"data":"model_0"}"#,
        )
        .expect("valid bot callback query");
        assert!(!tg::callback_sender_allowed(&bot_query, &[99]));
    }

    #[test]
    fn test_commands_parse() {
        assert_eq!(
            commands::Command::parse(&command("/model"), ME),
            Some(commands::Command::Model)
        );
        assert_eq!(
            commands::Command::parse(&command("/model@mauliebot gpt"), ME),
            Some(commands::Command::Model)
        );
        assert_eq!(commands::Command::parse(&message("hello", None), ME), None);
        assert_eq!(commands::Command::parse(&command("/nope"), ME), None);
        assert_eq!(commands::Command::parse(&command("//new"), ME), None);
        assert_eq!(commands::Command::parse(&command("/"), ME), None);
        assert_eq!(
            commands::Command::parse(&command("/NEW"), ME),
            Some(commands::Command::New)
        );
    }

    /// Only a `bot_command` entity makes a message a command: a prompt that
    /// merely opens with a command word must reach pi, not `cmd_new`.
    #[test]
    fn test_commands_parse_requires_entity() {
        for text in [
            "new task please",
            "new",
            "abort please",
            "help me",
            "context?",
        ] {
            assert_eq!(
                commands::Command::parse(&message(text, None), ME),
                None,
                "{text}"
            );
        }
        assert_eq!(
            commands::Command::parse(&command("/new"), ME),
            Some(commands::Command::New)
        );
    }

    #[test]
    fn test_commands_parse_rejects_nonzero_entity_offset() {
        let msg = message(
            "Explain /new before I use it",
            Some(r#"[{"type":"bot_command","offset":8,"length":4}]"#),
        );
        assert_eq!(commands::Command::parse(&msg, ME), None);
    }

    /// A command addressed to another bot is not ours.
    #[test]
    fn test_commands_parse_recipient() {
        assert_eq!(
            commands::Command::parse(&command("/new@mauliebot"), ME),
            Some(commands::Command::New)
        );
        assert_eq!(
            commands::Command::parse(&command("/new@MAULIEBOT"), ME),
            Some(commands::Command::New)
        );
        assert_eq!(
            commands::Command::parse(&command("/new@otherbot"), ME),
            None
        );
        // No `bot_command` entity: not a command at all.
        assert_eq!(
            commands::Command::parse(&message("/new@otherbot", None), ME),
            None
        );
        // An unknown own username stays permissive instead of dropping every command.
        assert_eq!(
            commands::Command::parse(&command("/new@otherbot"), None),
            Some(commands::Command::New)
        );
    }
}
