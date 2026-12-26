//! Telegram delivery on top of tgbot.
//!
//! Every outbound message carries the forum topic it answers: without
//! `message_thread_id` Telegram delivers it to the General topic.

use log::{error, warn};
use tgbot::api::{Client, ExecuteError};
use tgbot::types::{
    ChatAction, ChatPeerId, DeleteMessage, EditMessageText, InlineKeyboardMarkup, InputText,
    Integer, Message, ParseMode, ReactionType, ReplyMarkup, ReplyParameters, SendChatAction,
    SendMessage, SetMessageReaction,
};

use crate::conversation::GENERAL_THREAD_ID;
pub use crate::conversation::ThreadId;

/// Telegram message length limit.
pub const TELEGRAM_MESSAGE_LIMIT: usize = 4096;

/// Telegram chat identifier, as a plain integer.
pub type ChatId = i64;
/// Telegram message identifier.
pub type MessageId = Integer;
/// Map a canonical internal thread ID to Telegram's optional wire field.
/// General keeps the existing omitted-field behavior until live verification.
pub fn thread_field(thread_id: ThreadId) -> Option<ThreadId> {
    (thread_id != GENERAL_THREAD_ID).then_some(thread_id)
}

fn is_not_modified(err: &ExecuteError) -> bool {
    err.to_string().contains("message is not modified")
}

fn is_parse_error(err: &ExecuteError) -> bool {
    err.to_string().contains("can't parse entities")
}

/// Build a Telegram client with the shared HTTP routing and timeout policy.
pub fn client(http: reqwest::Client, token: &str) -> Client {
    Client::with_http_client(http, token)
}

/// Send one message into the chat, landing in the forum topic when one is set.
pub async fn send_in(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: impl Into<String>,
) -> Result<Message, ExecuteError> {
    send_input(bot, chat, thread, InputText::from(text.into())).await
}

/// Send one HTML message into the chat.
pub async fn send_in_html(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: impl Into<String>,
) -> Result<Message, ExecuteError> {
    let text = InputText::from(text.into()).with_format(ParseMode::Html);
    send_input(bot, chat, thread, text).await
}

/// Send an error message as validated Telegram HTML.
///
/// The input is validated before the `<pre>` wrapper is added. Validation and
/// delivery failures are returned to the caller and written to stderr, so an
/// error report cannot disappear when Telegram cannot deliver it.
pub async fn send_error(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: &str,
) -> Result<Message, crate::error::TgpiError> {
    let text = match crate::format::preformatted(text) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("cannot format Telegram error message {text:?}: {e:?}");
            return Err(e);
        }
    };
    let result = send_in_html(bot, chat, thread, text.clone()).await;
    if let Err(e) = &result {
        eprintln!("cannot send Telegram error message {text:?}: {e:?}");
    }
    result.map_err(Into::into)
}

/// Send one HTML message with an inline keyboard.
pub async fn send_in_markup(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: impl Into<String>,
    markup: InlineKeyboardMarkup,
) -> Result<Message, ExecuteError> {
    send_in_with_markup(
        bot,
        chat,
        thread,
        text,
        ReplyMarkup::InlineKeyboardMarkup(markup),
    )
    .await
}

/// Send one HTML message with any reply markup (inline keyboard or ForceReply).
pub async fn send_in_with_markup(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: impl Into<String>,
    markup: ReplyMarkup,
) -> Result<Message, ExecuteError> {
    let text = InputText::from(text.into()).with_format(ParseMode::Html);
    let mut request = SendMessage::new(ChatPeerId::from(chat), text).with_reply_markup(markup);
    if let Some(thread) = thread {
        request = request.with_message_thread_id(thread);
    }
    bot.execute(request).await
}

async fn send_input(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: InputText,
) -> Result<Message, ExecuteError> {
    let mut request = SendMessage::new(ChatPeerId::from(chat), text);
    if let Some(thread) = thread {
        request = request.with_message_thread_id(thread);
    }
    bot.execute(request).await
}

/// Send a reply to a message, splitting it so each part fits Telegram's limit.
pub async fn send_text(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    reply_to: Option<MessageId>,
    text: &str,
) -> Result<Message, ExecuteError> {
    let chunks = split_text(text, TELEGRAM_MESSAGE_LIMIT);
    let mut last = None;

    for (i, chunk) in chunks.iter().enumerate() {
        let input = InputText::from(chunk.clone()).with_format(ParseMode::Html);
        let mut request = SendMessage::new(ChatPeerId::from(chat), input);
        if let Some(thread) = thread {
            request = request.with_message_thread_id(thread);
        }
        if i == 0 && let Some(msg_id) = reply_to {
			request = request
				.with_reply_parameters(ReplyParameters::default().with_message_id(msg_id));
		}
        last = Some(bot.execute(request).await?);
    }

    Ok(last.expect("at least one chunk"))
}

