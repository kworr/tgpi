//! Typed, per-conversation Telegram outbox.
//!
//! Producers enqueue commands and return immediately. A lane worker per
//! conversation serializes Telegram calls, coalesces cosmetic updates, retries
//! rate limits, and logs best-effort failures without blocking the request side.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_compat::Compat;
use log::warn;
use smol::channel as mpsc;
use tgbot::api::Client;
use tgbot::types::{
    AnswerCallbackQuery, CreateForumTopic, GetFile, InlineKeyboardMarkup, Message, ReplyMarkup,
};

use crate::bot::state::ChatKey;
use crate::bot::transport::{self, ChatId, MessageId, RichMedia, ThreadId};
use crate::bot::status;
use crate::config::TgpiConfig;
use crate::error::{Result, fail};
use crate::store::ChatStore;

/// Telegram only shows a typing action briefly, so a slow request is dropped.
const TYPING_DEADLINE: Duration = Duration::from_secs(2);
/// Status and progress edits are cosmetic; the next refresh supersedes a lost one.
const QUIET_EDIT_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageFormat {
    Plain,
    Html,
}

pub type Reply<T> = mpsc::Sender<Result<T>>;

/// Owned status inputs carried in an outbox command.
pub struct StatusRequest {
    pub config: Arc<TgpiConfig>,
    pub store: Arc<ChatStore>,
    pub key: ChatKey,
    pub chat: ChatId,
    pub thread: Option<ThreadId>,
    pub session_path: PathBuf,
}

impl StatusRequest {
    pub fn new(
        config: &Arc<TgpiConfig>,
        store: &Arc<ChatStore>,
        key: &ChatKey,
        chat: ChatId,
        thread: Option<ThreadId>,
        session_path: &std::path::Path,
    ) -> Self {
        Self {
            config: config.clone(),
            store: store.clone(),
            key: key.clone(),
            chat,
            thread,
            session_path: session_path.to_path_buf(),
        }
    }
}

/// Borrowed status inputs passed to the local handler inside a lane.
fn status_target<'a>(
    bot: &'a Client,
    request: &'a StatusRequest,
) -> status::StatusTarget<'a> {
    status::StatusTarget {
        bot,
        config: &request.config,
        store: &request.store,
        key: &request.key,
        chat: request.chat,
        thread: request.thread,
        session_path: &request.session_path,
    }
}

/// One side-effecting Telegram operation owned by an outbox lane.
pub enum OutboxAction {
    Typing {
        chat: ChatId,
        thread: Option<ThreadId>,
    },
    Send {
        chat: ChatId,
        thread: Option<ThreadId>,
        text: String,
        format: MessageFormat,
        markup: Option<ReplyMarkup>,
        reply: Option<Reply<Message>>,
    },
    SendText {
        chat: ChatId,
        thread: Option<ThreadId>,
        reply_to: Option<MessageId>,
        text: String,
        reply: Option<Reply<Message>>,
    },
    SendError {
        chat: ChatId,
        thread: Option<ThreadId>,
        text: String,
        reply: Option<Reply<Message>>,
    },
    EditText {
        chat: ChatId,
        message_id: MessageId,
        text: String,
        markup: Option<InlineKeyboardMarkup>,
        quiet: bool,
        reply: Option<Reply<()>>,
    },
    Delete {
        chat: ChatId,
        message_id: MessageId,
        reply: Option<Reply<()>>,
    },
    Reaction {
        chat: ChatId,
        message_id: MessageId,
        emoji: Option<String>,
        reply: Option<Reply<()>>,
    },
    RichSend {
        chat: ChatId,
        thread: Option<ThreadId>,
        markdown: String,
        media: Vec<RichMedia>,
        reply: Reply<Message>,
    },
    RichEdit {
        chat: ChatId,
        message_id: MessageId,
        markdown: String,
        media: Vec<RichMedia>,
        reply: Reply<()>,
    },
    GetFile {
        file_id: String,
        reply: Reply<Option<String>>,
    },
    CreateTopic {
        chat_id: ChatId,
        title: String,
        reply: Reply<i64>,
    },
    AnswerCallback {
        query_id: String,
        text: Option<String>,
        reply: Option<Reply<()>>,
    },
    VoiceProgress {
        chat: ChatId,
        thread: Option<ThreadId>,
        text: String,
        start: bool,
    },
    EnsureStatus {
        target: StatusRequest,
        active: bool,
    },
    RefreshStatus {
        target: StatusRequest,
        active: bool,
    },
    ResetStatus {
        target: StatusRequest,
        fallback: String,
    },
    SyncTopic {
        target: StatusRequest,
    },
    DropPinNotice {
        store: Arc<ChatStore>,
        chat: ChatId,
        notice: MessageId,
        pinned: MessageId,
    },
}

