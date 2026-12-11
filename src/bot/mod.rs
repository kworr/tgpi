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
use tgbot::types::{CallbackQuery, DeleteWebhook, Message, Update, UpdateType};

use crate::config::TelePiConfig;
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

        let result = match tg::text(msg).and_then(commands::Command::parse) {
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
        if let Err(e) = commands::model::handle_model_callback(&self.tg, query, &self.state).await {
            warn!("callback handling failed: error={}", e);
        }
    }
}

/// Build and run the Telegram bot.
pub async fn run(config: TelePiConfig) -> crate::error::Result<()> {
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
        .map_err(|e| crate::error::TelePiError::Telegram(format!("bad bot token: {e}")))?;
    let config = Arc::new(config);

    // Startup: retry until Telegram is reachable (network/proxy may be temporarily down)
    {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let result = async {
                tg.execute(DeleteWebhook::default()).await?;
                info!("cleared existing webhook");
                commands::register_menu(&tg).await?;
                info!("registered telegram bot commands");
                Ok::<(), crate::error::TelePiError>(())
            }
            .await;

            match result {
                Ok(()) => break,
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
    }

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

    #[test]
    fn test_commands_parse() {
        assert_eq!(
            commands::Command::parse("/model"),
            Some(commands::Command::Model)
        );
        assert_eq!(
            commands::Command::parse("/model@mauliebot gpt"),
            Some(commands::Command::Model)
        );
        assert_eq!(commands::Command::parse("hello"), None);
        assert_eq!(commands::Command::parse("/nope"), None);
    }

    /// A prompt that merely opens with a command word is not a command.
    #[test]
    fn test_commands_parse_requires_slash() {
        assert_eq!(
            commands::Command::parse("/new"),
            Some(commands::Command::New)
        );
        assert_eq!(
            commands::Command::parse("/NEW"),
            Some(commands::Command::New)
        );
        assert_eq!(commands::Command::parse("new task please"), None);
        assert_eq!(commands::Command::parse("new"), None);
        assert_eq!(commands::Command::parse("abort please"), None);
        assert_eq!(commands::Command::parse("help me"), None);
        assert_eq!(commands::Command::parse("context?"), None);
        assert_eq!(commands::Command::parse("/"), None);
        assert_eq!(commands::Command::parse("//new"), None);
    }
}
