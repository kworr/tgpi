use std::future::Future;

use async_compat::Compat;
use log::{error, warn};
use serde_json::Value;
use tgbot::api::Client;
use tgbot::handler::UpdateHandler;
use tgbot::types::{
    CallbackQuery, Chat, MaybeInaccessibleMessage, Message, Update, UpdateType,
};

use crate::conversation::GENERAL_THREAD_ID;

use super::actor::BotUpdate;
use super::handler::HandlerState;
use super::router::{ConversationKey, OutgoingAction, RouterHandle};
use super::{commands, handler, tg, transport};
use crate::error::{Result, fail, to_friendly_error};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlAction {
    Route,
    Ignore,
    GeneralStart,
    GeneralHelp,
    GeneralModel,
    GeneralReject,
    CreateTopic,
}

const FORUM_REQUIRED: &str = "❌ tgpi requires a forum supergroup. Enable Topics in group settings and grant the bot can_manage_topics.";

#[derive(Clone)]
pub(crate) struct BotHandler {
    tg: Client,
    state: HandlerState,
    router: RouterHandle<BotUpdate>,
}

impl BotHandler {
    pub(crate) fn new(tg: Client, state: HandlerState, router: RouterHandle<BotUpdate>) -> Self {
        Self { tg, state, router }
    }

    async fn dispatch(&self, update: Update) {
        match update.update_type {
            UpdateType::Message(message) => self.dispatch_message(*message).await,
            UpdateType::CallbackQuery(query) => self.dispatch_callback(*query).await,
            _ => {}
        }
    }

    async fn dispatch_message(&self, message: Message) {
        let service =
            tg::pinned_message_id(&message).is_some() || tg::topic_name(&message).is_some();
        if !tg::message_sender_allowed(
            &message,
            &self.state.config.telegram_allowed_user_ids,
            service,
        ) {
            self.reject_message(&message).await;
            return;
        }

        let key = match conversation_key(&message.chat, self.state.thread_id(&message)) {
            Ok(key) => key,
            Err(error) => {
                self.send_message_error(&message, None, &to_friendly_error(&error))
                    .await;
                return;
            }
        };

        if let Some(pinned) = tg::pinned_message_id(&message) {
            self.state.outbox.drop_pin_notice(
                &self.tg,
                &self.state.store,
                tg::chat_id(&message),
                message.id,
                pinned,
            );
            return;
        }
        let command = commands::Command::parse(&message, self.state.bot_username.as_deref());
        if key.is_general() {
            let chat_key = crate::bot::state::chat_key(key.chat_id(), key.thread_id());
            if command.is_some() {
                // Leave search mode, but only in the ordered outbound queue: a filter
                // reply that arrived first must still be consumed and answered, and
                // cancelling inline would drop it before the queued consumer runs.
                let bot = self.tg.clone();
                let state = self.state.clone();
                self.outgoing(None, async move {
                    commands::model::cancel_search_prompt(&bot, &state, &chat_key).await;
                    Ok::<Value, stacked_errors::Error>(Value::Null)
                })
                .await;
            } else if should_consume_general_search(
                &key,
                command,
                self.state.chat_state.has_search_reply(&chat_key).await,
            ) {
                let bot = self.tg.clone();
                let state = self.state.clone();
                self.outgoing(None, async move {
                    commands::model::consume_filter_reply(&bot, &message, &state).await;
                    Ok::<Value, stacked_errors::Error>(Value::Null)
                })
                .await;
                return;
            }
        }
        match control_action(&key, command) {
            ControlAction::Route => {}
            ControlAction::Ignore => return,
            ControlAction::CreateTopic => {
                self.create_topic(key, message).await;
                return;
            }
            action => {
                self.dispatch_general(message, action).await;
                return;
            }
        }

        let update = if tg::topic_name(&message).is_some() {
            BotUpdate::TopicName(message)
        } else if let Some(command) = command {
            BotUpdate::Command { message, command }
        } else if tg::is_voice(&message) {
            BotUpdate::Voice(message)
        } else if tg::is_image(&message) {
            BotUpdate::Photo(message)
        } else if tg::text(&message).is_some() {
            BotUpdate::Text(message)
        } else {
            BotUpdate::Other(message)
        };
        self.route(key, update).await;
    }

