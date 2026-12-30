//! Typed, per-conversation Telegram outbox.
//!
//! Producers enqueue commands and return immediately. A lane worker per
//! conversation serializes Telegram calls, coalesces cosmetic updates, retries
//! rate limits, and logs best-effort failures without blocking the request side.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_compat::Compat;
use log::warn;
use smol::channel as mpsc;
use tgbot::api::Client;
use tgbot::types::{
    AnswerCallbackQuery, CreateForumTopic, GetFile, InlineKeyboardMarkup, Message, ReplyMarkup,
};

use crate::bot::picker::{ExpireOutcome, ModelPicker, PickerCache};
use crate::bot::state::{BotChatState, ChatKey, DEFAULT_QUESTION_TTL, DefaultQuestionToken};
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

/// Identifies one voice transcription's progress message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VoiceProgressToken(u64);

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

/// Owned inputs for posting a model picker through the outbox.
pub struct PickerPost {
    pub chat: ChatId,
    pub thread: Option<ThreadId>,
    pub text: String,
    pub markup: InlineKeyboardMarkup,
    pub picker: ModelPicker,
    pub cache: PickerCache,
}

/// Owned inputs for posting the global-default confirmation question.
pub struct DefaultQuestionPost {
    pub chat: ChatId,
    pub thread: Option<ThreadId>,
    pub text: String,
    pub markup: InlineKeyboardMarkup,
    pub model_id: String,
    pub chat_state: BotChatState,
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
    PostPicker {
        post: PickerPost,
        reply: Reply<()>,
    },
    ClearPicker {
        chat: ChatId,
        thread: Option<ThreadId>,
        cache: PickerCache,
        reply: Reply<()>,
    },
    PostDefaultQuestion {
        post: DefaultQuestionPost,
        reply: Reply<()>,
    },
    Flush {
        reply: Reply<()>,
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
        token: VoiceProgressToken,
        text: String,
        start: bool,
        terminal: bool,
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
                    token,
                    start: true,
                    ..
                },
                Self::VoiceProgress {
                    chat: old_chat,
                    token: old_token,
                    ..
                },
            ) => chat == old_chat && token == old_token,
            (
                Self::VoiceProgress {
                    chat,
                    token,
                    start: false,
                    terminal: true,
                    ..
                },
                Self::VoiceProgress {
                    chat: old_chat,
                    token: old_token,
                    start: false,
                    ..
                },
            ) => chat == old_chat && token == old_token,
            (
                Self::VoiceProgress {
                    chat,
                    token,
                    start: false,
                    terminal: false,
                    ..
                },
                Self::VoiceProgress {
                    chat: old_chat,
                    token: old_token,
                    start: false,
                    terminal: false,
                    ..
                },
            ) => chat == old_chat && token == old_token,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum LaneKind {
    Functional,
    Cosmetic,
    Callback,
}

impl LaneKind {
    fn is_cosmetic(self) -> bool {
        matches!(self, Self::Cosmetic)
    }
}

impl OutboxAction {
    fn lane_kind(&self) -> LaneKind {
        match self {
            Self::AnswerCallback { .. } => LaneKind::Callback,
            action if action.is_cosmetic() => LaneKind::Cosmetic,
            _ => LaneKind::Functional,
        }
    }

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
    progress_messages: HashMap<VoiceProgressToken, MessageId>,
}

async fn execute(bot: Client, action: OutboxAction, state: &mut LaneState, outbox: &Outbox) {
    execute_with_deadline(bot, action, state, outbox, QUIET_EDIT_DEADLINE).await;
}

async fn execute_with_deadline(
    bot: Client,
    action: OutboxAction,
    state: &mut LaneState,
    outbox: &Outbox,
    deadline: Duration,
) {
    if action.is_cosmetic() {
        if run_with_deadline(
            execute_action(bot, action, state, outbox),
            deadline,
        )
        .await
        .is_none()
        {
            warn!(
                "cosmetic Telegram action timed out: deadline_secs={}",
                deadline.as_secs()
            );
        }
    } else {
        execute_action(bot, action, state, outbox).await;
    }
}