impl OutboxAction {
    /// Whether a newer queued action makes this one redundant.
    fn supersedes(&self, older: &OutboxAction) -> bool {
        match (self, older) {
            (
                Self::Typing { chat, thread },
                Self::Typing {
                    chat: old_chat,
                    thread: old_thread,
                },
            ) => chat == old_chat && thread == old_thread,
            (
                Self::EditText {
                    chat,
                    message_id,
                    quiet: true,
                    ..
                },
                Self::EditText {
                    chat: old_chat,
                    message_id: old_message,
                    quiet: true,
                    ..
                },
            ) => chat == old_chat && message_id == old_message,
            (
                Self::RefreshStatus { target, .. },
                Self::RefreshStatus {
                    target: old_target,
                    ..
                },
            ) => target.key == old_target.key,
            (
                Self::VoiceProgress {
                    chat,
                    start: true,
                    ..
                },
                Self::VoiceProgress {
                    chat: old_chat, ..
                },
            ) => chat == old_chat,
            (
                Self::VoiceProgress {
                    chat,
                    start: false,
                    ..
                },
                Self::VoiceProgress {
                    chat: old_chat,
                    start: false,
                    ..
                },
            ) => chat == old_chat,
            _ => false,
        }
    }
}

impl OutboxAction {
    /// Cosmetic writes never block functional messages for the same chat.
    fn is_cosmetic(&self) -> bool {
        matches!(
            self,
            Self::Typing { .. }
                | Self::VoiceProgress { .. }
                | Self::RefreshStatus { .. }
                | Self::DropPinNotice { .. }
                | Self::EditText { quiet: true, .. }
                | Self::Reaction { reply: None, .. }
                | Self::Delete { reply: None, .. }
        )
    }
}

struct QueuedCommand {
    bot: Client,
    action: OutboxAction,
}

fn coalesce(queue: &mut VecDeque<QueuedCommand>) {
    let mut index = 0;
    while index < queue.len() {
        let superseded = queue
            .iter()
            .skip(index + 1)
            .any(|newer| newer.action.supersedes(&queue[index].action));
        if superseded {
            queue.remove(index);
        } else {
            index += 1;
        }
    }
}

async fn run_with_deadline<F: Future>(future: F, deadline: Duration) -> Option<F::Output> {
    smol::future::or(
        async { Some(future.await) },
        async {
            smol::Timer::after(deadline).await;
            None
        },
    )
    .await
}

fn log_quiet<T>(result: Option<Result<T>>, what: &str) {
    match result {
        Some(Ok(_)) => {}
        Some(Err(error)) => warn!("{what} failed: error={error}"),
        None => warn!("{what} timed out"),
    }
}

fn send_reply<T>(reply: Reply<T>, result: Result<T>, what: &str) {
    if let Err(error) = reply.try_send(result) {
        warn!("cannot deliver outbox result for {what}: error={error}");
    }
}

#[derive(Default)]
struct LaneState {
    progress_message: Option<MessageId>,
}