    async fn create_topic(&self, key: ConversationKey, message: Message) {
        let bot = self.tg.clone();
        let router = self.router.clone();
        let outbox = self.state.outbox.clone();
        let chat_id = tg::chat_id(&message);
        let thread_id = self.state.thread_id(&message);
        self.outgoing(Some(key), async move {
            if let Err(error) = create_topic_and_route(&outbox, &bot, &router, chat_id).await {
                let report = error.add_err("Could not create topic");
                if let Err(report_error) =
                    handler::report_error(&outbox, &bot, chat_id, thread_id, &report).await
                {
                    error!("failed to report topic creation error: {report_error}");
                }
            }
            Ok::<Value, stacked_errors::Error>(Value::Null)
        })
        .await;
    }

    async fn dispatch_general(&self, message: Message, action: ControlAction) {
        match action {
            ControlAction::GeneralStart => {
                let bot = self.tg.clone();
                let outbox = self.state.outbox.clone();
                let private_topics_enabled = self.state.private_topics_enabled;
                self.outgoing(None, async move {
                    commands::send_general_start(&outbox, &bot, &message, private_topics_enabled)
                        .await
                        .map(|_| Value::Null)
                })
                .await;
            }
            ControlAction::GeneralHelp => {
                let bot = self.tg.clone();
                let outbox = self.state.outbox.clone();
                let private_topics_enabled = self.state.private_topics_enabled;
                self.outgoing(None, async move {
                    commands::send_help(&outbox, &bot, &message, private_topics_enabled)
                        .await
                        .map(|_| Value::Null)
                })
                .await;
            }
            ControlAction::GeneralModel => {
                let bot = self.tg.clone();
                let state = self.state.clone();
                self.outgoing(None, async move {
                    commands::model::cmd_model(&bot, &message, &state)
                        .await
                        .map(|_| Value::Null)
                })
                .await;
            }
            ControlAction::GeneralReject => {
                self.send_message_error(
                    &message,
                    None,
                    "❌ This command is not available in General.",
                )
                .await;
            }
            ControlAction::Route | ControlAction::Ignore | ControlAction::CreateTopic => {
                unreachable!("non-General control action")
            }
        }
    }

    async fn dispatch_callback(&self, query: CallbackQuery) {
        if !tg::callback_sender_allowed(&query, &self.state.config.telegram_allowed_user_ids) {
            self.reject_callback(query, None, "⛔ You are not authorized.")
                .await;
            return;
        }
        let key = self.callback_key(&query).await;
        match key {
            Ok(Some(key)) if key.is_general() => {
                let bot = self.tg.clone();
                let state = self.state.clone();
                self.outgoing(None, async move {
                    commands::model::handle_model_callback(&bot, &query, &state)
                        .await
                        .map(|_| Value::Null)
                })
                .await;
            }
            Ok(Some(key)) => self.route(key, BotUpdate::Callback(query)).await,
            Ok(None) => {
                let bot = self.tg.clone();
                let state = self.state.clone();
                self.outgoing(None, async move {
                    commands::model::handle_model_callback(&bot, &query, &state)
                        .await
                        .map(|_| Value::Null)
                })
                .await;
            }
            Err(error) => {
                let reason = format!("❌ {}", to_friendly_error(&error));
                self.reject_callback(query, None, &reason).await;
            }
        }
    }

    async fn callback_key(&self, query: &CallbackQuery) -> Result<Option<ConversationKey>> {
        let Some(message) = query.message.as_ref() else {
            return Ok(None);
        };
        match message {
            MaybeInaccessibleMessage::Message(message) => {
                conversation_key(&message.chat, self.state.thread_id(message)).map(Some)
            }
            MaybeInaccessibleMessage::InaccessibleMessage(message) => {
                let chat_id = i64::from(message.chat.get_id());
                let cached = self
                    .state
                    .picker_cache
                    .get(chat_id, message.message_id)
                    .await;
                let thread_id = match cached.as_ref().and_then(|picker| picker.thread_id) {
                    Some(thread_id) => Some(thread_id),
                    None => self
                        .state
                        .chat_state
                        .default_question_thread(chat_id, message.message_id)
                        .await
                        .flatten(),
                };
                conversation_key(&message.chat, thread_id).map(Some)
            }
        }
    }

    async fn route(&self, key: ConversationKey, update: BotUpdate) {
        let callback = match &update {
            BotUpdate::Callback(query) => Some(query.clone()),
            _ => None,
        };
        match self.router.try_update(key.clone(), update) {
            Ok(receipt) => {
                let handler = self.clone();
                smol::spawn(Compat::new(async move {
                    if let Err(error) = receipt.wait().await {
                        handler.route_error(key, error, callback).await;
                    }
                }))
                .detach();
            }
            Err(error) => self.route_error(key, error, callback).await,
        }
    }

