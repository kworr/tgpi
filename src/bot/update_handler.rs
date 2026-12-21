use std::future::Future;

use async_compat::Compat;
use log::warn;
use serde_json::Value;
use tgbot::api::Client;
use tgbot::handler::UpdateHandler;
use tgbot::types::{
    CallbackQuery, MaybeInaccessibleMessage, Message, Update, UpdateType,
};

use super::actor::BotUpdate;
use super::handler::HandlerState;
use super::router::{ConversationKey, OutgoingAction, RouterHandle, UpdateError};
use super::{commands, status, tg, transport};

#[derive(Clone)]
pub(crate) struct BotHandler {
    tg: Client,
    state: HandlerState,
    router: RouterHandle<BotUpdate>,
}

impl BotHandler {
    pub(crate) fn new(
        tg: Client,
        state: HandlerState,
        router: RouterHandle<BotUpdate>,
    ) -> Self {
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
        let service = tg::pinned_message_id(&message).is_some()
            || tg::topic_name(&message).is_some();
        if !tg::message_sender_allowed(
            &message,
            &self.state.config.telegram_allowed_user_ids,
            service,
        ) {
            self.reject_message(&message).await;
            return;
        }

        if let Some(pinned) = tg::pinned_message_id(&message) {
            let key = conversation_key(tg::chat_id(&message), tg::thread_id(&message)).ok();
            let bot = self.tg.clone();
            let state = self.state.clone();
            self.outgoing(key, async move {
                status::drop_pin_notice(&bot, &state, &message, pinned).await;
                Ok(Value::Null)
            })
            .await;
            return;
        }

        let key = match conversation_key(tg::chat_id(&message), tg::thread_id(&message)) {
            Ok(key) => key,
            Err(reason) => {
                self.send_message_error(&message, None, &reason).await;
                return;
            }
        };
        let update = if tg::topic_name(&message).is_some() {
            BotUpdate::TopicName(message)
        } else if let Some(command) =
            commands::Command::parse(&message, self.state.bot_username.as_deref())
        {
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

    async fn dispatch_callback(&self, query: CallbackQuery) {
        if !tg::callback_sender_allowed(&query, &self.state.config.telegram_allowed_user_ids) {
            self.reject_callback(query, None, "⛔ You are not authorized.")
                .await;
            return;
        }
        let key = self.callback_key(&query).await;
        match key {
            Ok(Some(key)) => self.route(key, BotUpdate::Callback(query)).await,
            Ok(None) => {
                let bot = self.tg.clone();
                let state = self.state.clone();
                self.outgoing(None, async move {
                    commands::model::handle_model_callback(&bot, &query, &state)
                        .await
                        .map(|_| Value::Null)
                        .map_err(|error| error.to_string())
                })
                .await;
            }
            Err(reason) => self.reject_callback(query, None, &reason).await,
        }
    }

    async fn callback_key(
        &self,
        query: &CallbackQuery,
    ) -> Result<Option<ConversationKey>, String> {
        let Some(message) = query.message.as_ref() else {
            return Ok(None);
        };
        match message {
            MaybeInaccessibleMessage::Message(message) => {
                conversation_key(tg::chat_id(message), tg::thread_id(message)).map(Some)
            }
            MaybeInaccessibleMessage::InaccessibleMessage(message) => {
                let chat_id = i64::from(message.chat.get_id());
                let cached = self
                    .state
                    .picker_cache
                    .get(chat_id, message.message_id)
                    .await;
                let thread_id = cached.as_ref().and_then(|picker| picker.thread_id);
                conversation_key(chat_id, thread_id).map(Some)
            }
        }
    }

    async fn route(&self, key: ConversationKey, update: BotUpdate) {
        match self.router.try_update(key.clone(), update) {
            Ok(receipt) => {
                let handler = self.clone();
                smol::spawn(Compat::new(async move {
                    if let Err(error) = receipt.wait().await {
                        handler.route_error(key, error).await;
                    }
                }))
                .detach();
            }
            Err(error) => self.route_error(key, error).await,
        }
    }

    async fn route_error(&self, key: ConversationKey, error: UpdateError<BotUpdate>) {
        warn!("update routing failed: key={key:?} error={}", error.reason);
        let callback = match error.payload.as_ref() {
            Some(BotUpdate::Callback(query)) => Some(query.clone()),
            _ => None,
        };
        let reason = format!("❌ Update delivery failed: {}", error.reason);
        if let Some(query) = callback {
            self.reject_callback(query, Some(key), &reason).await;
        } else if let ConversationKey::Telegram {
            chat_id,
            message_thread_id,
        } = &key
        {
            let bot = self.tg.clone();
            let chat_id = *chat_id;
            let thread_id = message_thread_id.map(i64::from);
            self.outgoing(Some(key), async move {
                transport::send_error(&bot, chat_id, thread_id, &reason)
                    .await
                    .map(|_| Value::Null)
                    .map_err(|error| error.to_string())
            })
            .await;
        }
    }

    async fn reject_message(&self, message: &Message) {
        let key = conversation_key(tg::chat_id(message), tg::thread_id(message)).ok();
        let bot = self.tg.clone();
        let chat_id = tg::chat_id(message);
        let thread_id = tg::thread_id(message);
        self.outgoing(key, async move {
            transport::send_in(&bot, chat_id, thread_id, "⛔ You are not authorized.")
                .await
                .map(|_| Value::Null)
                .map_err(|error| error.to_string())
        })
        .await;
    }

    async fn reject_callback(
        &self,
        query: CallbackQuery,
        key: Option<ConversationKey>,
        text: &str,
    ) {
        let bot = self.tg.clone();
        let text = text.to_string();
        self.outgoing(key, async move {
            commands::model::answer(&bot, &query, &text)
                .await
                .map(|_| Value::Null)
                .map_err(|error| error.to_string())
        })
        .await;
    }

    async fn send_message_error(
        &self,
        message: &Message,
        key: Option<ConversationKey>,
        reason: &str,
    ) {
        let bot = self.tg.clone();
        let chat_id = tg::chat_id(message);
        let thread_id = tg::thread_id(message);
        let reason = reason.to_string();
        self.outgoing(key, async move {
            transport::send_error(&bot, chat_id, thread_id, &reason)
                .await
                .map(|_| Value::Null)
                .map_err(|error| error.to_string())
        })
        .await;
    }

    async fn outgoing<F>(&self, key: Option<ConversationKey>, future: F)
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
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

fn conversation_key(
    chat_id: i64,
    thread_id: Option<i64>,
) -> Result<ConversationKey, String> {
    let message_thread_id = thread_id
        .map(|thread| {
            i32::try_from(thread)
                .map_err(|_| format!("Telegram thread ID is out of range: {thread}"))
        })
        .transpose()?;
    Ok(ConversationKey::Telegram {
        chat_id,
        message_thread_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_key_preserves_chat_and_thread() {
        assert_eq!(
            conversation_key(10, Some(20)).expect("conversation key"),
            ConversationKey::Telegram {
                chat_id: 10,
                message_thread_id: Some(20),
            }
        );
        assert!(conversation_key(10, Some(i64::from(i32::MAX) + 1)).is_err());
    }
}