async fn execute(bot: Client, action: OutboxAction, state: &mut LaneState) {
    match action {
        OutboxAction::Typing { chat, thread } => {
            let result = run_with_deadline(
                transport::send_typing(&bot, chat, thread),
                TYPING_DEADLINE,
            )
            .await;
            log_quiet(result, "send typing indicator");
        }
        OutboxAction::Send {
            chat,
            thread,
            text,
            format,
            markup,
            reply,
        } => {
            let result = match (format, markup) {
                (MessageFormat::Plain, None) => {
                    transport::send_in(&bot, chat, thread, text).await
                }
                (MessageFormat::Html, None) => {
                    transport::send_in_html(&bot, chat, thread, text).await
                }
                (_, Some(markup)) => {
                    transport::send_in_with_markup(&bot, chat, thread, text, markup).await
                }
            };
            match reply {
                Some(reply) => send_reply(reply, result, "send message"),
                None => log_quiet(Some(result), "send message"),
            }
        }
        OutboxAction::SendText {
            chat,
            thread,
            reply_to,
            text,
            reply,
        } => {
            let result = transport::send_text(&bot, chat, thread, reply_to, &text).await;
            match reply {
                Some(reply) => send_reply(reply, result, "send text"),
                None => log_quiet(Some(result), "send text"),
            }
        }
        OutboxAction::SendError {
            chat,
            thread,
            text,
            reply,
        } => {
            let result = transport::send_error(&bot, chat, thread, &text).await;
            match reply {
                Some(reply) => send_reply(reply, result, "send error"),
                None => log_quiet(Some(result), "send error"),
            }
        }
        OutboxAction::EditText {
            chat,
            message_id,
            text,
            markup,
            quiet,
            reply,
        } => {
            let future = async {
                match markup {
                    Some(markup) => {
                        transport::edit_text_markup(&bot, chat, message_id, &text, markup).await
                    }
                    None => transport::edit_text(&bot, chat, message_id, &text).await,
                }
            };
            if quiet {
                let result = run_with_deadline(future, QUIET_EDIT_DEADLINE).await;
                log_quiet(result, "edit status message");
            } else {
                let result = future.await;
                match reply {
                    Some(reply) => send_reply(reply, result, "edit message"),
                    None => log_quiet(Some(result), "edit message"),
                }
            }
        }
        OutboxAction::Delete {
            chat,
            message_id,
            reply,
        } => {
            let result = transport::delete_message(&bot, chat, message_id).await;
            match reply {
                Some(reply) => send_reply(reply, result, "delete message"),
                None => log_quiet(Some(result), "delete message"),
            }
        }
        OutboxAction::Reaction {
            chat,
            message_id,
            emoji,
            reply,
        } => {
            let result = match emoji {
                Some(emoji) => transport::react(&bot, chat, message_id, &emoji).await,
                None => transport::clear_reaction(&bot, chat, message_id).await,
            };
            match reply {
                Some(reply) => send_reply(reply, result, "set reaction"),
                None => log_quiet(Some(result), "set reaction"),
            }
        }
        OutboxAction::RichSend {
            chat,
            thread,
            markdown,
            media,
            reply,
        } => {
            let result =
                transport::send_rich(&bot, chat, thread, &markdown, &media).await;
            send_reply(reply, result, "send rich message");
        }
        OutboxAction::RichEdit {
            chat,
            message_id,
            markdown,
            media,
            reply,
        } => {
            let result =
                transport::edit_rich(&bot, chat, message_id, &markdown, &media).await;
            send_reply(reply, result, "edit rich message");
        }
        OutboxAction::GetFile { file_id, reply } => {
            let result = transport::execute_retrying(&bot, || GetFile::new(file_id.clone()))
                .await
                .map(|file| file.file_path);
            send_reply(reply, result, "get file path");
        }
        OutboxAction::CreateTopic {
            chat_id,
            title,
            reply,
        } => {
            let result = transport::execute_retrying(&bot, || {
                CreateForumTopic::new(chat_id, title.clone())
            })
            .await
            .map(|topic| topic.message_thread_id);
            send_reply(reply, result, "create forum topic");
        }
        OutboxAction::AnswerCallback {
            query_id,
            text,
            reply,
        } => {
            let result = transport::execute_retrying(&bot, || {
                let request = AnswerCallbackQuery::new(query_id.clone());
                match &text {
                    Some(text) => request.with_text(text.clone()),
                    None => request,
                }
            })
            .await
            .map(|_: bool| ());
            match reply {
                Some(reply) => send_reply(reply, result, "answer callback"),
                None => log_quiet(Some(result), "answer callback"),
            }
        }
        OutboxAction::VoiceProgress {
            chat,
            thread,
            text,
            start,
        } => {
            if start {
                let result = run_with_deadline(
                    transport::send_in(&bot, chat, thread, text),
                    QUIET_EDIT_DEADLINE,
                )
                .await;
                match result {
                    Some(Ok(message)) => state.progress_message = Some(message.id),
                    Some(Err(error)) => {
                        warn!("send voice progress failed: error={error}");
                    }
                    None => warn!("send voice progress timed out"),
                }
            } else if let Some(message_id) = state.progress_message {
                let result = run_with_deadline(
                    transport::edit_text(&bot, chat, message_id, &text),
                    QUIET_EDIT_DEADLINE,
                )
                .await;
                log_quiet(result, "edit voice progress");
            } else {
                warn!("voice progress update without a posted message");
            }
        }
        OutboxAction::EnsureStatus { target, active } => {
            let status_target = status_target(&bot, &target);
            status::ensure_local(status_target, active).await;
        }
        OutboxAction::RefreshStatus { target, active } => {
            let status_target = status_target(&bot, &target);
            status::refresh_local(status_target, active).await;
        }
        OutboxAction::ResetStatus { target, fallback } => {
            let posted = {
                let status_target = status_target(&bot, &target);
                status::reset_local(status_target).await
            };
            if posted.is_none()
                && let Err(error) = transport::send_in_html(
                    &bot,
                    target.chat,
                    target.thread,
                    fallback,
                )
                .await
            {
                warn!("send session confirmation failed: error={error}");
            }
        }
        OutboxAction::SyncTopic { target } => {
            let status_target = status_target(&bot, &target);
            status::sync_topic_local(status_target).await;
        }
        OutboxAction::DropPinNotice {
            store,
            chat,
            notice,
            pinned,
        } => {
            status::drop_pin_notice_local(&bot, &store, chat, notice, pinned).await;
        }
    }
}