    async fn route_error(
        &self,
        key: ConversationKey,
        error: stacked_errors::Error,
        callback: Option<CallbackQuery>,
    ) {
        let report = error.add_err("Update delivery failed");
        if let Some(query) = callback {
            let reason = format!("❌ {}", to_friendly_error(&report));
            self.reject_callback(query, Some(key), &reason).await;
            error!("{}", to_friendly_error(&report));
            return;
        }
        let ConversationKey::Telegram {
            chat_id,
            message_thread_id,
        } = &key;
        let chat_id = *chat_id;
        let thread_id = transport::thread_field(
            chat_id,
            *message_thread_id,
            self.state.private_topics_enabled,
        );
        if let Err(report_error) = handler::report_error(
            &self.state.outbox,
            &self.tg,
            chat_id,
            thread_id,
            &report,
        )
        .await
        {
            error!("failed to report update delivery error: {report_error}");
        }
    }

    async fn reject_message(&self, message: &Message) {
        self.state.outbox.send_in(
            &self.tg,
            tg::chat_id(message),
            self.state.thread_id(message),
            "⛔ You are not authorized.",
        );
    }

    async fn reject_callback(
        &self,
        query: CallbackQuery,
        _key: Option<ConversationKey>,
        text: &str,
    ) {
        self.state
            .outbox
            .answer_callback(&self.tg, &query.id, Some(text));
    }

    async fn send_message_error(
        &self,
        message: &Message,
        _key: Option<ConversationKey>,
        reason: &str,
    ) {
        self.state.outbox.send_error(
            &self.tg,
            tg::chat_id(message),
            self.state.thread_id(message),
            reason.to_string(),
        );
    }

    async fn outgoing<F>(&self, key: Option<ConversationKey>, future: F)
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let (action, _result) = match key {
            Some(key) => OutgoingAction::unfenced(key, future),
            None => OutgoingAction::global(future),
        };
        if let Err(error) = self.router.send_outgoing(action).await {
            warn!("cannot queue outbound handler action: error={error:?}");
        }
    }
}

impl UpdateHandler for BotHandler {
    async fn handle(&self, update: Update) {
        self.dispatch(update).await;
    }
}

fn should_consume_general_search(
    key: &ConversationKey,
    command: Option<commands::Command>,
    search_waiting: bool,
) -> bool {
    key.is_general() && command.is_none() && search_waiting
}

fn control_action(key: &ConversationKey, command: Option<commands::Command>) -> ControlAction {
    if command == Some(commands::Command::New) {
        return ControlAction::CreateTopic;
    }
    if key.is_general() {
        return match command {
            Some(commands::Command::Start) => ControlAction::GeneralStart,
            Some(commands::Command::Help) => ControlAction::GeneralHelp,
            Some(commands::Command::Model) => ControlAction::GeneralModel,
            Some(_) => ControlAction::GeneralReject,
            None => ControlAction::Ignore,
        };
    }
    if command == Some(commands::Command::Start) {
        return ControlAction::Ignore;
    }
    ControlAction::Route
}

async fn create_topic_and_route(
    outbox: &super::outbox::Outbox,
    bot: &Client,
    router: &RouterHandle<BotUpdate>,
    chat_id: i64,
) -> crate::error::Result<()> {
    let thread_id = outbox.create_topic_await(bot, chat_id, "New session").await?;
    let key = topic_conversation_key(chat_id, thread_id)?;
    router.update(key, BotUpdate::InitializeSession).await?;
    Ok(())
}

fn topic_conversation_key(chat_id: i64, thread_id: i64) -> Result<ConversationKey> {
    if thread_id <= GENERAL_THREAD_ID {
        return Err(fail(format!(
            "Telegram returned invalid new topic ID: {thread_id}"
        )));
    }
    Ok(ConversationKey::Telegram {
        chat_id,
        message_thread_id: thread_id,
    })
}

