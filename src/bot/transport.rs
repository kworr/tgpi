use log::warn;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, ChatId, MessageId, ParseMode};

/// Telegram message length limit.
pub const TELEGRAM_MESSAGE_LIMIT: usize = 4096;

/// Maximum retry attempts for network errors.
const MAX_RETRIES: u32 = 3;

/// Base delay for exponential backoff (multiplied by attempt number).
const BASE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait Telegram asked for before the same request may be repeated.
fn retry_after(err: &teloxide::RequestError) -> Option<u32> {
    match err {
        teloxide::RequestError::RetryAfter(secs) => Some(secs.seconds()),
        _ => None,
    }
}

/// Editing a message to the text it already has is not a failure.
fn is_not_modified(err: &teloxide::RequestError) -> bool {
    matches!(
        err,
        teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)
    )
}

/// Whether Telegram refused the payload because its HTML entities do not parse.
///
/// The markdown formatter only emits tags Telegram accepts, but a model can
/// still produce an out-of-spec `<a href>` or an entity Telegram rejects. Such
/// a message must fall back to plain text, or the answer never reaches the chat.
fn is_parse_entity_error(err: &teloxide::RequestError) -> bool {
    matches!(
        err,
        teloxide::RequestError::Api(teloxide::ApiError::CantParseEntities(_))
    )
}

/// Retry a request up to MAX_RETRIES times with exponential backoff.
async fn with_retry<T, F, Fut>(f: F) -> Result<T, teloxide::RequestError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, teloxide::RequestError>>,
{
    let mut last_err = None;
    for attempt in 0..MAX_RETRIES {
        match f().await {
            Ok(val) => return Ok(val),
            Err(e) => {
                // Only retry on network errors, not API errors
                if matches!(e, teloxide::RequestError::Network(_)) && attempt < MAX_RETRIES - 1 {
                    let delay = BASE_DELAY * (attempt + 1);
                    warn!("request failed, retrying...: attempt={} delay={:?} error={}", attempt, delay, e);
                    smol::Timer::after(delay).await;
                    last_err = Some(e);
                } else {
                    return Err(e);
                }
            }
        }
    }
    Err(last_err.unwrap())
}

/// Send one message into the chat, landing in the forum topic when one is set.
///
/// Every outbound message must carry the topic it answers: without
/// `message_thread_id` Telegram delivers it to the General topic.
pub async fn send_in(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<teloxide::types::ThreadId>,
    text: impl Into<String>,
) -> Result<Message, teloxide::RequestError> {
    let mut send = bot.send_message(chat_id, text);
    if let Some(thread) = thread {
        send = send.message_thread_id(thread);
    }
    send.await
}

/// Send one HTML message into the chat, landing in the forum topic when one is set.
pub async fn send_in_html(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<teloxide::types::ThreadId>,
    text: impl Into<String>,
) -> Result<Message, teloxide::RequestError> {
    let mut send = bot.send_message(chat_id, text).parse_mode(ParseMode::Html);
    if let Some(thread) = thread {
        send = send.message_thread_id(thread);
    }
    send.await
}

