pub mod commands;
pub mod handler;
pub mod keyboard;
pub mod prompt_inbox;
pub mod state;
pub mod transport;

use std::collections::HashMap;
use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::UpdateKind;
use tracing::{info, warn};

use crate::config::TelePiConfig;
use crate::pi::registry::SessionRegistry;

use handler::HandlerState;

/// Maximum retry attempts for 409 Conflict.
const MAX_CONFLICT_RETRIES: u32 = 5;
/// Delay between retry attempts.
const CONFLICT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// Dispatch grouping key: one Telegram conversation (chat plus optional topic).
///
/// teloxide runs updates with the same distribution key in sequence and
/// different keys concurrently. The default key is the chat id alone, which puts
/// every topic of one forum supergroup behind a single Pi turn. Keying on the
/// topic as well lets separate topics (separate Pi sessions) work at the same
/// time, while each single conversation still processes its messages one by one.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct DispatchKey {
    pub chat_id: i64,
    pub thread_id: Option<i32>,
}

/// Distribution key for one update, matching `state::chat_key` semantics.
pub fn distribution_key(update: &Update) -> Option<DispatchKey> {
    let chat_id = update.chat()?.id.0;
    let thread_id = match &update.kind {
        UpdateKind::Message(message)
        | UpdateKind::EditedMessage(message)
        | UpdateKind::ChannelPost(message)
        | UpdateKind::EditedChannelPost(message) => message.thread_id.map(|thread| thread.0.0),
        UpdateKind::CallbackQuery(query) => query
            .message
            .as_ref()
            .and_then(|message| message.regular_message())
            .and_then(|message| message.thread_id.map(|thread| thread.0.0)),
        _ => None,
    };
    Some(DispatchKey { chat_id, thread_id })
}

/// Build and run the Telegram bot.
pub async fn run(config: TelePiConfig) -> anyhow::Result<()> {
    // Build shared HTTP client with timeouts and proxy
    let mut http_builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120));
    if let Some(ref proxy) = config.proxy {
        match reqwest::Proxy::all(proxy) {
            Ok(p) => { http_builder = http_builder.proxy(p); }
            Err(e) => {
                warn!(proxy = %proxy, error = %e, "invalid proxy, ignoring");
            }
        }
    }
    let http_client = http_builder.build()
        .unwrap_or_else(|_| reqwest::Client::new());

    // Bot uses the same proxy-aware client
    let bot = Bot::with_client(&config.telegram_bot_token, http_client.clone());
    let config = Arc::new(config);

    // Startup: retry until Telegram is reachable (network/proxy may be temporarily down)
    {
        use std::time::Duration;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let result = async {
                bot.delete_webhook().send().await?;
                info!("cleared existing webhook");
                commands::register_menu(&bot).await?;
                info!("registered telegram bot commands");
                Ok::<(), anyhow::Error>(())
            }.await;

            match result {
                Ok(()) => break,
                Err(e) => {
                    let delay = Duration::from_secs(4u64.saturating_pow(attempt.min(6)));
                    warn!(
                        error = %e,
                        attempt = attempt,
                        retry_in = %format!("{}s", delay.as_secs()),
                        "startup failed, retrying..."
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    let sessions = SessionRegistry::new(config.clone());
    let chat_state = state::BotChatState::new();

    let handler_state = HandlerState {
        config: config.clone(),
        sessions,
        chat_state,
        http: http_client,
        model_lists: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
    };

    let message_handler = Update::filter_message()
        .branch(
            dptree::entry()
                .filter_command::<commands::Command>()
                .endpoint(commands::dispatch),
        )
        .branch(
            dptree::filter(|msg: Message| msg.voice().is_some() || msg.audio().is_some())
                .endpoint(handler::voice_handler),
        )
        .branch(
            dptree::filter(|msg: Message| msg.photo().is_some() || msg.document().is_some())
                .endpoint(handler::photo_handler),
        )
        .branch(
            dptree::filter(|msg: Message| msg.text().is_some())
                .endpoint(handler::text_handler),
        );

    let callback_handler = Update::filter_callback_query()
        .endpoint(commands::model::handle_model_callback);

    let handler = dptree::entry()
        .branch(message_handler)
        .branch(callback_handler);
    // Start prompt inbox polling if configured
    let _inbox_handle = prompt_inbox::start_prompt_inbox_polling(
        config.clone(),
        handler_state.clone(),
    );
    // Retry loop for 409 Conflict (another bot instance polling)
    let mut attempt = 0;
    loop {
        attempt += 1;
        info!(attempt, "starting bot polling");

        let mut dispatcher = Dispatcher::builder(bot.clone(), handler.clone())
            .dependencies(dptree::deps![handler_state.clone()])
            .distribution_function(distribution_key)
            .enable_ctrlc_handler()
            .build();

        dispatcher.dispatch().await;

        // If we reach here, polling stopped. Check if we should retry.
        if attempt >= MAX_CONFLICT_RETRIES {
            warn!(attempts = attempt, "polling stopped after max retries");
            break;
        }

        info!(
            attempt,
            delay_secs = CONFLICT_RETRY_DELAY.as_secs(),
            "polling stopped, retrying after delay"
        );
        tokio::time::sleep(CONFLICT_RETRY_DELAY).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Update {
        serde_json::from_str(json).expect("valid update json")
    }

    fn topic_message(update_id: u64, thread_id: i32) -> Update {
        parse(&format!(
            r#"{{"update_id":{update_id},"message":{{"message_id":{thread_id},"date":1700000000,"chat":{{"id":-1001,"type":"supergroup","title":"T","is_forum":true}},"message_thread_id":{thread_id},"is_topic_message":true,"text":"hi"}}}}"#
        ))
    }

    #[test]
    fn distribution_key_separates_topics_of_one_chat() {
        let first = distribution_key(&topic_message(1, 4)).expect("key");
        let second = distribution_key(&topic_message(2, 7)).expect("key");
        assert_eq!(first.chat_id, second.chat_id);
        assert_ne!(first, second);
    }

    #[test]
    fn distribution_key_groups_the_same_topic() {
        let first = distribution_key(&topic_message(1, 4)).expect("key");
        let second = distribution_key(&topic_message(2, 4)).expect("key");
        assert_eq!(first, second);
    }

    #[test]
    fn distribution_key_falls_back_to_chat_without_topic() {
        let update = parse(
            r#"{"update_id":3,"message":{"message_id":1,"date":1700000000,"chat":{"id":42,"type":"private","first_name":"A"},"text":"hi"}}"#,
        );
        assert_eq!(
            distribution_key(&update),
            Some(DispatchKey { chat_id: 42, thread_id: None })
        );
    }
}
