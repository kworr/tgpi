//! Accessors over tgbot message shapes.
//!
//! The bot layer needs three things from a message — who sent it, which
//! conversation it belongs to, and what it carries — and tgbot spreads those
//! over `sender`, `chat`/`message_thread_id` and the `MessageData` enum.

use tgbot::types::{MaybeInaccessibleMessage, Message, MessageData, MessageSender};

/// Chat id of the message.
pub fn chat_id(msg: &Message) -> i64 {
    i64::from(msg.chat.get_id())
}

/// Forum topic of the message, when it was sent in one.
pub fn thread_id(msg: &Message) -> Option<i64> {
    msg.message_thread_id
}

/// Telegram id of the human who wrote the message.
pub fn user_id(msg: &Message) -> Option<i64> {
    match &msg.sender {
        MessageSender::User(user) => Some(i64::from(user.id)),
        MessageSender::Chat(chat) => Some(i64::from(chat.get_id())),
        _ => None,
    }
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