/// Send one HTML message with an inline keyboard into the chat's forum topic when set.
///
/// The text is expected to carry Telegram HTML (`<b>`, `<code>`, ...); callers
/// that pass plain text are still fine, since plain text has no tags to parse.
pub async fn send_in_markup(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<teloxide::types::ThreadId>,
    text: impl Into<String>,
    markup: teloxide::types::InlineKeyboardMarkup,
) -> Result<Message, teloxide::RequestError> {
    let mut send = bot
        .send_message(chat_id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(markup);
    if let Some(thread) = thread {
        send = send.message_thread_id(thread);
    }
    send.await
}

/// Send a text reply to a message, splitting if necessary.
pub async fn send_text(
    bot: &Bot,
    chat_id: ChatId,
    thread: Option<teloxide::types::ThreadId>,
    reply_to: Option<MessageId>,
    text: &str,
) -> Result<Message, teloxide::RequestError> {
    let chunks = split_text(text, TELEGRAM_MESSAGE_LIMIT);
    let mut last_msg = None;

    for (i, chunk) in chunks.iter().enumerate() {
        let mut send = bot
            .send_message(chat_id, chunk.clone())
            .parse_mode(ParseMode::Html);
        if let Some(thread) = thread {
            send = send.message_thread_id(thread);
        }

        if i == 0 {
            if let Some(msg_id) = reply_to {
                send = send.reply_parameters(
                    teloxide::types::ReplyParameters::new(msg_id),
                );
            }
        }

        let bot = bot.clone();
        let chunk = chunk.clone();
        let reply_to = if i == 0 { reply_to } else { None };
        last_msg = Some(with_retry(|| {
            let mut s = bot.send_message(chat_id, chunk.clone()).parse_mode(ParseMode::Html);
            if let Some(thread) = thread {
                s = s.message_thread_id(thread);
            }
            if let Some(msg_id) = reply_to {
                s = s.reply_parameters(teloxide::types::ReplyParameters::new(msg_id));
            }
            s.send()
        }).await?);
    }

    Ok(last_msg.expect("at least one chunk"))
}

/// Edit an existing message's text.
///
/// Telegram answers a burst of edits with `RetryAfter`; that wait is honoured
/// once instead of dropping the edit, because a dropped final edit is what
/// leaves a chat showing a half-written answer forever.
pub async fn edit_text(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    text: &str,
) -> Result<(), teloxide::RequestError> {
    let chunks = split_text(text, TELEGRAM_MESSAGE_LIMIT);
    let Some(first) = chunks.first() else {
        return Ok(());
    };

    match edit_once(bot, chat_id, message_id, first, true).await {
        Ok(()) => Ok(()),
        Err(e) if is_parse_entity_error(&e) => {
            warn!("HTML rejected, retrying edit as plain text: error={}", e);
            let plain = crate::format::strip_html_tags(first);
            edit_once(bot, chat_id, message_id, &plain, false).await
        }
        Err(e) => Err(e),
    }
}

/// One edit attempt with retry on network errors, `RetryAfter` and the
/// "not modified" answer, which means the text the chat shows is already right.
async fn edit_once(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    text: &str,
    html: bool,
) -> Result<(), teloxide::RequestError> {
    let attempt = || {
        let bot = bot.clone();
        let text = text.to_string();
        async move {
            let req = bot.edit_message_text(chat_id, message_id, text);
            let req = if html { req.parse_mode(ParseMode::Html) } else { req };
            req.send().await
        }
    };

    match with_retry(attempt).await {
        Ok(_) => Ok(()),
        Err(e) if is_not_modified(&e) => Ok(()),
        Err(e) => match retry_after(&e) {
            Some(secs) => {
                warn!("Telegram rate limit on edit, waiting: seconds={}", secs);
                smol::Timer::after(std::time::Duration::from_secs(secs as u64)).await;
                match with_retry(attempt).await {
                    Ok(_) => Ok(()),
                    Err(e) if is_not_modified(&e) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            None => Err(e),
        },
    }
}

/// Send a "typing" chat action.
pub async fn send_typing(bot: &Bot, chat_id: ChatId) -> Result<(), teloxide::RequestError> {
    let bot = bot.clone();
    with_retry(|| {
        bot.send_chat_action(chat_id, ChatAction::Typing).send()
    }).await?;
    Ok(())
}

/// Split text into chunks that fit within Telegram's message limit.
fn split_text(text: &str, limit: usize) -> Vec<String> {
    if text.len() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut start = 0;

    while start < text.len() {
        let end = std::cmp::min(start + limit, text.len());
        if end < text.len() {
            if let Some(newline_pos) = text[start..end].rfind('\n') {
                chunks.push(text[start..start + newline_pos + 1].to_string());
                start += newline_pos + 1;
                continue;
            }
        }
        chunks.push(text[start..end].to_string());
        start = end;
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_retry_after_reads_flood_wait() {
        let err = teloxide::RequestError::RetryAfter(
            teloxide::types::Seconds::from_seconds(7),
        );
        assert_eq!(retry_after(&err), Some(7));
    }

    #[test]
    fn test_not_modified_is_not_a_failure() {
        let err = teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified);
        assert!(is_not_modified(&err));
        assert_eq!(retry_after(&err), None);
    }

    #[test]
    fn test_parse_entity_error_detected() {
        let err = teloxide::RequestError::Api(teloxide::ApiError::CantParseEntities(
            "Bad Request: can't parse entities".into(),
        ));
        assert!(is_parse_entity_error(&err));
    }
}