async fn run_lane(rx: mpsc::Receiver<QueuedCommand>) {
    let mut lane = LaneState::default();
    let mut queue = VecDeque::new();
    loop {
        if queue.is_empty() {
            match rx.recv().await {
                Ok(command) => queue.push_back(command),
                Err(_) => break,
            }
        }
        while let Ok(command) = rx.try_recv() {
            queue.push_back(command);
        }
        coalesce(&mut queue);
        let Some(command) = queue.pop_front() else {
            continue;
        };
        execute(command.bot, command.action, &mut lane).await;
    }
}

type LaneSender = mpsc::Sender<QueuedCommand>;
type LaneMap = HashMap<(Option<ChatId>, bool), LaneSender>;

/// Cloneable handle to every per-conversation lane.
#[derive(Clone, Default)]
pub struct Outbox {
    lanes: Arc<Mutex<LaneMap>>,
}

impl Outbox {
    fn enqueue(
        &self,
        bot: &Client,
        key: Option<ChatId>,
        action: OutboxAction,
    ) -> Result<()> {
        let lane_key = (key, action.is_cosmetic());
        let sender = {
            let mut lanes = self.lanes.lock().expect("outbox lanes lock");
            lanes
                .entry(lane_key)
                .or_insert_with(|| {
                    let (tx, rx) = mpsc::unbounded();
                    smol::spawn(Compat::new(run_lane(rx))).detach();
                    tx
                })
                .clone()
        };
        sender
            .try_send(QueuedCommand {
                bot: bot.clone(),
                action,
            })
            .map_err(|error| fail(format!("outbox lane stopped: {error}")))
    }

    fn enqueue_logged(
        &self,
        bot: &Client,
        key: Option<ChatId>,
        action: OutboxAction,
        what: &str,
    ) {
        if let Err(error) = self.enqueue(bot, key, action) {
            warn!("cannot queue {what}: error={error}");
        }
    }

