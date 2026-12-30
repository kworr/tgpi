pub mod actor;
pub mod commands;
pub mod handler;
pub mod keyboard;
pub mod outbox;
pub mod picker;
pub mod progress;
pub mod router;
pub mod state;
pub mod status;
mod temp_file;
pub mod tg;
mod tool_state;
pub mod topic;
pub mod transport;
pub mod turn;
mod update_handler;

#[cfg(test)]
use std::future::Future;
use std::sync::Arc;

use log::{error, info, warn};
use stacked_errors::StackableErr;
use tgbot::handler::{LongPoll, LongPollOptions};
use tgbot::types::{DeleteWebhook, GetBot};

use crate::config::TgpiConfig;
use crate::conversation::ThreadId;
use crate::error::Result;
use crate::pi::registry::SessionRegistry;
use crate::store::ChatStore;

use handler::HandlerState;
use update_handler::BotHandler;

/// Maximum retry attempts before giving up on polling.
const MAX_POLL_RETRIES: u32 = 5;
/// Delay between polling retries.
const POLL_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

fn recovery_target(key: &router::ConversationKey) -> (i64, ThreadId) {
    match key {
        router::ConversationKey::Telegram {
            chat_id,
            message_thread_id,
        } => (*chat_id, *message_thread_id),
    }
}

#[cfg(test)]
async fn report_recovery_with<F, Fut>(
    key: router::ConversationKey,
    reason: String,
    send: F,
) -> Result<()>
where
    F: FnOnce(i64, ThreadId, String) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let (chat_id, thread_id) = recovery_target(&key);
    let report = crate::error::fail(reason);
    let text = crate::error::to_friendly_error(&report);
    let sent = send(chat_id, thread_id, text.clone()).await;
    error!("{text}");
    if let Err(error) = sent {
        eprintln!("actor recovery report failed for key={key:?}: {error}; reason={text}");
    }
    Ok(())
}

async fn report_recovery(
    outbox: &outbox::Outbox,
    bot: &tgbot::api::Client,
    key: router::ConversationKey,
    reason: String,
    private_topics_enabled: bool,
) -> Result<()> {
    let (chat_id, thread_id) = recovery_target(&key);
    let report = crate::error::fail(reason);
    let text = crate::error::to_friendly_error(&report);
    outbox.send_error(
        bot,
        chat_id,
        transport::thread_field(chat_id, thread_id, private_topics_enabled),
        text.clone(),
    );
    error!("{text}");
    Ok(())
}