/// Validate complete HTML, prepare every chunk, then send new messages.
///
/// Chunks are attempted in order on a best-effort basis. A failed chunk is
/// reported to General; a failed report is logged. Later chunks are still
/// attempted because one failure does not predict the next.
///
/// Invalid HTML uses decoded plain text for every chunk. If any chunk fails,
/// the last chunk error is returned after all attempts.
pub async fn send_html_split(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    text: &str,
) -> Result<Option<Message>, ExecuteError> {
    let (chunks, is_html) = match crate::telegram_html::prepare(text, TELEGRAM_MESSAGE_LIMIT) {
        crate::telegram_html::PreparedMessage::Html {
            chunks,
            diagnostics,
        } => {
            for diagnostic in diagnostics {
                warn!(
                    "Telegram HTML repaired: line={} reason={} context={}",
                    diagnostic.line, diagnostic.reason, diagnostic.context
                );
            }
            (chunks, true)
        }
        crate::telegram_html::PreparedMessage::Plain {
            chunks,
            diagnostic,
        } => {
            error!(
                "Telegram HTML validation failed; using decoded plain text: line={} reason={} context={} html={:?}",
                diagnostic.line, diagnostic.reason, diagnostic.context, text
            );
            (chunks, false)
        }
    };

    let total = chunks.len();
    let mut last = None;
    let mut last_error = None;
    for (index, chunk) in chunks.into_iter().enumerate() {
        let input = InputText::from(chunk);
        let input = if is_html {
            input.with_format(ParseMode::Html)
        } else {
            input
        };
        let mut request = SendMessage::new(ChatPeerId::from(chat), input);
        if let Some(thread) = thread {
            request = request.with_message_thread_id(thread);
        }
        match bot.execute(request).await {
            Ok(message) => last = Some(message),
            Err(error) => {
                warn!(
                    "answer chunk failed: chat={chat} thread={thread:?} chunk={} total={total} error={error}",
                    index + 1
                );
                let warning = format!(
                    "❌ Answer chunk {}/{} failed to send.",
                    index + 1,
                    total
                );
                // The original topic may be unavailable while General still accepts messages.
                if let Err(report_error) = send_in(bot, chat, None, warning).await {
                    warn!(
                        "failed to report answer chunk error to General: chat={chat} chunk={} error={report_error}",
                        index + 1
                    );
                }
                last_error = Some(error);
            }
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok(last),
    }
}

/// Edit an existing message's text.
///
/// tgbot's client retries rate limits itself. A rejected HTML payload is
/// resent as plain text, and "message is not modified" means the chat already
/// shows the wanted text, so neither may fail the turn.
pub async fn edit_text(
    bot: &Client,
    chat: ChatId,
    message_id: MessageId,
    text: &str,
) -> Result<(), ExecuteError> {
    edit_text_and_markup(bot, chat, message_id, text, None).await
}

/// Edit an existing message's text and inline keyboard together.
pub async fn edit_text_markup(
    bot: &Client,
    chat: ChatId,
    message_id: MessageId,
    text: &str,
    markup: InlineKeyboardMarkup,
) -> Result<(), ExecuteError> {
    edit_text_and_markup(bot, chat, message_id, text, Some(markup)).await
}

async fn edit_text_and_markup(
    bot: &Client,
    chat: ChatId,
    message_id: MessageId,
    text: &str,
    markup: Option<InlineKeyboardMarkup>,
) -> Result<(), ExecuteError> {
    let chunks = split_text(text, TELEGRAM_MESSAGE_LIMIT);
    let Some(first) = chunks.first() else {
        return Ok(());
    };

    let request = |input: InputText| {
        let request = EditMessageText::for_chat_message(ChatPeerId::from(chat), message_id, input);
        match &markup {
            Some(markup) => request.with_reply_markup(markup.clone()),
            None => request,
        }
    };

    let html = InputText::from(first.clone()).with_format(ParseMode::Html);
    match bot.execute(request(html)).await {
        Ok(_) => Ok(()),
        Err(e) if is_not_modified(&e) => Ok(()),
        Err(e) if is_parse_error(&e) => {
            warn!("HTML rejected, retrying edit as plain text: error={}", e);
            let plain = crate::telegram_html::visible_text(text);
            let plain_chunks = split_text(&plain, TELEGRAM_MESSAGE_LIMIT);
            let Some(first) = plain_chunks.first() else {
                return Ok(());
            };
            let plain = InputText::from(first.clone());
            match bot.execute(request(plain)).await {
                Ok(_) => Ok(()),
                Err(e) if is_not_modified(&e) => Ok(()),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// Delete a message, returning Telegram's error when deletion is not possible.
pub async fn delete_message(
    bot: &Client,
    chat: ChatId,
    message_id: MessageId,
) -> Result<(), ExecuteError> {
    bot.execute(DeleteMessage::new(chat, message_id)).await?;
    Ok(())
}

fn reaction_request(
    chat: ChatId,
    message_id: MessageId,
    emoji: Option<&str>,
) -> SetMessageReaction {
    let request = SetMessageReaction::new(chat, message_id);
    match emoji {
        Some(emoji) => request.with_reaction([ReactionType::emoji(emoji)]),
        None => request.with_reaction(Vec::<ReactionType>::new()),
    }
}

/// Replace the bot's reaction on a message with `emoji`.
pub async fn react(
    bot: &Client,
    chat: ChatId,
    message_id: MessageId,
    emoji: &str,
) -> Result<(), ExecuteError> {
    bot.execute(reaction_request(chat, message_id, Some(emoji)))
        .await?;
    Ok(())
}

/// Remove the bot's reaction with an explicitly empty reaction list.
pub async fn clear_reaction(
    bot: &Client,
    chat: ChatId,
    message_id: MessageId,
) -> Result<(), ExecuteError> {
    bot.execute(reaction_request(chat, message_id, None))
        .await?;
    Ok(())
}

/// Send a "typing" chat action.
pub async fn send_typing(
    bot: &Client,
    chat: ChatId,
    thread: Option<ThreadId>,
) -> Result<(), ExecuteError> {
    let mut request = SendChatAction::new(ChatPeerId::from(chat), ChatAction::Typing);
    if let Some(thread) = thread {
        request = request.with_message_thread_id(thread);
    }
    bot.execute(request).await?;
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
        let mut end = std::cmp::min(start + limit, text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            // Make progress when the limit cannot fit one complete character.
            end += text[start..]
                .chars()
                .next()
                .expect("nonempty remainder")
                .len_utf8();
        }
        if end < text.len()
			&& let Some(newline_pos) = text[start..end].rfind('\n')
		{
			chunks.push(text[start..start + newline_pos + 1].to_string());
			start += newline_pos + 1;
			continue;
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
    fn canonical_threads_map_to_the_telegram_boundary() {
        assert_eq!(thread_field(GENERAL_THREAD_ID), None);
        assert_eq!(thread_field(20), Some(20));
    }
    use smol::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_json_request(stream: &mut smol::net::TcpStream) -> serde_json::Value {
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        let header_end = loop {
            let read = stream.read(&mut buffer).await.expect("read request");
            assert!(read > 0, "connection closed before request headers");
            request.extend_from_slice(&buffer[..read]);
            if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().expect("content length"))
            })
            .expect("request content length");
        while request.len() < header_end + content_length {
            let read = stream.read(&mut buffer).await.expect("read request body");
            assert!(read > 0, "connection closed before request body");
            request.extend_from_slice(&buffer[..read]);
        }
        serde_json::from_slice(&request[header_end..header_end + content_length])
            .expect("request JSON")
    }

    async fn write_json_response(stream: &mut smol::net::TcpStream, body: &str) {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
    }

    async fn spawn_edit_server() -> (std::net::SocketAddr, smol::Task<Vec<serde_json::Value>>) {
        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("edit listener");
        let address = listener.local_addr().expect("edit address");
        let server = smol::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("edit connection");
                requests.push(read_json_request(&mut stream).await);
                let body = if index == 0 {
                    r#"{"ok":false,"description":"can't parse entities"}"#
                } else {
                    r#"{"ok":true,"result":true}"#
                };
                write_json_response(&mut stream, body).await;
            }
            requests
        });
        (address, server)
    }

    fn edit_client(address: std::net::SocketAddr) -> Client {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(1))
            .build()
            .expect("HTTP client");
        client(http, "token")
            .with_host(format!("http://{address}"))
            .with_max_retries(0)
    }

    #[test]
    fn telegram_client_uses_supplied_http_client() {
        smol::block_on(async_compat::Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("proxy listener");
            let address = listener.local_addr().expect("proxy address");
            let proxy = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("proxy connection");
                let mut buffer = [0; 1024];
                let read = stream.read(&mut buffer).await.expect("proxy request");
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let body = r#"{"ok":true,"result":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.expect("proxy response");
                request
            });
            let http = reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(format!("http://{address}")).expect("proxy"))
                .timeout(std::time::Duration::from_secs(1))
                .build()
                .expect("HTTP client");
            let bot = client(http, "token")
                .with_host("http://telegram.invalid")
                .with_max_retries(0);

            let cleared = bot
                .execute(tgbot::types::DeleteWebhook::default())
                .await
                .expect("DeleteWebhook");
            let request = proxy.await;
            assert!(cleared);
            assert!(request.contains("telegram.invalid"), "{request}");
        }));
    }

    #[test]
    fn edit_parse_error_decodes_entities_once() {
        smol::block_on(async_compat::Compat::new(async {
            let (address, server) = spawn_edit_server().await;
            let bot = edit_client(address);

            edit_text(
                &bot,
                1,
                10,
                "<b>&lt;&gt;&amp;&#x1F600;&amp;lt;</b>",
            )
            .await
            .expect("edit fallback");

            let requests = server.await;
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1]["text"], "<>&😀&lt;");
            assert!(requests[1].get("parse_mode").is_none());
        }));
    }

    #[test]
    fn edit_parse_error_converts_complete_html_before_splitting() {
        smol::block_on(async_compat::Compat::new(async {
            let (address, server) = spawn_edit_server().await;
            let bot = edit_client(address);
            let prefix = "a".repeat(TELEGRAM_MESSAGE_LIMIT - 2);
            let text = format!("{prefix}<b>&lt;</b>");

            edit_text(&bot, 1, 10, &text)
                .await
                .expect("edit fallback");

            let requests = server.await;
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1]["text"], format!("{prefix}<"));
        }));
    }

    #[test]
    fn html_split_reports_general_failures_and_continues() {
        smol::block_on(async_compat::Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback listener");
            let address = listener.local_addr().expect("loopback address");
            let server = smol::spawn(async move {
                let mut requests = Vec::new();
                for index in 0..3 {
                    let accepted = smol::future::or(
                        async { Some(listener.accept().await.expect("accept request")) },
                        async {
                            smol::Timer::after(std::time::Duration::from_secs(1)).await;
                            None
                        },
                    )
                    .await;
                    let Some((mut stream, _)) = accepted else {
                        panic!("timed out waiting for request {}", index + 1);
                    };
                    requests.push(read_json_request(&mut stream).await);
                    if index == 2 {
                        write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":30,"date":0,"chat":{"type":"group","id":1,"title":"Test"}}}"#,
                        )
                        .await;
                    }
                }
                requests
            });

            let bot = edit_client(address);
            let text = "a".repeat(TELEGRAM_MESSAGE_LIMIT + 1);
            let result = send_html_split(&bot, 1, Some(20), &text).await;
            let requests = server.await;

            assert!(result.is_err(), "earlier chunk failure must remain visible");
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[0]["message_thread_id"], 20);
            assert!(requests[1].get("message_thread_id").is_none());
            assert!(
                requests[1]["text"]
                    .as_str()
                    .expect("General error text")
                    .contains("chunk 1/2")
            );
            assert_eq!(requests[2]["message_thread_id"], 20);
            assert_eq!(requests[2]["text"], "a");
        }));
    }

    #[test]
    fn clear_reaction_serializes_an_explicit_empty_list() {
        let request = reaction_request(10, 20, None);
        let value = serde_json::to_value(request).expect("serialize reaction request");
        assert_eq!(value["reaction"], serde_json::json!([]));
    }

    #[test]
    fn test_split_short_text() {
        assert_eq!(split_text("hello", 4096), vec!["hello".to_string()]);
    }

    #[test]
    fn test_split_prefers_newline() {
        let text = format!("{}\n{}", "a".repeat(10), "b".repeat(10));
        let chunks = split_text(&text, 12);
        assert_eq!(chunks[0], format!("{}\n", "a".repeat(10)));
        assert_eq!(chunks[1], "b".repeat(10));
    }

    #[test]
    fn test_split_never_splits_utf8_character() {
        let text = format!(
            "{}{}{}",
            "&".repeat(800),
            "x".repeat(95),
            "é".repeat(1000)
        );
        let text = crate::format::escape_html(&text);
        assert!(!text.is_char_boundary(TELEGRAM_MESSAGE_LIMIT));

        let chunks = split_text(&text, TELEGRAM_MESSAGE_LIMIT);

        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.len() <= TELEGRAM_MESSAGE_LIMIT)
        );
        assert_eq!(chunks.concat(), text);
    }
}