    async fn request<T: Send + 'static>(
        &self,
        bot: &Client,
        key: Option<ChatId>,
        make: impl FnOnce(Reply<T>) -> OutboxAction,
    ) -> Result<T> {
        let (reply, receiver) = mpsc::bounded(1);
        self.enqueue(bot, key, make(reply))?;
        match receiver.recv().await {
            Ok(result) => result,
            Err(_) => Err(fail("outbox lane stopped before replying")),
        }
    }

    pub fn typing(&self, bot: &Client, chat: ChatId, thread: Option<ThreadId>) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Typing { chat, thread },
            "typing indicator",
        );
    }

    pub fn send_in(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Send {
                chat,
                thread,
                text: text.into(),
                format: MessageFormat::Plain,
                markup: None,
                reply: None,
            },
            "message",
        );
    }

    pub fn send_in_html(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Send {
                chat,
                thread,
                text: text.into(),
                format: MessageFormat::Html,
                markup: None,
                reply: None,
            },
            "HTML message",
        );
    }

    pub fn send_in_with_markup(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
        markup: ReplyMarkup,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Send {
                chat,
                thread,
                text: text.into(),
                format: MessageFormat::Html,
                markup: Some(markup),
                reply: None,
            },
            "message with markup",
        );
    }

    pub async fn send_in_html_await(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
    ) -> Result<Message> {
        let key = Some(chat);
        let text = text.into();
        self.request(bot, key, move |reply| OutboxAction::Send {
            chat,
            thread,
            text,
            format: MessageFormat::Html,
            markup: None,
            reply: Some(reply),
        })
        .await
    }

    pub async fn send_in_with_markup_await(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
        markup: ReplyMarkup,
    ) -> Result<Message> {
        let key = Some(chat);
        let text = text.into();
        self.request(bot, key, move |reply| OutboxAction::Send {
            chat,
            thread,
            text,
            format: MessageFormat::Html,
            markup: Some(markup),
            reply: Some(reply),
        })
        .await
    }

    pub async fn send_in_markup_await(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
        markup: InlineKeyboardMarkup,
    ) -> Result<Message> {
        self.send_in_with_markup_await(
            bot,
            chat,
            thread,
            text,
            ReplyMarkup::InlineKeyboardMarkup(markup),
        )
        .await
    }

    pub fn send_text(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        reply_to: Option<MessageId>,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::SendText {
                chat,
                thread,
                reply_to,
                text: text.into(),
                reply: None,
            },
            "split text message",
        );
    }

    pub fn send_error(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::SendError {
                chat,
                thread,
                text: text.into(),
                reply: None,
            },
            "error message",
        );
    }

    pub fn edit_text_quiet(
        &self,
        bot: &Client,
        chat: ChatId,
        message_id: MessageId,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::EditText {
                chat,
                message_id,
                text: text.into(),
                markup: None,
                quiet: true,
                reply: None,
            },
            "status edit",
        );
    }

    pub async fn edit_text_await(
        &self,
        bot: &Client,
        chat: ChatId,
        message_id: MessageId,
        text: impl Into<String>,
    ) -> Result<()> {
        let key = Some(chat);
        let text = text.into();
        self.request(bot, key, move |reply| OutboxAction::EditText {
            chat,
            message_id,
            text,
            markup: None,
            quiet: false,
            reply: Some(reply),
        })
        .await
    }

    pub async fn edit_text_markup_await(
        &self,
        bot: &Client,
        chat: ChatId,
        message_id: MessageId,
        text: impl Into<String>,
        markup: InlineKeyboardMarkup,
    ) -> Result<()> {
        let key = Some(chat);
        let text = text.into();
        self.request(bot, key, move |reply| OutboxAction::EditText {
            chat,
            message_id,
            text,
            markup: Some(markup),
            quiet: false,
            reply: Some(reply),
        })
        .await
    }

    pub fn delete_message(&self, bot: &Client, chat: ChatId, message_id: MessageId) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Delete {
                chat,
                message_id,
                reply: None,
            },
            "message deletion",
        );
    }

    pub async fn delete_message_await(
        &self,
        bot: &Client,
        chat: ChatId,
        message_id: MessageId,
    ) -> Result<()> {
        let key = Some(chat);
        self.request(bot, key, move |reply| OutboxAction::Delete {
            chat,
            message_id,
            reply: Some(reply),
        })
        .await
    }

    pub fn react(&self, bot: &Client, chat: ChatId, message_id: MessageId, emoji: &str) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Reaction {
                chat,
                message_id,
                emoji: Some(emoji.to_string()),
                reply: None,
            },
            "reaction",
        );
    }

    pub fn clear_reaction(&self, bot: &Client, chat: ChatId, message_id: MessageId) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::Reaction {
                chat,
                message_id,
                emoji: None,
                reply: None,
            },
            "reaction cleanup",
        );
    }

    pub async fn send_rich_await(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        markdown: impl Into<String>,
        media: Vec<RichMedia>,
    ) -> Result<Message> {
        let key = Some(chat);
        let markdown = markdown.into();
        self.request(bot, key, move |reply| OutboxAction::RichSend {
            chat,
            thread,
            markdown,
            media,
            reply,
        })
        .await
    }

    pub async fn edit_rich_await(
        &self,
        bot: &Client,
        chat: ChatId,
        message_id: MessageId,
        markdown: impl Into<String>,
        media: Vec<RichMedia>,
    ) -> Result<()> {
        let key = Some(chat);
        let markdown = markdown.into();
        self.request(bot, key, move |reply| OutboxAction::RichEdit {
            chat,
            message_id,
            markdown,
            media,
            reply,
        })
        .await
    }

    pub async fn get_file_path(&self, bot: &Client, file_id: &str) -> Result<Option<String>> {
        let file_id = file_id.to_string();
        self.request(bot, None, move |reply| OutboxAction::GetFile {
            file_id,
            reply,
        })
        .await
    }

    pub async fn create_topic_await(
        &self,
        bot: &Client,
        chat_id: ChatId,
        title: &str,
    ) -> Result<i64> {
        let title = title.to_string();
        self.request(bot, Some(chat_id), move |reply| OutboxAction::CreateTopic {
            chat_id,
            title,
            reply,
        })
        .await
    }

    pub fn answer_callback(&self, bot: &Client, query_id: &str, text: Option<&str>) {
        self.enqueue_logged(
            bot,
            None,
            OutboxAction::AnswerCallback {
                query_id: query_id.to_string(),
                text: text.map(str::to_string),
                reply: None,
            },
            "callback answer",
        );
    }

    pub fn voice_progress_start(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::VoiceProgress {
                chat,
                thread,
                text: text.into(),
                start: true,
            },
            "voice progress",
        );
    }

    pub fn voice_progress_edit(
        &self,
        bot: &Client,
        chat: ChatId,
        text: impl Into<String>,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::VoiceProgress {
                chat,
                thread: None,
                text: text.into(),
                start: false,
            },
            "voice progress update",
        );
    }

    pub fn ensure_status(&self, bot: &Client, target: StatusRequest, active: bool) {
        let lane = Some(target.chat);
        self.enqueue_logged(
            bot,
            lane,
            OutboxAction::EnsureStatus { target, active },
            "status message",
        );
    }

    pub fn refresh_status(&self, bot: &Client, target: StatusRequest, active: bool) {
        let lane = Some(target.chat);
        self.enqueue_logged(
            bot,
            lane,
            OutboxAction::RefreshStatus { target, active },
            "status refresh",
        );
    }

    pub fn reset_status(
        &self,
        bot: &Client,
        target: StatusRequest,
        fallback: impl Into<String>,
    ) {
        let lane = Some(target.chat);
        self.enqueue_logged(
            bot,
            lane,
            OutboxAction::ResetStatus {
                target,
                fallback: fallback.into(),
            },
            "status reset",
        );
    }

    pub fn sync_topic(&self, bot: &Client, target: StatusRequest) {
        let lane = Some(target.chat);
        self.enqueue_logged(
            bot,
            lane,
            OutboxAction::SyncTopic { target },
            "topic rename",
        );
    }

    pub fn drop_pin_notice(
        &self,
        bot: &Client,
        store: &Arc<ChatStore>,
        chat: ChatId,
        notice: MessageId,
        pinned: MessageId,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::DropPinNotice {
                store: store.clone(),
                chat,
                notice,
                pinned,
            },
            "pin notice deletion",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::actor::tests::{read_json_request, write_json_response};

    fn client(address: std::net::SocketAddr) -> Client {
        crate::bot::actor::tests::loopback_client(address)
    }

    #[test]
    fn quiet_edits_coalesce_to_the_latest_text() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let (started_tx, started_rx) = mpsc::bounded(1);
            let (release_tx, release_rx) = mpsc::bounded(1);
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("first edit");
                let first = read_json_request(&mut stream).await;
                let _ = started_tx.try_send(());
                let _ = release_rx.recv().await;
                write_json_response(&mut stream, r#"{"ok":true,"result":true}"#)
                    .await
                    .expect("first response");
                let (mut stream, _) = listener.accept().await.expect("last edit");
                let second = read_json_request(&mut stream).await;
                write_json_response(&mut stream, r#"{"ok":true,"result":true}"#)
                    .await
                    .expect("second response");
                (first, second)
            });

            let bot = client(address);
            let outbox = Outbox::default();
            outbox.edit_text_quiet(&bot, 10, 5, "first");
            let started = smol::future::or(
                async { started_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(1)).await;
                    false
                },
            )
            .await;
            assert!(started, "first quiet edit did not start");
            outbox.edit_text_quiet(&bot, 10, 5, "second");
            outbox.edit_text_quiet(&bot, 10, 5, "third");
            let _ = release_tx.try_send(());
            let (first, second) = server.await;
            assert_eq!(first["text"], "first");
            assert_eq!(second["text"], "third", "middle quiet edit was not coalesced");
        }));
    }
}