fn conversation_key(chat: &Chat, thread_id: Option<i64>) -> Result<ConversationKey> {
    let chat_id = i64::from(chat.get_id());
    match chat {
        Chat::Private(_) => {
            let message_thread_id = thread_id.unwrap_or(GENERAL_THREAD_ID);
            if message_thread_id <= 0 {
                return Err(fail("❌ Invalid Telegram thread ID."));
            }
            Ok(ConversationKey::Telegram {
                chat_id,
                message_thread_id,
            })
        }
        Chat::Supergroup(group) if group.is_forum == Some(true) => {
            let message_thread_id = thread_id.unwrap_or(GENERAL_THREAD_ID);
            if message_thread_id <= 0 {
                return Err(fail("❌ Invalid Telegram thread ID."));
            }
            Ok(ConversationKey::Telegram {
                chat_id,
                message_thread_id,
            })
        }
        Chat::Channel(_) | Chat::Group(_) | Chat::Supergroup(_) => Err(fail(FORUM_REQUIRED)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::bot::actor::tests::{loopback_client, read_json_request, write_json_response};

    fn message_with_id(chat: serde_json::Value, thread_id: Option<i64>, id: i64) -> Message {
        let mut value = json!({
            "message_id": id,
            "date": 1_700_000_000,
            "chat": chat,
            "from": {"id": 5, "is_bot": false, "first_name": "A"},
            "text": "hello"
        });
        if let Some(thread_id) = thread_id {
            value["message_thread_id"] = json!(thread_id);
        }
        serde_json::from_value(value).expect("valid message")
    }

    fn message(chat: serde_json::Value, thread_id: Option<i64>) -> Message {
        message_with_id(chat, thread_id, 1)
    }

    fn supergroup(is_forum: bool) -> serde_json::Value {
        json!({"id": -1001, "type": "supergroup", "title": "T", "is_forum": is_forum})
    }

    #[test]
    fn forum_general_and_topics_use_canonical_thread_ids() {
        let general = message(supergroup(true), None);
        assert_eq!(
            conversation_key(&general.chat, tg::thread_id(&general, false)).expect("general key"),
            ConversationKey::Telegram {
                chat_id: -1001,
                message_thread_id: GENERAL_THREAD_ID,
            }
        );

        let topic = message(supergroup(true), Some(20));
        assert_eq!(
            conversation_key(&topic.chat, tg::thread_id(&topic, false)).expect("topic key"),
            ConversationKey::Telegram {
                chat_id: -1001,
                message_thread_id: 20,
            }
        );
    }

    #[test]
    fn private_chats_route_by_their_thread_and_non_forum_groups_stay_rejected() {
        let private = message(
            json!({"id": 10, "type": "private", "first_name": "A"}),
            None,
        );
        assert_eq!(
            conversation_key(&private.chat, tg::thread_id(&private, false)).expect("private key"),
            ConversationKey::Telegram {
                chat_id: 10,
                message_thread_id: 1,
            }
        );

        let private_topic = message(
            json!({"id": 10, "type": "private", "first_name": "A"}),
            Some(20),
        );
        assert_eq!(
            conversation_key(&private_topic.chat, tg::thread_id(&private_topic, true))
                .expect("private topic key"),
            ConversationKey::Telegram {
                chat_id: 10,
                message_thread_id: 20,
            }
        );

        let non_forum = message(supergroup(false), None);
        let error = conversation_key(&non_forum.chat, tg::thread_id(&non_forum, false))
            .expect_err("non-forum supergroup must be rejected");
        assert!(error.to_string().contains("forum supergroup"), "{error}");
    }


    #[test]
    fn private_chat_without_topics_uses_one_stable_session_key() {
        let private = || json!({"id": 10, "type": "private", "first_name": "A"});
        let first = message_with_id(private(), None, 41);
        let second = message_with_id(private(), None, 42);
        assert_eq!(tg::thread_id(&first, false), None);
        assert_eq!(tg::thread_id(&second, false), None);
        let first_key = conversation_key(&first.chat, tg::thread_id(&first, false))
            .expect("first private key");
        let second_key = conversation_key(&second.chat, tg::thread_id(&second, false))
            .expect("second private key");
        assert_eq!(first_key, second_key);
        assert_eq!(first_key.thread_id(), GENERAL_THREAD_ID);

        let threaded = message_with_id(private(), Some(20), 43);
        assert_eq!(tg::thread_id(&threaded, false), None);
        assert_eq!(tg::thread_id(&threaded, true), Some(20));

        assert_eq!(tg::thread_id(&first, true), Some(41));
        assert_eq!(tg::thread_id(&second, true), Some(42));
        assert_ne!(
            conversation_key(&first.chat, tg::thread_id(&first, true)).expect("first topic key"),
            conversation_key(&second.chat, tg::thread_id(&second, true)).expect("second topic key")
        );
    }

    #[test]
    fn general_control_actions_never_route_to_an_actor() {
        let general = ConversationKey::Telegram {
            chat_id: -1001,
            message_thread_id: GENERAL_THREAD_ID,
        };
        let topic = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };

        assert_eq!(
            control_action(&general, Some(commands::Command::Start)),
            ControlAction::GeneralStart
        );
        assert_eq!(
            control_action(&general, Some(commands::Command::Help)),
            ControlAction::GeneralHelp
        );
        assert_eq!(
            control_action(&general, Some(commands::Command::New)),
            ControlAction::CreateTopic
        );
        assert_eq!(
            control_action(&topic, Some(commands::Command::New)),
            ControlAction::CreateTopic
        );
        assert_eq!(
            control_action(&general, Some(commands::Command::Clear)),
            ControlAction::GeneralReject
        );
        assert_eq!(
            control_action(&topic, Some(commands::Command::Clear)),
            ControlAction::Route
        );
        assert_eq!(
            control_action(&general, Some(commands::Command::Model)),
            ControlAction::GeneralModel
        );
        assert_eq!(control_action(&general, None), ControlAction::Ignore);
        assert_eq!(
            control_action(&topic, Some(commands::Command::Start)),
            ControlAction::Ignore
        );
        assert_eq!(control_action(&topic, None), ControlAction::Route);
    }

    #[test]
    fn general_search_replies_use_control_path_only_while_waiting() {
        let general = ConversationKey::Telegram {
            chat_id: -1001,
            message_thread_id: GENERAL_THREAD_ID,
        };
        let topic = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        assert!(should_consume_general_search(&general, None, true));
        assert!(!should_consume_general_search(&general, None, false));
        assert!(!should_consume_general_search(
            &general,
            Some(commands::Command::Help),
            true
        ));
        assert!(!should_consume_general_search(&topic, None, true));
    }

    #[test]
    fn create_topic_routes_initialize_to_the_new_actor() {
        smol::block_on(async_compat::Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback listener");
            let address = listener.local_addr().expect("loopback address");
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept createTopic");
                let request = read_json_request(&mut stream).await;
                write_json_response(
                    &mut stream,
                    r#"{"ok":true,"result":{"message_thread_id":20,"name":"New session","icon_color":7322096}}"#,
                )
                .await
                .expect("write createTopic response");
                request
            });
            let bot = loopback_client(address);
            let (initialized_tx, initialized_rx) = smol::channel::bounded(1);
            let router = crate::bot::router::Router::spawn(
                move |ctx, rx| {
                    let initialized_tx = initialized_tx.clone();
                    async move {
                        while let Ok(update) = rx.recv().await {
                            if matches!(update.payload, BotUpdate::InitializeSession) {
                                initialized_tx
                                    .send(ctx.key().clone())
                                    .await
                                    .expect("send initialized session");
                            }
                        }
                    }
                },
                std::time::Duration::from_secs(60),
            );

            create_topic_and_route(&crate::bot::outbox::Outbox::default(), &bot, &router.handle(), 10)
                .await
                .expect("create and route topic");

            let key = smol::future::or(
                async {
                    Some(
                        initialized_rx
                            .recv()
                            .await
                            .expect("receive initialized session"),
                    )
                },
                async {
                    smol::Timer::after(std::time::Duration::from_secs(1)).await;
                    None
                },
            )
            .await
            .expect("InitializeSession reached new actor");
            assert_eq!(key.chat_id(), 10);
            assert_eq!(key.thread_id(), 20);

            let request = server.await;
            assert_eq!(request["chat_id"], 10);
            assert_eq!(request["name"], "New session");
            router.shutdown().await;
        }));
    }

    #[test]
    fn new_topic_ids_must_be_concrete_and_not_general() {
        assert_eq!(
            topic_conversation_key(10, 20).expect("new topic key"),
            ConversationKey::Telegram {
                chat_id: 10,
                message_thread_id: 20,
            }
        );
        assert!(topic_conversation_key(10, GENERAL_THREAD_ID).is_err());
        assert!(topic_conversation_key(10, 0).is_err());
    }

    #[test]
    fn invalid_forum_thread_ids_are_rejected() {
        let invalid = message(supergroup(true), Some(0));
        let error = conversation_key(&invalid.chat, tg::thread_id(&invalid, false))
            .expect_err("invalid thread ID must be rejected");
        assert!(
            error.to_string().contains("Invalid Telegram thread ID"),
            "{error}"
        );
    }
}