async fn execute_action(bot: Client, action: OutboxAction, state: &mut LaneState, outbox: &Outbox) {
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
        OutboxAction::PostPicker { post, reply } => {
            let PickerPost {
                chat,
                thread,
                text,
                markup,
                picker,
                cache,
            } = post;
            let result = match transport::send_in_with_markup(
                &bot,
                chat,
                thread,
                text,
                ReplyMarkup::InlineKeyboardMarkup(markup),
            )
            .await
            {
                Ok(message) => {
                    let old = cache.insert(chat, message.id, thread, picker).await;
                    if let Some((old_chat, old_message)) = old {
                        outbox.delete_message(&bot, old_chat, old_message);
                    }
                    schedule_picker_expiry(bot.clone(), outbox.clone(), cache, chat, message.id);
                    Ok(())
                }
                Err(error) => Err(error),
            };
            send_reply(reply, result, "send picker");
        }
        OutboxAction::ClearPicker {
            chat,
            thread,
            cache,
            reply,
        } => {
            if let Some((old_chat, old_message)) = cache.remove_active(chat, thread).await {
                outbox.delete_message(&bot, old_chat, old_message);
            }
            send_reply(reply, Ok(()), "clear picker");
        }
        OutboxAction::PostDefaultQuestion { post, reply } => {
            let DefaultQuestionPost {
                chat,
                thread,
                text,
                markup,
                model_id,
                chat_state,
            } = post;
            let result = match transport::send_in_with_markup(
                &bot,
                chat,
                thread,
                text,
                ReplyMarkup::InlineKeyboardMarkup(markup),
            )
            .await
            {
                Ok(message) => {
                    let token = chat_state
                        .set_default_question(chat, message.id, thread, model_id)
                        .await;
                    schedule_default_question_expiry(
                        bot.clone(),
                        outbox.clone(),
                        chat_state,
                        chat,
                        token,
                    );
                    Ok(())
                }
                Err(error) => Err(error),
            };
            send_reply(reply, result, "send default question");
        }
        OutboxAction::Flush { reply } => {
            send_reply(reply, Ok(()), "drain barrier");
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
            token,
            text,
            start,
            terminal,
        } => {
            if start {
                let result = run_with_deadline(
                    transport::send_in(&bot, chat, thread, text),
                    QUIET_EDIT_DEADLINE,
                )
                .await;
                match result {
                    Some(Ok(message)) => {
                        state.progress_messages.insert(token, message.id);
                    }
                    Some(Err(error)) => {
                        state.progress_messages.remove(&token);
                        warn!("send voice progress failed: error={error}");
                    }
                    None => {
                        state.progress_messages.remove(&token);
                        warn!("send voice progress timed out");
                    }
                }
            } else {
                let message_id = state.progress_messages.get(&token).copied();
                if terminal {
                    // Release the mapping before awaiting the final edit so a
                    // cosmetic deadline drop cannot leak it.
                    state.progress_messages.remove(&token);
                }
                if let Some(message_id) = message_id {
                    let result = run_with_deadline(
                        transport::edit_text(&bot, chat, message_id, &text),
                        QUIET_EDIT_DEADLINE,
                    )
                    .await;
                    log_quiet(result, "edit voice progress");
                } else {
                    warn!(
                        "voice progress update without a posted message: token={}",
                        token.0
                    );
                }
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

fn schedule_picker_expiry(
    bot: Client,
    outbox: Outbox,
    cache: PickerCache,
    chat: ChatId,
    message: MessageId,
) {
    smol::spawn(Compat::new(async move {
        loop {
            let Some(deadline) = cache.deadline(chat, message).await else {
                break;
            };
            let now = Instant::now();
            if deadline > now {
                smol::Timer::after(deadline - now).await;
            }
            match cache.expire_if_due(chat, message).await {
                ExpireOutcome::Removed(_) => {
                    outbox.delete_message(&bot, chat, message);
                    break;
                }
                ExpireOutcome::NotDue(_) => continue,
                ExpireOutcome::Gone => break,
            }
        }
    }))
    .detach();
}

fn schedule_default_question_expiry(
    bot: Client,
    outbox: Outbox,
    chat_state: BotChatState,
    chat_id: ChatId,
    token: DefaultQuestionToken,
) {
    smol::spawn(Compat::new(async move {
        smol::Timer::after(DEFAULT_QUESTION_TTL).await;
        if let Some(question) = chat_state.expire_default_question(chat_id, token).await {
            outbox.delete_message(&bot, question.chat_id, question.message_id);
        }
    }))
    .detach();
}

async fn run_lane(rx: mpsc::Receiver<QueuedCommand>, outbox: Outbox) {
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
        execute(command.bot, command.action, &mut lane, &outbox).await;
    }
}

type LaneSender = mpsc::Sender<QueuedCommand>;
type LaneMap = HashMap<(Option<ChatId>, LaneKind), LaneSender>;

/// Cloneable handle to every per-conversation lane.
#[derive(Clone, Default)]
pub struct Outbox {
    lanes: Arc<Mutex<LaneMap>>,
    next_voice_token: Arc<AtomicU64>,
}

impl Outbox {
    fn enqueue(
        &self,
        bot: &Client,
        key: Option<ChatId>,
        action: OutboxAction,
    ) -> Result<()> {
        let lane_key = (key, action.lane_kind());
        let lane_outbox = self.clone();
        let sender = {
            let mut lanes = self.lanes.lock().expect("outbox lanes lock");
            lanes
                .entry(lane_key)
                .or_insert_with(|| {
                    let (tx, rx) = mpsc::unbounded();
                    smol::spawn(Compat::new(run_lane(rx, lane_outbox))).detach();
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

    /// Wait for work already queued in functional lanes, bounded by `timeout`.
    /// Producers keep enqueueing without blocking; cosmetic lanes are not awaited.
    pub async fn drain_functional(&self, bot: &Client, timeout: Duration) {
        let mut receivers = Vec::new();
        {
            let lanes = self.lanes.lock().expect("outbox lanes lock");
            for ((key, kind), sender) in lanes.iter() {
                if kind.is_cosmetic() {
                    continue;
                }
                let (reply, receiver) = mpsc::bounded(1);
                if let Err(error) = sender.try_send(QueuedCommand {
                    bot: bot.clone(),
                    action: OutboxAction::Flush { reply },
                }) {
                    warn!("cannot queue outbox drain barrier: key={key:?} error={error}");
                    continue;
                }
                receivers.push(receiver);
            }
        }
        let drain = async move {
            for receiver in receivers {
                if let Err(error) = receiver.recv().await {
                    warn!("outbox drain barrier channel closed: error={error}");
                }
            }
        };
        if run_with_deadline(drain, timeout).await.is_none() {
            warn!(
                "outbox functional drain timed out: timeout_secs={}",
                timeout.as_secs()
            );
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

    pub async fn post_picker_await(&self, bot: &Client, post: PickerPost) -> Result<()> {
        let key = Some(post.chat);
        self.request(bot, key, move |reply| OutboxAction::PostPicker { post, reply })
            .await
    }

    pub async fn clear_picker_await(
        &self,
        bot: &Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        cache: PickerCache,
    ) -> Result<()> {
        let key = Some(chat);
        self.request(bot, key, move |reply| OutboxAction::ClearPicker {
            chat,
            thread,
            cache,
            reply,
        })
        .await
    }

    pub async fn post_default_question_await(
        &self,
        bot: &Client,
        post: DefaultQuestionPost,
    ) -> Result<()> {
        let key = Some(post.chat);
        self.request(bot, key, move |reply| {
            OutboxAction::PostDefaultQuestion { post, reply }
        })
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
    ) -> VoiceProgressToken {
        let token = VoiceProgressToken(self.next_voice_token.fetch_add(1, Ordering::Relaxed));
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::VoiceProgress {
                chat,
                thread,
                token,
                text: text.into(),
                start: true,
                terminal: false,
            },
            "voice progress",
        );
        token
    }

    pub fn voice_progress_edit(
        &self,
        bot: &Client,
        chat: ChatId,
        token: VoiceProgressToken,
        text: impl Into<String>,
    ) {
        self.voice_progress_update(bot, chat, token, text.into(), false);
    }

    pub fn voice_progress_finish(
        &self,
        bot: &Client,
        chat: ChatId,
        token: VoiceProgressToken,
        text: impl Into<String>,
    ) {
        self.voice_progress_update(bot, chat, token, text.into(), true);
    }

    fn voice_progress_update(
        &self,
        bot: &Client,
        chat: ChatId,
        token: VoiceProgressToken,
        text: String,
        terminal: bool,
    ) {
        let key = Some(chat);
        self.enqueue_logged(
            bot,
            key,
            OutboxAction::VoiceProgress {
                chat,
                thread: None,
                token,
                text,
                start: false,
                terminal,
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
    fn cancelled_picker_post_still_registers_cache_and_expiry() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let (started_tx, started_rx) = mpsc::bounded(1);
            let (release_tx, release_rx) = mpsc::bounded(1);
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("picker send");
                let first = read_json_request(&mut stream).await;
                let _ = started_tx.try_send(());
                let _ = release_rx.recv().await;
                write_json_response(
                    &mut stream,
                    r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                )
                .await
                .expect("picker response");
                let (mut stream, _) = listener.accept().await.expect("picker delete");
                let second = read_json_request(&mut stream).await;
                write_json_response(&mut stream, r#"{"ok":true,"result":true}"#)
                    .await
                    .expect("delete response");
                (first, second)
            });

            let bot = client(address);
            let outbox = Outbox::default();
            let cache = PickerCache::with_ttl(Duration::from_millis(100));
            let markup = crate::bot::keyboard::default_question_keyboard()
                .expect("inline keyboard markup");
            let post = PickerPost {
                chat: 10,
                thread: Some(20),
                text: "pick".to_string(),
                markup,
                picker: ModelPicker::new(Vec::new(), String::new(), 0, Some(20)),
                cache: cache.clone(),
            };
            let task_outbox = outbox.clone();
            let task_bot = bot.clone();
            let task = smol::spawn(Compat::new(async move {
                task_outbox.post_picker_await(&task_bot, post).await
            }));
            let started = smol::future::or(
                async { started_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            assert!(started, "picker send did not start");
            task.cancel().await;
            let _ = release_tx.try_send(());

            let requests = smol::future::or(
                async { Some(server.await) },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    None
                },
            )
            .await
            .expect("cancelled picker post did not register cache and expiry");
            let (first, second) = requests;
            assert_eq!(first["text"], "pick");
            assert!(first["reply_markup"].is_object(), "picker had no keyboard");
            assert_eq!(
                second["message_id"], 99,
                "expired picker message was not deleted"
            );
            assert!(cache.get(10, 99).await.is_none());
        }));
    }

    #[test]
    fn picker_clear_runs_after_a_queued_picker_post() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let (started_tx, started_rx) = mpsc::bounded(1);
            let (release_tx, release_rx) = mpsc::bounded(1);
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("picker send");
                let first = read_json_request(&mut stream).await;
                let _ = started_tx.try_send(());
                let _ = release_rx.recv().await;
                write_json_response(
                    &mut stream,
                    r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                )
                .await
                .expect("picker response");
                let (mut stream, _) = listener.accept().await.expect("picker delete");
                let second = read_json_request(&mut stream).await;
                write_json_response(&mut stream, r#"{"ok":true,"result":true}"#)
                    .await
                    .expect("delete response");
                (first, second)
            });

            let bot = client(address);
            let outbox = Outbox::default();
            let cache = PickerCache::with_ttl(Duration::from_millis(100));
            let markup = crate::bot::keyboard::default_question_keyboard()
                .expect("inline keyboard markup");
            let post = PickerPost {
                chat: 10,
                thread: Some(20),
                text: "pick".to_string(),
                markup,
                picker: ModelPicker::new(Vec::new(), String::new(), 0, Some(20)),
                cache: cache.clone(),
            };
            let post_outbox = outbox.clone();
            let post_bot = bot.clone();
            let post_task = smol::spawn(Compat::new(async move {
                post_outbox.post_picker_await(&post_bot, post).await
            }));
            let started = smol::future::or(
                async { started_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            assert!(started, "picker send did not start");

            let clear_outbox = outbox.clone();
            let clear_bot = bot.clone();
            let clear_cache = cache.clone();
            let clear_task = smol::spawn(Compat::new(async move {
                clear_outbox
                    .clear_picker_await(&clear_bot, 10, Some(20), clear_cache)
                    .await
            }));
            smol::Timer::after(Duration::from_millis(50)).await;
            let _ = release_tx.try_send(());

            post_task.await.expect("picker post");
            clear_task.await.expect("picker clear");
            let (first, second) = smol::future::or(
                async { Some(server.await) },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    None
                },
            )
            .await
            .expect("server did not finish");
            assert_eq!(first["text"], "pick");
            assert_eq!(
                second["message_id"], 99,
                "clearing the picker did not delete the old picker message"
            );
            assert!(
                cache.get(10, 99).await.is_none(),
                "queued picker remained active after clear"
            );
            assert!(
                cache.remove_active(10, Some(20)).await.is_none(),
                "picker clear left an active entry"
            );
        }));
    }

    #[test]
    fn callback_ack_is_not_blocked_by_a_stalled_file_lookup() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let (started_tx, started_rx) = mpsc::bounded(1);
            let (callback_seen_tx, callback_seen_rx) = mpsc::bounded(1);
            let (release_tx, release_rx) = mpsc::bounded(1);
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("getFile request");
                let first = read_json_request(&mut stream).await;
                let _ = started_tx.try_send(());
                let responder = smol::spawn(async move {
                    let _ = release_rx.recv().await;
                    write_json_response(
                        &mut stream,
                        r#"{"ok":true,"result":{"file_id":"file1","file_unique_id":"u","file_size":1,"file_path":"voice.ogg"}}"#,
                    )
                    .await
                    .expect("getFile response");
                });
                let (mut stream, _) = listener
                    .accept()
                    .await
                    .expect("answerCallbackQuery request");
                let second = read_json_request(&mut stream).await;
                let _ = callback_seen_tx.try_send(());
                write_json_response(&mut stream, r#"{"ok":true,"result":true}"#)
                    .await
                    .expect("callback response");
                (first, second, responder)
            });

            let bot = client(address);
            let outbox = Outbox::default();
            let file_outbox = outbox.clone();
            let file_bot = bot.clone();
            let file_task = smol::spawn(Compat::new(async move {
                file_outbox.get_file_path(&file_bot, "file1").await
            }));
            let started = smol::future::or(
                async { started_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            assert!(started, "file lookup did not start");

            outbox.answer_callback(&bot, "q1", Some("ok"));
            let callback_seen = smol::future::or(
                async { callback_seen_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            let _ = release_tx.try_send(());
            let (first, second, responder) = server.await;
            responder.await;
            assert!(
                callback_seen,
                "callback acknowledgement waited behind the file lookup"
            );
            assert_eq!(first["file_id"], "file1");
            assert_eq!(second["callback_query_id"], "q1");
            let path = file_task.await.expect("file lookup result");
            assert_eq!(path.as_deref(), Some("voice.ogg"));
        }));
    }

    #[test]
    fn cosmetic_action_deadline_bounds_a_stuck_request() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let (started_tx, started_rx) = mpsc::bounded(1);
            let (release_tx, release_rx) = mpsc::bounded::<()>(1);
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("delete request");
                let _ = read_json_request(&mut stream).await;
                let _ = started_tx.try_send(());
                let _ = release_rx.recv().await;
            });

            let bot = client(address);
            let outbox = Outbox::default();
            let (done_tx, done_rx) = mpsc::bounded(1);
            let task_outbox = outbox.clone();
            let task_bot = bot.clone();
            let task = smol::spawn(Compat::new(async move {
                let mut lane = LaneState::default();
                let started = Instant::now();
                execute_with_deadline(
                    task_bot,
                    OutboxAction::Delete {
                        chat: 10,
                        message_id: 5,
                        reply: None,
                    },
                    &mut lane,
                    &task_outbox,
                    Duration::from_millis(150),
                )
                .await;
                let _ = done_tx.try_send(started.elapsed());
            }));

            let started = smol::future::or(
                async { started_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            assert!(started, "cosmetic delete request did not start");
            let elapsed = smol::future::or(
                async { done_rx.recv().await.ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    None
                },
            )
            .await
            .expect("cosmetic deadline did not finish");
            assert!(
                elapsed < Duration::from_secs(2),
                "cosmetic action was not bounded by its deadline: {elapsed:?}"
            );
            server.cancel().await;
            task.await;
            drop(release_tx);
        }));
    }

    #[test]
    fn voice_progress_tracks_each_request_token() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let server = smol::spawn(async move {
                let mut requests = Vec::new();
                for _ in 0..5 {
                    let (mut stream, _) = listener.accept().await.expect("voice request");
                    let request = read_json_request(&mut stream).await;
                    let text = request["text"].as_str().unwrap_or_default();
                    let response = if text == "fail C" {
                        r#"{"ok":false,"description":"Bad Request","error_code":400}"#.to_string()
                    } else {
                        let message_id = if let Some(message_id) = request.get("message_id") {
                            message_id.as_i64().expect("message id")
                        } else if text.contains(" A") {
                            101
                        } else if text.contains(" B") {
                            102
                        } else {
                            103
                        };
                        format!(
                            r#"{{"ok":true,"result":{{"message_id":{message_id},"date":0,"chat":{{"id":10,"type":"supergroup","title":"T"}}}}}}"#
                        )
                    };
                    write_json_response(&mut stream, &response)
                        .await
                        .expect("write voice response");
                    requests.push(request);
                }
                requests
            });

            let bot = client(address);
            let outbox = Outbox::default();
            let a = outbox.voice_progress_start(&bot, 10, Some(20), "start A");
            let b = outbox.voice_progress_start(&bot, 10, Some(21), "start B");
            outbox.voice_progress_edit(&bot, 10, b, "edit B");
            let c = outbox.voice_progress_start(&bot, 10, Some(22), "fail C");
            outbox.voice_progress_edit(&bot, 10, c, "ignored C");
            outbox.voice_progress_edit(&bot, 10, a, "edit A");

            let requests = smol::future::or(
                async { Some(server.await) },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    None
                },
            )
            .await
            .expect("voice progress requests did not finish");
            let edit_b = requests
                .iter()
                .find(|request| request["text"] == "edit B")
                .expect("edit B request");
            assert_eq!(edit_b["message_id"], 102);
            let edit_a = requests
                .iter()
                .find(|request| request["text"] == "edit A")
                .expect("edit A request");
            assert_eq!(
                edit_a["message_id"], 101,
                "failed start clobbered another request's progress message"
            );
            assert!(
                requests.iter().all(|request| request["text"] != "ignored C"),
                "edit after a failed start posted a request"
            );
        }));
    }

    #[test]
    fn voice_progress_finish_releases_mapping() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let server = smol::spawn(async move {
                let mut requests = Vec::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await.expect("voice request");
                    let request = read_json_request(&mut stream).await;
                    let message_id = request
                        .get("message_id")
                        .and_then(|id| id.as_i64())
                        .unwrap_or(101);
                    let response = format!(
                        r#"{{"ok":true,"result":{{"message_id":{message_id},"date":0,"chat":{{"id":10,"type":"supergroup","title":"T"}}}}}}"#
                    );
                    write_json_response(&mut stream, &response)
                        .await
                        .expect("write voice response");
                    requests.push(request);
                }
                let late = smol::future::or(
                    async {
                        let (mut stream, _) =
                            listener.accept().await.expect("late voice request");
                        Some(read_json_request(&mut stream).await)
                    },
                    async {
                        smol::Timer::after(Duration::from_millis(200)).await;
                        None
                    },
                )
                .await;
                (requests, late)
            });

            let bot = client(address);
            let outbox = Outbox::default();
            let token = outbox.voice_progress_start(&bot, 10, Some(20), "start");
            outbox.voice_progress_finish(&bot, 10, token, "done");
            outbox.voice_progress_edit(&bot, 10, token, "late edit");

            let (requests, late) = smol::future::or(
                async { Some(server.await) },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    None
                },
            )
            .await
            .expect("voice progress requests did not finish");
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0]["text"], "start");
            assert_eq!(requests[1]["text"], "done");
            assert_eq!(requests[1]["message_id"], 101);
            assert!(late.is_none(), "edit after finish sent a request: {late:?}");
        }));
    }

    #[test]
    fn functional_drain_waits_for_pending_work_and_is_bounded() {
        smol::block_on(Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let (started_tx, started_rx) = mpsc::bounded(1);
            let (release_tx, release_rx) = mpsc::bounded(1);
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("pending send");
                let request = read_json_request(&mut stream).await;
                let _ = started_tx.try_send(());
                let _ = release_rx.recv().await;
                write_json_response(
                    &mut stream,
                    r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                )
                .await
                .expect("send response");
                request
            });

            let bot = client(address);
            let outbox = Outbox::default();
            outbox.send_in(&bot, 10, None, "pending");
            let started = smol::future::or(
                async { started_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            assert!(started, "pending send did not start");

            let timeout_started = Instant::now();
            outbox
                .drain_functional(&bot, Duration::from_millis(80))
                .await;
            assert!(
                timeout_started.elapsed() < Duration::from_secs(2),
                "bounded drain did not respect its timeout"
            );

            let drain_outbox = outbox.clone();
            let drain_bot = bot.clone();
            let (done_tx, done_rx) = mpsc::bounded(1);
            let drain_task = smol::spawn(Compat::new(async move {
                drain_outbox
                    .drain_functional(&drain_bot, Duration::from_secs(10))
                    .await;
                let _ = done_tx.try_send(());
            }));
            let early = smol::future::or(
                async { done_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_millis(100)).await;
                    false
                },
            )
            .await;
            assert!(!early, "drain returned while the functional send was pending");
            let _ = release_tx.try_send(());
            let done = smol::future::or(
                async { done_rx.recv().await.is_ok() },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    false
                },
            )
            .await;
            assert!(done, "drain did not finish after the functional send completed");
            drain_task.await;
            let request = server.await;
            assert_eq!(request["text"], "pending");
        }));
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
                    smol::Timer::after(Duration::from_secs(5)).await;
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
