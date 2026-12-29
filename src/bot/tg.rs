//! Accessors over tgbot message shapes.
//!
//! The bot layer needs three things from a message — who sent it, which
//! conversation it belongs to, and what it carries — and tgbot spreads those
//! over `sender`, `chat`/`message_thread_id` and the `MessageData` enum.

use log::warn;
use tgbot::types::{
    CallbackQuery, Chat, MaybeInaccessibleMessage, Message, MessageData, MessageSender,
};

fn telegram_id_to_u64(id: i64, source: &str) -> Option<u64> {
    match u64::try_from(id) {
        Ok(id) => Some(id),
        Err(error) => {
            warn!("invalid Telegram ID from {source}: id={id} error={error}");
            None
        }
    }
}

/// Chat id of the message.
pub fn chat_id(msg: &Message) -> i64 {
    i64::from(msg.chat.get_id())
}

/// Forum topic of the message, when it was sent in one.
///
/// Private chats with topics enabled have no General topic: the first message
/// in a fresh topic has no `message_thread_id`, so use its own id as the
/// topic id. Replies in that topic carry the real `message_thread_id`.
/// Private chats without topic mode stay in the canonical General thread.
pub fn thread_id(msg: &Message, private_topics_enabled: bool) -> Option<i64> {
    match &msg.chat {
        Chat::Private(_) if !private_topics_enabled => None,
        Chat::Private(_) => msg.message_thread_id.or(Some(msg.id)),
        _ => msg.message_thread_id,
    }
}

/// Telegram ID of the sender, including chat senders.
/// Use `sender_user_id` when an actual non-bot user is required.
pub fn user_id(msg: &Message) -> Option<i64> {
    match &msg.sender {
        MessageSender::User(user) => Some(i64::from(user.id)),
        MessageSender::Chat(chat) => Some(i64::from(chat.get_id())),
        _ => None,
    }
}

/// Returns the ID of a non-bot user sender, excluding chat and anonymous senders.
pub fn sender_user_id(msg: &Message) -> Option<u64> {
    match &msg.sender {
        MessageSender::User(user) if !user.is_bot => {
            telegram_id_to_u64(i64::from(user.id), "message sender")
        }
        _ => None,
    }
}

/// Checks a message sender against the bridge allowlist.
///
/// `service` permits bot/system service messages without a human sender.
/// Human senders must always be present in `allowed_ids`.
pub fn message_sender_allowed(msg: &Message, allowed_ids: &[u64], service: bool) -> bool {
    match &msg.sender {
        MessageSender::User(user) if user.is_bot => service,
        MessageSender::User(user) => {
            telegram_id_to_u64(i64::from(user.id), "message sender")
                .is_some_and(|id| allowed_ids.contains(&id))
        }
        MessageSender::Chat(_) => false,
        MessageSender::Unknown => service,
    }
}

/// Checks the sender of a callback query against the bridge allowlist.
pub fn callback_sender_allowed(query: &CallbackQuery, allowed_ids: &[u64]) -> bool {
    if query.from.is_bot {
        return false;
    }
    telegram_id_to_u64(i64::from(query.from.id), "callback sender")
        .is_some_and(|id| allowed_ids.contains(&id))
}

/// Text of a plain text message.
pub fn text(msg: &Message) -> Option<&str> {
    match &msg.data {
        MessageData::Text(text) => Some(&text.data),
        _ => None,
    }
}

/// Caption of a media message.
pub fn caption(msg: &Message) -> Option<&str> {
    fn from_attachment<T>(attachment: &tgbot::types::MessageDataAttachment<T>) -> Option<&str> {
        attachment.caption.as_ref().map(|c| c.data.as_str())
    }
    match &msg.data {
        MessageData::Photo(attachment) => from_attachment(attachment),
        MessageData::Document(attachment) => from_attachment(attachment),
        MessageData::Voice(attachment) => from_attachment(attachment),
        MessageData::Audio(attachment) => from_attachment(attachment),
        _ => None,
    }
}

/// File id of a voice or audio message.
pub fn voice_file_id(msg: &Message) -> Option<&str> {
    match &msg.data {
        MessageData::Voice(attachment) => Some(attachment.data.file_id.as_str()),
        MessageData::Audio(attachment) => Some(attachment.data.file_id.as_str()),
        _ => None,
    }
}

/// File id of a photo (largest size) or document message.
pub fn image_file_id(msg: &Message) -> Option<&str> {
    match &msg.data {
        MessageData::Photo(attachment) => attachment.data.last().map(|p| p.file_id.as_str()),
        MessageData::Document(attachment) => Some(attachment.data.file_id.as_str()),
        _ => None,
    }
}

/// Id of the message a "pinned a message" service message announces.
pub fn pinned_message_id(msg: &Message) -> Option<i64> {
    match &msg.data {
        MessageData::PinnedMessage(pinned) => Some(match pinned {
            MaybeInaccessibleMessage::Message(message) => message.id,
            MaybeInaccessibleMessage::InaccessibleMessage(message) => message.message_id,
        }),
        _ => None,
    }
}

/// Title a topic service message reports: a created topic, or an edited one.
pub fn topic_name(msg: &Message) -> Option<&str> {
    match &msg.data {
        MessageData::ForumTopicCreated(created) => Some(created.name.as_str()),
        MessageData::ForumTopicEdited(edited) => edited.name.as_deref(),
        _ => None,
    }
}

/// Whether the message carries voice or audio.
pub fn is_voice(msg: &Message) -> bool {
    matches!(msg.data, MessageData::Voice(_) | MessageData::Audio(_))
}

/// Whether the message carries a photo or a document.
pub fn is_image(msg: &Message) -> bool {
    matches!(msg.data, MessageData::Photo(_) | MessageData::Document(_))
}
