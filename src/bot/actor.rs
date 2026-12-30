use stacked_errors::StackableErr;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use log::{info, warn};
use smol::channel as mpsc;
use tgbot::api::Client;
use tgbot::types::{CallbackQuery, Message};

use super::commands::Command;
use super::handler::HandlerState;
use super::router::{ActorContext, ActorUpdate, ConversationKey};
use super::outbox::StatusRequest;
use super::{commands, handler, state, tg, topic, transport};
use crate::error::{Result, pi_session};
use crate::pi::session::{PiSession, PromptGate, SessionContext};

pub(crate) mod recovery;
mod steering;

#[derive(Debug)]
pub enum BotUpdate {
    Command {
        message: Message,
        command: Command,
    },
    Text(Message),
    Voice(Message),
    Photo(Message),
    Other(Message),
    Callback(CallbackQuery),
    TopicName(Message),
    /// Initialize a freshly created forum topic with a new session.
    InitializeSession,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkKind {
    Prompt,
    Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunningAction {
    Steer,
    Queue,
    Abort,
    BusyClear,
    BusyRetry,
}

enum AbortSession {
    Active(Arc<dyn PiSession>),
    Idle(Option<Arc<dyn PiSession>>),
    Unknown(Arc<dyn PiSession>),
}

type WorkFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

struct RunningWork {
    future: WorkFuture,
    kind: WorkKind,
    seq: u64,
    prompt_gate: Arc<PromptGate>,
}

struct Actor {
    ctx: ActorContext<BotUpdate>,
    bot: Client,
    state: HandlerState,
}

enum ActorEvent {
    Stop,
    Finished,
    Update(Box<ActorUpdate<BotUpdate>>),
    Closed,
}

pub async fn run(
    ctx: ActorContext<BotUpdate>,
    rx: mpsc::Receiver<ActorUpdate<BotUpdate>>,
    bot: Client,
    state: HandlerState,
) {
    let cleanup_ctx = ctx.clone();
    let key = ctx.key().clone();
    // A panic aborts the process (`panic = "abort"`), so there is no unwinding path: the
    // Pi child dies with its parent-death signal instead of being disposed here.
    let latest_seq = Actor {
        ctx,
        bot,
        state: state.clone(),
    }
    .event_loop(rx)
    .await;

    // The owner releases its session before Exited or a replacement can take it.
    match state.sessions.remove(&session_context(&key)).await {
        Ok(()) => cleanup_ctx.exited(latest_seq).await,
        Err(error) => {
            cleanup_ctx
                .failed(latest_seq, format!("Session cleanup failed: {error}"))
                .await;
        }
    }
}

pub(crate) fn session_context(key: &ConversationKey) -> SessionContext {
    match key {
        ConversationKey::Telegram {
            chat_id,
            message_thread_id,
        } => SessionContext {
            chat_id: *chat_id,
            message_thread_id: *message_thread_id,
        },
    }
}

pub(crate) fn chat_key(key: &ConversationKey) -> state::ChatKey {
    match key {
        ConversationKey::Telegram {
            chat_id,
            message_thread_id,
        } => state::chat_key(*chat_id, *message_thread_id),
    }
}

fn work_kind(update: &BotUpdate) -> WorkKind {
    match update {
        BotUpdate::Text(_) | BotUpdate::Voice(_) | BotUpdate::Photo(_) => WorkKind::Prompt,
        BotUpdate::Command { command, .. } if *command == Command::Retry => WorkKind::Prompt,
        _ => WorkKind::Command,
    }
}

fn is_abort(update: &BotUpdate) -> bool {
    matches!(
        update,
        BotUpdate::Command {
            command: Command::Abort,
            ..
        }
    )
}

fn running_action(
    update: &BotUpdate,
    work: WorkKind,
    queue_empty: bool,
    search_waiting: bool,
    session_ready: bool,
) -> RunningAction {
    if work == WorkKind::Command {
        return RunningAction::Queue;
    }
    match update {
        BotUpdate::Command { command, .. } => match command {
            Command::Abort => RunningAction::Abort,
            Command::New => RunningAction::Queue,
            Command::Clear => RunningAction::BusyClear,
            Command::Retry => RunningAction::BusyRetry,
            _ => RunningAction::Queue,
        },
        BotUpdate::Text(_) | BotUpdate::Voice(_) | BotUpdate::Photo(_)
            if queue_empty && !search_waiting && session_ready =>
        {
            RunningAction::Steer
        }
        _ => RunningAction::Queue,
    }
}

impl Actor {
    async fn event_loop(self, rx: mpsc::Receiver<ActorUpdate<BotUpdate>>) -> u64 {
        let mut latest_seq = 0;
        let mut pending: VecDeque<ActorUpdate<BotUpdate>> = VecDeque::new();
        let mut running = None;
        loop {
            if running.is_none() {
                if let Some(update) = pending.pop_front() {
                    info!(
                        "starting queued update: key={:?} seq={}",
                        self.ctx.key(),
                        update.seq
                    );
                    running = Some(self.work(update));
                    continue;
                }
                self.ctx.sleeping(latest_seq).await;
                match self.idle_event(&rx).await {
                    ActorEvent::Stop | ActorEvent::Closed => break,
                    ActorEvent::Update(update) => {
                        latest_seq = update.seq;
                        self.ctx.running(latest_seq).await;
                        running = Some(self.work(*update));
                    }
                    ActorEvent::Finished => unreachable!("idle actor has no work"),
                }
                continue;
            }

            self.drive_pending(&mut pending, &mut running).await;
            if running.is_none() {
                continue;
            }
            match self.running_event(&rx, &mut running).await {
                ActorEvent::Stop | ActorEvent::Closed => break,
                ActorEvent::Finished => {
                    running = None;
                }
                ActorEvent::Update(update) => {
                    latest_seq = update.seq;
                    self.ctx.running(latest_seq).await;
                    self.handle_running(*update, &mut pending, &mut running)
                        .await;
                }
            }
        }
        let dropped = dropped_reason(
            self.ctx.key(),
            self.ctx.generation(),
            running.as_ref().map(|work| work.seq),
            &pending,
        );
        drop(running);
        let key = chat_key(self.ctx.key());
        handler::clear_tracked_reaction(
            &self.state.outbox,
            &self.bot,
            &self.state.chat_state,
            &key,
        )
        .await;
        self.report_dropped(dropped).await;
        latest_seq
    }

    async fn idle_event(&self, rx: &mpsc::Receiver<ActorUpdate<BotUpdate>>) -> ActorEvent {
        smol::future::or(
            async {
                self.ctx.stopped().await;
                ActorEvent::Stop
            },
            async {
                match rx.recv().await {
                    Ok(update) => ActorEvent::Update(Box::new(update)),
                    Err(_) => ActorEvent::Closed,
                }
            },
        )
        .await
    }

    async fn running_event(
        &self,
        rx: &mpsc::Receiver<ActorUpdate<BotUpdate>>,
        running: &mut Option<RunningWork>,
    ) -> ActorEvent {
        let work = running.as_mut().expect("running actor work");
        smol::future::or(
            async {
                self.ctx.stopped().await;
                ActorEvent::Stop
            },
            smol::future::or(
                async {
                    (&mut work.future).await;
                    ActorEvent::Finished
                },
                async {
                    match rx.recv().await {
                        Ok(update) => ActorEvent::Update(Box::new(update)),
                        Err(_) => ActorEvent::Closed,
                    }
                },
            ),
        )
        .await
    }

    fn work(&self, update: ActorUpdate<BotUpdate>) -> RunningWork {
        let kind = work_kind(&update.payload);
        let seq = update.seq;
        let key = self.ctx.key().clone();
        let generation = self.ctx.generation();
        let bot = self.bot.clone();
        let state = self.state.clone();
        let context = self.ctx.clone();
        let session_ctx = session_context(self.ctx.key());
        let prompt_gate = Arc::new(PromptGate::new());
        let dispatch_gate = prompt_gate.clone();
        let future = async move {
            let result = dispatch_work(&bot, &state, &key, update.payload, dispatch_gate).await;
            let chat_key = chat_key(&key);
            handler::clear_tracked_reaction(
                &state.outbox,
                &bot,
                &state.chat_state,
                &chat_key,
            )
            .await;
            if context.is_stopped() {
                return;
            }
            let mut rpc_error = match result {
                Ok(()) => None,
                Err(error) => {
                    warn!("actor update failed: key={key:?} generation={generation} error={error}");
                    if crate::error::is_pi_process(&error) {
                        Some(error)
                    } else {
                        None
                    }
                }
            };
            if rpc_error.is_none()
                && let Some(session) = state.sessions.get(&session_ctx).await
            {
                match session.is_running().await {
                    Ok(_) => {}
                    Err(error) => {
                        warn!(
                            "actor RPC state failed: key={key:?} generation={generation} error={error}"
                        );
                        rpc_error = Some(error);
                    }
                }
            }
            let Some(error) = rpc_error else {
                return;
            };

            let ConversationKey::Telegram {
                chat_id,
                message_thread_id,
            } = &key;
            let report = error.add_err(
                "Pi RPC failed; attempting restart; current update and RPC-queued steering will not be replayed",
            );
            if let Err(report_error) = handler::report_error(
                &state.outbox,
                &bot,
                *chat_id,
                transport::thread_field(*chat_id, *message_thread_id, state.private_topics_enabled),
                &report,
            )
            .await
            {
                context
                    .failed(
                        seq,
                        format!(
                            "RPC error report failed: {report_error}; original error: {report}"
                        ),
                    )
                    .await;
                return;
            }

            match recovery::restart(&state, &session_ctx).await {
                Ok(()) => {
                    info!(
                        "RPC restarted: key={key:?} generation={generation}; current update and RPC-queued steering were not replayed"
                    );
                }
                Err(failure) => {
                    context
                        .failed(seq, format!("{failure}; original error: {report}"))
                        .await;
                }
            }
        };
        RunningWork {
            future: Box::pin(future),
            kind,
            seq,
            prompt_gate,
        }
    }

    async fn drive_pending(
        &self,
        pending: &mut VecDeque<ActorUpdate<BotUpdate>>,
        running: &mut Option<RunningWork>,
    ) {
        if running
            .as_ref()
            .is_none_or(|work| work.kind != WorkKind::Prompt)
            || pending.is_empty()
        {
            return;
        }
        let session = if is_abort(&pending.front().expect("pending update").payload) {
            None
        } else {
            self.running_session().await
        };
        let search_waiting = self
            .search_waiting(&pending.front().expect("pending update").payload)
            .await;
        let action = running_action(
            &pending.front().expect("pending update").payload,
            WorkKind::Prompt,
            true,
            search_waiting,
            session.is_some(),
        );
        if action == RunningAction::Queue {
            return;
        }
        let update = pending.pop_front().expect("pending update");
        self.perform_action(
            action,
            update,
            session,
            pending,
            running.as_mut().expect("pending driver has running work"),
        )
        .await;
    }

    async fn handle_running(
        &self,
        update: ActorUpdate<BotUpdate>,
        pending: &mut VecDeque<ActorUpdate<BotUpdate>>,
        running: &mut Option<RunningWork>,
    ) {
        let work = running
            .as_ref()
            .map(|running| running.kind)
            .unwrap_or(WorkKind::Command);
        let session = if work == WorkKind::Prompt && !is_abort(&update.payload) {
            self.running_session().await
        } else {
            None
        };
        let search_waiting = self.search_waiting(&update.payload).await;
        let action = running_action(
            &update.payload,
            work,
            pending.is_empty(),
            search_waiting,
            session.is_some(),
        );
        self.perform_action(
            action,
            update,
            session,
            pending,
            running.as_mut().expect("running update has running work"),
        )
        .await;
    }

    async fn perform_action(
        &self,
        action: RunningAction,
        update: ActorUpdate<BotUpdate>,
        session: Option<Arc<dyn PiSession>>,
        pending: &mut VecDeque<ActorUpdate<BotUpdate>>,
        running: &mut RunningWork,
    ) {
        match action {
            RunningAction::Queue => {
                // This waits for the whole running update, not just the current Pi request:
                // log it, because that gap is what chat latency is made of.
                info!(
                    "queued update behind running work: key={:?} seq={}",
                    self.ctx.key(),
                    update.seq
                );
                pending.push_back(update)
            }
            RunningAction::Steer => {
                let Some(session) = session else {
                    pending.push_front(update);
                    return;
                };
                info!(
                    "steering update into the running prompt: key={:?} seq={}",
                    self.ctx.key(),
                    update.seq
                );
                if let Err(error) =
                    steering::steer(&self.bot, &self.state, &update.payload, session).await
                {
                    warn!("actor steering failed: error={error}");
                    if !self.ctx.is_stopped()
                        && let Some(message) = update_message(&update.payload)
                    {
                        self.state.outbox.send_error(
                            &self.bot,
                            tg::chat_id(message),
                            self.state.thread_id(message),
                            format!("❌ {error}"),
                        );
                    }
                }
            }
            RunningAction::Abort => {
                if let BotUpdate::Command { message, .. } = update.payload {
                    let prompt_gate = running.prompt_gate.clone();
                    self.abort(&message, &prompt_gate).await;
                }
            }
            RunningAction::BusyClear | RunningAction::BusyRetry => {
                if let BotUpdate::Command { message, command } = update.payload {
                    self.busy(&message, command).await;
                }
            }
        }
    }

    async fn report_dropped(&self, reason: Option<String>) {
        let Some(reason) = reason else {
            return;
        };
        let report = crate::error::fail(reason);
        let ConversationKey::Telegram {
            chat_id,
            message_thread_id,
        } = self.ctx.key();
        if let Err(error) = handler::report_error(
            &self.state.outbox,
            &self.bot,
            *chat_id,
            transport::thread_field(*chat_id, *message_thread_id, self.state.private_topics_enabled),
            &report,
        )
        .await
        {
            warn!("failed to report dropped update: error={error}");
        }
    }

    async fn session(&self) -> Option<Arc<dyn PiSession>> {
        let ctx = session_context(self.ctx.key());
        self.state.sessions.get(&ctx).await
    }

    /// Session a text update can steer into, when Pi still reports an active run.
    ///
    /// An unreadable state is treated as idle on purpose. Pi holds steering that no run
    /// drains until the next run starts, so guessing "active" could leave the text waiting
    /// for a run the actor never starts; queueing it here instead lets the actor deliver it
    /// as its own prompt when this work finishes.
    async fn running_session(&self) -> Option<Arc<dyn PiSession>> {
        let session = self.session().await?;
        match session.is_running().await {
            Ok(true) => Some(session),
            Ok(false) | Err(_) => None,
        }
    }

    async fn abort_session(&self) -> AbortSession {
        let Some(session) = self.session().await else {
            return AbortSession::Idle(None);
        };
        match session.is_running().await {
            Ok(true) => AbortSession::Active(session),
            Ok(false) => AbortSession::Idle(Some(session)),
            Err(error) => {
                warn!(
                    "actor RPC state failed before abort: key={:?} generation={} error={error}",
                    self.ctx.key(),
                    self.ctx.generation()
                );
                AbortSession::Unknown(session)
            }
        }
    }

    async fn search_waiting(&self, update: &BotUpdate) -> bool {
        if update_message(update).is_none() {
            return false;
        }
        let key = chat_key(self.ctx.key());
        self.state.chat_state.has_search_reply(&key).await
    }

    async fn abort(&self, message: &Message, prompt_gate: &PromptGate) {
        let submitted = prompt_gate.cancel();
        let key = chat_key(self.ctx.key());
        commands::model::cancel_search_prompt(&self.bot, &self.state, &key).await;
        let session = self.abort_session().await;
        let result = match &session {
            AbortSession::Active(session) | AbortSession::Unknown(session) => session.abort().await,
            AbortSession::Idle(Some(session)) if submitted => session.abort().await,
            AbortSession::Idle(_) => Ok(()),
        };
        // The submission lock orders prompt enqueue before abort requests.
        // Owner cleanup remains serialized after this inline abort path.
        let confirmed = result.is_ok();
        if confirmed {
            match &session {
                AbortSession::Active(session) | AbortSession::Unknown(session) => {
                    handler::mark_aborted_turn(session).await;
                }
                AbortSession::Idle(Some(session)) if submitted => {
                    handler::mark_aborted_turn(session).await;
                }
                AbortSession::Idle(_) => {}
            }
        }
        if self.ctx.is_stopped() {
            return;
        }
        match result {
            Ok(()) => {
                self.state.outbox.send_in(
                    &self.bot,
                    tg::chat_id(message),
                    self.state.thread_id(message),
                    "🛑 Aborted.",
                );
            }
            Err(error) => {
                self.state.outbox.send_error(
                    &self.bot,
                    tg::chat_id(message),
                    self.state.thread_id(message),
                    format!("❌ Abort failed: {error}"),
                );
            }
        }
    }

    async fn busy(&self, message: &Message, command: Command) {
        let key = chat_key(self.ctx.key());
        commands::model::cancel_search_prompt(&self.bot, &self.state, &key).await;
        if self.ctx.is_stopped() {
            return;
        }
        let name = match command {
            Command::Clear => "/clear",
            Command::New => "/new",
            Command::Retry => "/retry",
            _ => return,
        };
        self.state.outbox.send_in(
            &self.bot,
            tg::chat_id(message),
            self.state.thread_id(message),
            format!("⏳ Agent is busy. {name} is available when the run finishes."),
        );
    }
}

fn dropped_reason(
    key: &ConversationKey,
    generation: u64,
    running_seq: Option<u64>,
    pending: &VecDeque<ActorUpdate<BotUpdate>>,
) -> Option<String> {
    if running_seq.is_none() && pending.is_empty() {
        return None;
    }
    let pending_range = match (pending.front(), pending.back()) {
        (Some(first), Some(last)) => format!("{}..{}", first.seq, last.seq),
        _ => "none".to_string(),
    };
    Some(format!(
        "Actor stopped with unfinished updates; key={key:?} generation={generation} running_seq={running_seq:?} pending_range={pending_range} pending_count={}",
        pending.len()
    ))
}

fn update_message(update: &BotUpdate) -> Option<&Message> {
    match update {
        BotUpdate::Command { message, .. }
        | BotUpdate::Text(message)
        | BotUpdate::Voice(message)
        | BotUpdate::Photo(message)
        | BotUpdate::Other(message)
        | BotUpdate::TopicName(message) => Some(message),
        BotUpdate::Callback(_) | BotUpdate::InitializeSession => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionStartup {
    Skip,
    Restore,
    FreshIfUnbound,
}

fn session_startup(update: &BotUpdate) -> SessionStartup {
    match update {
        BotUpdate::InitializeSession => SessionStartup::FreshIfUnbound,
        BotUpdate::TopicName(message) if tg::topic_name(message).is_some() => {
            SessionStartup::FreshIfUnbound
        }
        BotUpdate::TopicName(_) | BotUpdate::Other(_) => SessionStartup::Skip,
        BotUpdate::Command { command, .. } => match command {
            Command::Start
            | Command::Help
            | Command::New
            | Command::Clear
            | Command::Abort
            | Command::Sessions => SessionStartup::Skip,
            _ => SessionStartup::Restore,
        },
        BotUpdate::Text(message) if tg::text(message).is_some() => SessionStartup::Restore,
        BotUpdate::Voice(message) if tg::voice_file_id(message).is_some() => {
            SessionStartup::Restore
        }
        BotUpdate::Photo(message) if tg::image_file_id(message).is_some() => {
            SessionStartup::Restore
        }
        BotUpdate::Text(_) | BotUpdate::Voice(_) | BotUpdate::Photo(_) => SessionStartup::Skip,
        // Picker validation, expiry answers, and model listing need no RPC session, and
        // a failing restore must not block them. Selection creates the session it needs.
        BotUpdate::Callback(_) => SessionStartup::Skip,
    }
}

async fn ensure_session(
    bot: &Client,
    state: &HandlerState,
    key: &ConversationKey,
    update: &BotUpdate,
) -> Result<()> {
    let policy = session_startup(update);
    if policy == SessionStartup::Skip {
        return Ok(());
    }
    let ctx = session_context(key);
    if state.sessions.get(&ctx).await.is_some() {
        return Ok(());
    }

    let result = match policy {
        SessionStartup::Skip => Ok(()),
        SessionStartup::Restore => state.sessions.get_or_create(&ctx).await.map(drop),
        SessionStartup::FreshIfUnbound => match state.store.get(&ctx.to_string()).await {
            Ok(stored) => {
                let stored_path = stored.and_then(|chat| chat.session_path);
                if stored_path.is_some() {
                    state.sessions.get_or_create(&ctx).await.map(drop)
                } else {
                    state.sessions.create_new(&ctx).await.map(drop)
                }
            }
            Err(error) => Err(error),
        },
    };
    if let Err(error) = result {
        state.outbox.send_error(
            bot,
            key.chat_id(),
            transport::thread_field(key.chat_id(), key.thread_id(), state.private_topics_enabled),
            format!("❌ Session error: {error}"),
        );
        return Err(error);
    }
    Ok(())
}

async fn dispatch_work(
    bot: &Client,
    state: &HandlerState,
    key: &ConversationKey,
    update: BotUpdate,
    prompt_gate: Arc<PromptGate>,
) -> Result<()> {
    // A pending filter reply is consumed before any session work: answering it needs no
    // RPC session, and a failed restore must not leave the wait behind to swallow the
    // next ordinary prompt.
    let filter_message = match &update {
        BotUpdate::Command { message, .. }
        | BotUpdate::Text(message)
        | BotUpdate::Voice(message)
        | BotUpdate::Photo(message)
        | BotUpdate::Other(message) => Some(message),
        BotUpdate::Callback(_) | BotUpdate::TopicName(_) | BotUpdate::InitializeSession => None,
    };
    if let Some(message) = filter_message
        && commands::model::consume_filter_reply(bot, message, state).await
    {
        return Ok(());
    }
    ensure_session(bot, state, key, &update).await?;
    match update {
        BotUpdate::Command { message, command } => {
            commands::dispatch(bot, &message, command, state, prompt_gate).await
        }
        BotUpdate::Text(message) => handler::text_handler(bot, &message, state, prompt_gate).await,
        BotUpdate::Voice(message) => {
            handler::voice_handler(bot, &message, state, prompt_gate).await
        }
        BotUpdate::Photo(message) => {
            handler::photo_handler(bot, &message, state, prompt_gate).await
        }
        BotUpdate::Other(_) => Ok(()),
        BotUpdate::Callback(query) => {
            commands::model::handle_model_callback(bot, &query, state).await
        }
        BotUpdate::TopicName(message) => {
            if let Some(name) = tg::topic_name(&message) {
                let key = state::chat_key(tg::chat_id(&message), state.thread_id(&message));
                topic::remember(&state.store, &key, name).await;
            }
            Ok(())
        }
        BotUpdate::InitializeSession => initialize_session(bot, state, key).await,
    }
}

async fn initialize_session(
    bot: &Client,
    state: &HandlerState,
    key: &ConversationKey,
) -> Result<()> {
    let ctx = session_context(key);
    let session = state
        .sessions
        .get(&ctx)
        .await
        .ok_or_else(|| pi_session("Session initialization produced no session"))
        .stack()?;
    let info = session.info();
    state.outbox.send_in_html(
        bot,
        key.chat_id(),
        transport::thread_field(key.chat_id(), key.thread_id(), state.private_topics_enabled),
        format!(
            "✅ New session created.\nWorkspace: <code>{}</code>",
            info.workspace.display()
        ),
    );
    // A fresh topic gets its pinned status line straight away instead of after the first prompt.
    state.outbox.ensure_status(
        bot,
        StatusRequest::new(
            &state.config,
            &state.store,
            &chat_key(key),
            key.chat_id(),
            transport::thread_field(key.chat_id(), key.thread_id(), state.private_topics_enabled),
            &info.session_path,
        ),
        // No prompt follows, so the fresh session starts idle.
        false,
    );
    Ok(())
}

#[cfg(test)]
mod abort_tests;
#[cfg(test)]
pub(crate) mod tests;