async fn fetch_bot_settings(
    tg: &tgbot::api::Client,
) -> crate::error::Result<(Option<String>, bool)> {
    let bot = tg
        .execute(GetBot)
        .await
        .stack_err("failed to read bot settings")?;
    Ok((bot.username, bot.has_topics_enabled))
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
        .stack_err("failed to build HTTP client")?;

    let tg = transport::client(http_client.clone(), &config.telegram_bot_token);
    let config = Arc::new(config);

    // Startup: retry until Telegram is reachable (network/proxy may be temporarily down)
    let (bot_username, private_topics_enabled): (Option<String>, bool) = {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let result = async {
                tg.execute(DeleteWebhook::default()).await.stack()?;
                info!("cleared existing webhook");
                commands::register_menu(&tg).await?;
                info!("registered telegram bot commands");
                // Our own @username: a command addressed to another bot is not ours.
                // Private topic mode decides how private chats receive thread IDs.
                fetch_bot_settings(&tg).await
            }
            .await;

            match result {
                Ok(settings) => break settings,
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
    // Forget sessions nobody has used for the configured retention period, together
    // with their files.
    store
        .prune_sessions(
            config.session_retention_days,
            config.pi_session_path.as_deref(),
        )
        .await;
    let sessions = SessionRegistry::new(config.clone(), store.clone());
    let chat_state = state::BotChatState::new();
    let tool_state =
        tool_state::ToolStateStore::with_ttl(tool_state::tool_state_ttl(config.pi_timeout_secs));

    let handler_state = HandlerState {
        config: config.clone(),
        sessions: sessions.control_only(),
        chat_state: chat_state.clone(),
        http: http_client,
        picker_cache: picker::PickerCache::default(),
        tool_state: tool_state.clone(),
        store,
        outbox: outbox::Outbox::default(),
        bot_username,
        private_topics_enabled,
    };

    let actor_bot = tg.clone();
    let actor_state = handler_state.clone();
    let actor_sessions = sessions.clone();
    let stop_chat_state = chat_state.clone();
    let stop_bot = tg.clone();
    let stop_outbox = handler_state.outbox.clone();
    let report_bot = tg.clone();
    let report_outbox = handler_state.outbox.clone();
    let report_private_topics = private_topics_enabled;
    let shutdown_outbox = handler_state.outbox.clone();
    let watchdog =
        std::time::Duration::from_secs(config.pi_timeout_secs.saturating_mul(3).saturating_add(60));
    let router: router::Router<actor::BotUpdate> = router::Router::spawn_with_recovery(
        move |ctx, rx| {
            let bot = actor_bot.clone();
            let mut state = actor_state.clone();
            state.sessions = actor_sessions.fork();
            async move { actor::run(ctx, rx, bot, state).await }
        },
        router::DEFAULT_MAINTENANCE_INTERVAL,
        watchdog,
        move |ctx| {
            let chat_state = stop_chat_state.clone();
            let bot = stop_bot.clone();
            let outbox = stop_outbox.clone();
            async move {
                ctx.stop();
                let key = actor::chat_key(ctx.key());
                handler::clear_tracked_reaction(&outbox, &bot, &chat_state, &key).await;
            }
        },
        move |key, _generation, reason, _range| {
            let bot = report_bot.clone();
            let outbox = report_outbox.clone();
            async move {
                report_recovery(&outbox, &bot, key, reason, report_private_topics).await
            }
        },
    );
    let bot_handler = BotHandler::new(tg.clone(), handler_state, router.handle());

    let (tool_maintenance_stop_tx, tool_maintenance_stop_rx) = smol::channel::bounded(1);
    let maintenance_tool_state = tool_state.clone();
    let tool_maintenance_task = smol::spawn(async move {
        loop {
            let stop = smol::future::or(
                async {
                    smol::Timer::after(router::DEFAULT_MAINTENANCE_INTERVAL).await;
                    false
                },
                async {
                    if let Err(error) = tool_maintenance_stop_rx.recv().await {
                        warn!("tool maintenance stop channel closed: error={error}");
                    }
                    true
                },
            )
            .await;
            if stop {
                break;
            }
            maintenance_tool_state.purge();
        }
    });

    let mut attempt = 0;
    loop {
        attempt += 1;
        info!("starting bot polling: attempt={}", attempt);

        LongPoll::new(tg.clone(), bot_handler.clone())
            .with_options(LongPollOptions::default().with_concurrency_limit(1))
            .run()
            .await;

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

    if let Err(error) = tool_maintenance_stop_tx.try_send(()) {
        warn!("cannot stop tool maintenance task: error={error}");
    }
    tool_maintenance_task.await;
    router.shutdown().await;
    shutdown_outbox
        .drain_functional(&tg, std::time::Duration::from_secs(5))
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tgbot::types::{CallbackQuery, Message, Update, UpdateType};

    #[test]
    fn bot_settings_lookup_errors_are_propagated() {
        use crate::bot::actor::tests::{loopback_client, write_json_response};
        use smol::io::AsyncReadExt;

        smol::block_on(async_compat::Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("settings listener");
            let address = listener.local_addr().expect("settings address");
            let responses = [
                r#"{"ok":false,"error_code":500,"description":"temporary failure"}"#,
                r#"{"ok":true,"result":{"id":1,"is_bot":true,"first_name":"Test","username":"testbot","allows_users_to_create_topics":true,"can_connect_to_business":false,"can_join_groups":true,"can_manage_bots":false,"can_read_all_group_messages":false,"has_main_web_app":false,"has_topics_enabled":true,"has_topic_sidebar":false,"needs_inline_query_location":false,"supports_guest_queries":false,"supports_inline_queries":false,"supports_join_request_queries":false}}"#,
            ];
            let server = smol::spawn(async move {
                let mut requests = Vec::new();
                for body in responses {
                    let (mut stream, _) = listener.accept().await.expect("settings connection");
                    let mut buffer = [0u8; 1024];
                    let read = stream.read(&mut buffer).await.expect("read settings request");
                    requests.push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                    write_json_response(&mut stream, body)
                        .await
                        .expect("write settings response");
                }
                requests
            });
            let bot = loopback_client(address);

            let error = fetch_bot_settings(&bot)
                .await
                .expect_err("GetBot error must propagate");
            assert!(
                error.iter().any(|item| item.to_string().contains("temporary failure")),
                "{error}"
            );
            let (username, topics) = fetch_bot_settings(&bot).await.expect("GetBot success");
            assert_eq!(username.as_deref(), Some("testbot"));
            assert!(topics);

            let requests = server.await;
            assert!(requests.iter().all(|request| request.contains("getMe")));
        }));
    }

    #[test]
    fn recovery_report_uses_the_originating_thread_and_accepts_stderr_fallback() {
        smol::block_on(async {
            let key = router::ConversationKey::Telegram {
                chat_id: -1001,
                message_thread_id: 20,
            };
            let result =
                report_recovery_with(key, "boom".to_string(), |chat, thread, _| async move {
                    assert_eq!(chat, -1001);
                    assert_eq!(thread, 20);
                    Err(crate::error::fail("Telegram unavailable"))
                })
                .await;
            assert!(result.is_ok());
        });
    }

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
        assert_eq!(tg::thread_id(&msg, false), Some(7));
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
        assert_eq!(
            commands::Command::parse(&command("/clear"), ME),
            Some(commands::Command::Clear)
        );
    }

    /// Only a `bot_command` entity makes a message a command: a prompt that
    /// merely opens with a command word must reach pi, not `cmd_clear`.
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
