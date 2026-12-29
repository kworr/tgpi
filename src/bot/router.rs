use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_compat::Compat;
use log::{info, warn};
use smol::channel as mpsc;

use crate::conversation::{GENERAL_THREAD_ID, ThreadId};
use crate::error::{Result, fail};

mod context;
mod outbound;
mod recovery;

use outbound::OutboundWorker;
pub use outbound::OutgoingAction;

pub const DEFAULT_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
const TASK_GRACE: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum ConversationKey {
    Telegram {
        chat_id: i64,
        message_thread_id: ThreadId,
    },
}

impl ConversationKey {
    pub fn chat_id(&self) -> i64 {
        match self {
            Self::Telegram { chat_id, .. } => *chat_id,
        }
    }

    pub fn thread_id(&self) -> ThreadId {
        match self {
            Self::Telegram {
                message_thread_id, ..
            } => *message_thread_id,
        }
    }

    /// General exists only in forum supergroups; private chats have no
    /// central topic, even when a topic id happens to be 1.
    pub fn is_general(&self) -> bool {
        self.chat_id() < 0 && self.thread_id() == GENERAL_THREAD_ID
    }
}

#[derive(Debug)]
pub struct ActorUpdate<P> {
    pub seq: u64,
    pub payload: P,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActorStatus {
    Running {
        key: ConversationKey,
        generation: u64,
        seq: u64,
    },
    Sleeping {
        key: ConversationKey,
        generation: u64,
        seq: u64,
    },
    Exited {
        key: ConversationKey,
        generation: u64,
        seq: u64,
    },
    Failed {
        key: ConversationKey,
        generation: u64,
        seq: u64,
        error: String,
    },
}

impl ActorStatus {
    fn key(&self) -> &ConversationKey {
        match self {
            Self::Running { key, .. }
            | Self::Sleeping { key, .. }
            | Self::Exited { key, .. }
            | Self::Failed { key, .. } => key,
        }
    }

    fn generation(&self) -> u64 {
        match self {
            Self::Running { generation, .. }
            | Self::Sleeping { generation, .. }
            | Self::Exited { generation, .. }
            | Self::Failed { generation, .. } => *generation,
        }
    }

    fn seq(&self) -> u64 {
        match self {
            Self::Running { seq, .. }
            | Self::Sleeping { seq, .. }
            | Self::Exited { seq, .. }
            | Self::Failed { seq, .. } => *seq,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorLifecycle {
    Running,
    Sleeping,
    Draining,
    SuspectedDead,
    Exited,
    Failed,
}

impl ActorLifecycle {
    fn rank(self) -> u8 {
        match self {
            Self::Running => 1,
            Self::Sleeping => 2,
            Self::Draining => 3,
            Self::SuspectedDead => 4,
            Self::Exited | Self::Failed => 5,
        }
    }
}

enum RouterControl<P> {
    Update {
        key: ConversationKey,
        payload: P,
        ack: mpsc::Sender<Result<()>>,
    },
    Status(ActorStatus),
    Outgoing(OutgoingAction),
    RecoveryFinished {
        key: ConversationKey,
        generation: u64,
        result: Result<()>,
        task: Option<smol::Task<()>>,
    },
    Shutdown,
}

pub struct UpdateReceipt {
    ack: mpsc::Receiver<Result<()>>,
}

impl UpdateReceipt {
    /// Wait for the routing result without doing actor work on the caller.
    pub async fn wait(self) -> Result<()> {
        match self.ack.recv().await {
            Ok(result) => result,
            Err(_) => Err(fail("Router acknowledgement lost; delivery is unknown")),
        }
    }
}

pub struct RouterHandle<P> {
    control: mpsc::Sender<RouterControl<P>>,
}

impl<P> Clone for RouterHandle<P> {
    fn clone(&self) -> Self {
        Self {
            control: self.control.clone(),
        }
    }
}

impl<P: Send + 'static> RouterHandle<P> {
    /// Enqueue without waiting for Router, actor work, or Telegram I/O.
    pub fn try_update(&self, key: ConversationKey, payload: P) -> Result<UpdateReceipt> {
        let (ack, ack_rx) = mpsc::bounded(1);
        let control = RouterControl::Update { key, payload, ack };
        if self.control.try_send(control).is_err() {
            return Err(fail("Router is stopped"));
        }
        Ok(UpdateReceipt { ack: ack_rx })
    }

    /// Enqueue and wait for Router's routing acknowledgment.
    /// LongPoll uses `try_update` and monitors the receipt independently.
    pub async fn update(&self, key: ConversationKey, payload: P) -> Result<()> {
        self.try_update(key, payload)?.wait().await
    }

    pub async fn send_outgoing(&self, action: OutgoingAction) -> Result<()> {
        self.control
            .send(RouterControl::Outgoing(action))
            .await
            .map_err(|_| fail("Router is stopped"))?;
        Ok(())
    }

    async fn emit(&self, status: ActorStatus) {
        if let Err(error) = self.control.send(RouterControl::Status(status)).await {
            warn!("cannot send actor status to router: error={error}");
        }
    }

    async fn shutdown(&self) {
        if let Err(error) = self.control.send(RouterControl::Shutdown).await {
            warn!("cannot send shutdown to router: error={error}");
        }
    }
}

pub struct Router<P> {
    handle: RouterHandle<P>,
    task: Option<smol::Task<()>>,
}

impl<P: Send + 'static> Router<P> {
    pub fn spawn<F, Fut>(factory: F, maintenance: Duration) -> Self
    where
        F: Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self::from_inner(RouterInner::new(factory, maintenance))
    }

    pub fn spawn_with_recovery<F, Fut, S, SFut, R, RFut>(
        factory: F,
        maintenance: Duration,
        watchdog: Duration,
        stop: S,
        report: R,
    ) -> Self
    where
        F: Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
        S: Fn(ActorContext<P>) -> SFut + Send + Sync + 'static,
        SFut: Future<Output = ()> + Send + 'static,
        R: Fn(ConversationKey, u64, String, Option<(u64, u64)>) -> RFut + Send + Sync + 'static,
        RFut: Future<Output = Result<()>> + Send + 'static,
    {
        Self::from_inner(RouterInner::new_with_recovery(
            factory,
            maintenance,
            watchdog,
            stop,
            report,
        ))
    }

    fn from_inner<Fut>(mut inner: RouterInner<P, Fut>) -> Self
    where
        Fut: Future<Output = ()> + Send + 'static,
    {
        let handle = RouterHandle {
            control: inner.control.clone(),
        };
        let rx = inner.control_rx.take().expect("Router receiver");
        Self {
            handle,
            task: Some(smol::spawn(Compat::new(inner.run(rx)))),
        }
    }

    pub fn handle(&self) -> RouterHandle<P> {
        self.handle.clone()
    }

    pub async fn shutdown(mut self) {
        self.handle.shutdown().await;
        if let Some(task) = self.task.take() {
            task.await;
        }
    }
}

pub struct ActorContext<P> {
    control: RouterHandle<P>,
    key: ConversationKey,
    generation: u64,
    progress: Arc<AtomicU64>,
    exited: Arc<AtomicBool>,
    stop_tx: mpsc::Sender<()>,
    stop_rx: mpsc::Receiver<()>,
    stop_flag: Arc<AtomicBool>,
}

impl<P> Clone for ActorContext<P> {
    fn clone(&self) -> Self {
        Self {
            control: self.control.clone(),
            key: self.key.clone(),
            generation: self.generation,
            progress: self.progress.clone(),
            exited: self.exited.clone(),
            stop_tx: self.stop_tx.clone(),
            stop_rx: self.stop_rx.clone(),
            stop_flag: self.stop_flag.clone(),
        }
    }
}

struct PendingUpdate<P> {
    payload: P,
    ack: Option<mpsc::Sender<Result<()>>>,
}

struct ConversationHandle<P> {
    generation: u64,
    context: ActorContext<P>,
    failure: Option<String>,
    sender: mpsc::Sender<ActorUpdate<P>>,
    latest_sent: u64,
    latest_reported: u64,
    state: ActorLifecycle,
    last_status: Instant,
    recovering: bool,
    terminal: Option<ActorStatus>,
    pending: Vec<PendingUpdate<P>>,
    task: Option<smol::Task<()>>,
}

struct RetiringTask {
    key: ConversationKey,
    generation: u64,
    task: smol::Task<()>,
}

type ActorFactory<P, Fut> =
    Arc<dyn Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static>;
type StopFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type StopFactory<P> = Arc<dyn Fn(ActorContext<P>) -> StopFuture + Send + Sync>;
type ReportFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;
type ErrorReporter =
    Arc<dyn Fn(ConversationKey, u64, String, Option<(u64, u64)>) -> ReportFuture + Send + Sync>;

struct RouterInner<P, Fut> {
    factory: ActorFactory<P, Fut>,
    stop_factory: StopFactory<P>,
    reporter: ErrorReporter,
    watchdog: Duration,
    control: mpsc::Sender<RouterControl<P>>,
    control_rx: Option<mpsc::Receiver<RouterControl<P>>>,
    actors: HashMap<ConversationKey, ConversationHandle<P>>,
    outbound: HashMap<ConversationKey, OutboundWorker>,
    global_outbound: Option<OutboundWorker>,
    retiring: Vec<RetiringTask>,
    recoveries: Vec<RetiringTask>,
    next_generation: u64,
    maintenance: Duration,
}

impl<P: Send + 'static, Fut: Future<Output = ()> + Send + 'static> RouterInner<P, Fut> {
    fn new<F>(factory: F, maintenance: Duration) -> Self
    where
        F: Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
    {
        let stop_factory: StopFactory<P> = Arc::new(|_| Box::pin(async {}));
        let reporter: ErrorReporter =
            Arc::new(|_, _, _, _| Box::pin(async { Err(fail("no recovery reporter configured")) }));
        Self::with_parts(factory, maintenance, Duration::MAX, stop_factory, reporter)
    }

    fn new_with_recovery<F, S, SFut, R, RFut>(
        factory: F,
        maintenance: Duration,
        watchdog: Duration,
        stop: S,
        report: R,
    ) -> Self
    where
        F: Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
        S: Fn(ActorContext<P>) -> SFut + Send + Sync + 'static,
        SFut: Future<Output = ()> + Send + 'static,
        R: Fn(ConversationKey, u64, String, Option<(u64, u64)>) -> RFut + Send + Sync + 'static,
        RFut: Future<Output = Result<()>> + Send + 'static,
    {
        let stop_factory: StopFactory<P> = Arc::new(move |context| Box::pin(stop(context)));
        let reporter: ErrorReporter = Arc::new(move |key, generation, reason, range| {
            Box::pin(report(key, generation, reason, range))
        });
        Self::with_parts(factory, maintenance, watchdog, stop_factory, reporter)
    }

    fn with_parts<F>(
        factory: F,
        maintenance: Duration,
        watchdog: Duration,
        stop_factory: StopFactory<P>,
        reporter: ErrorReporter,
    ) -> Self
    where
        F: Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
    {
        let (control, control_rx) = mpsc::unbounded();
        Self {
            factory: Arc::new(factory),
            stop_factory,
            reporter,
            watchdog,
            control,
            control_rx: Some(control_rx),
            actors: HashMap::new(),
            outbound: HashMap::new(),
            global_outbound: None,
            retiring: Vec::new(),
            recoveries: Vec::new(),
            next_generation: 0,
            maintenance,
        }
    }

    async fn run(mut self, rx: mpsc::Receiver<RouterControl<P>>) {
        let mut next_tick = Instant::now() + self.maintenance;
        loop {
            let remaining = next_tick.saturating_duration_since(Instant::now());
            // Poll the timer first so continuous updates cannot starve maintenance.
            let control = smol::future::or(
                async {
                    smol::Timer::after(remaining).await;
                    None
                },
                async { Some(rx.recv().await) },
            )
            .await;
            match control {
                None => {
                    self.maintenance(rx.is_empty()).await;
                    next_tick = Instant::now() + self.maintenance;
                }
                Some(Ok(RouterControl::Update { key, payload, ack })) => {
                    self.route_shared(key, payload, ack).await
                }
                Some(Ok(RouterControl::Status(status))) => self.handle_status(status).await,
                Some(Ok(RouterControl::Outgoing(action))) => self.route_outgoing(action),
                Some(Ok(RouterControl::RecoveryFinished {
                    key,
                    generation,
                    result,
                    task,
                })) => self.finish_recovery(key, generation, result, task).await,
                Some(Ok(RouterControl::Shutdown)) => {
                    self.shutdown().await;
                    break;
                }
                Some(Err(_)) => {
                    self.shutdown().await;
                    break;
                }
            }
        }
    }

    async fn route_shared(
        &mut self,
        key: ConversationKey,
        payload: P,
        ack: mpsc::Sender<Result<()>>,
    ) {
        if let Err(error) = self.route_update_pending(key, payload, Some(ack)) {
            warn!("cannot route update: error={error}");
        }
    }

    #[cfg(test)]
    fn route_update(&mut self, key: ConversationKey, payload: P) -> Result<()> {
        self.route_update_pending(key, payload, None)
    }

    fn route_update_pending(
        &mut self,
        key: ConversationKey,
        payload: P,
        ack: Option<mpsc::Sender<Result<()>>>,
    ) -> Result<()> {
        if let Some(handle) = self.actors.get_mut(&key)
            && handle.recovering
        {
            handle.pending.push(PendingUpdate { payload, ack });
            return Ok(());
        }
        if self
            .actors
            .get(&key)
            .is_some_and(|handle| handle.state == ActorLifecycle::Draining)
        {
            let old = self.actors.remove(&key).expect("draining actor");
            self.retiring.push(RetiringTask {
                key: key.clone(),
                generation: old.generation,
                task: old.task.expect("draining actor task"),
            });
        }
        if !self.actors.contains_key(&key) {
            self.start_actor(key.clone());
        }
        let handle = self.actors.get_mut(&key).expect("actor just started");
        handle.latest_sent += 1;
        let seq = handle.latest_sent;
        let generation = handle.generation;
        let update = ActorUpdate { seq, payload };
        if handle.sender.try_send(update).is_err() {
            handle.state = ActorLifecycle::SuspectedDead;
            let reason =
                format!("Actor channel closed: key={key:?} generation={generation} seq={seq}");
            handle.failure = Some(reason.clone());
            let error = fail(reason);
            if let Some(ack) = ack {
                if let Err(send_error) = ack.try_send(Err(error)) {
                    warn!(
                        "cannot deliver routing error to requester: key={key:?} generation={generation} seq={seq} error={send_error}"
                    );
                }
                return Ok(());
            }
            return Err(error);
        }
        if let Some(ack) = ack
            && let Err(send_error) = ack.try_send(Ok(()))
        {
            warn!(
                "cannot acknowledge routed update: key={key:?} generation={generation} seq={seq} error={send_error}"
            );
        }
        Ok(())
    }

    fn start_actor(&mut self, key: ConversationKey) {
        self.next_generation += 1;
        let generation = self.next_generation;
        let (sender, receiver) = mpsc::unbounded();
        let (stop_tx, stop_rx) = mpsc::bounded(1);
        let context = ActorContext {
            control: RouterHandle {
                control: self.control_sender(),
            },
            key: key.clone(),
            generation,
            progress: Arc::new(AtomicU64::new(0)),
            exited: Arc::new(AtomicBool::new(false)),
            stop_tx,
            stop_rx,
            stop_flag: Arc::new(AtomicBool::new(false)),
        };
        self.outbound_barrier(&key, generation);
        let run = (self.factory)(context.clone(), receiver);
        let handle_context = context.clone();
        let task = smol::spawn(Compat::new(async move {
            // A panicking actor aborts the process (`panic = "abort"`); only a clean
            // return without `Exited` reaches this check.
            run.await;
            if !context.is_exited() {
                let seq = context.seq();
                context
                    .failed(seq, "Actor returned without Exited".to_string())
                    .await;
            }
        }));
        self.actors.insert(
            key,
            ConversationHandle {
                generation,
                context: handle_context,
                failure: None,
                sender,
                latest_sent: 0,
                latest_reported: 0,
                state: ActorLifecycle::Running,
                last_status: Instant::now(),
                recovering: false,
                terminal: None,
                pending: Vec::new(),
                task: Some(task),
            },
        );
    }

    fn control_sender(&self) -> mpsc::Sender<RouterControl<P>> {
        self.control.clone()
    }

    async fn handle_status(&mut self, status: ActorStatus) {
        let key = status.key().clone();
        let generation = status.generation();
        let seq = status.seq();
        if self.actors.get(&key).map(|handle| handle.generation) != Some(generation) {
            if matches!(status, ActorStatus::Exited { .. }) {
                self.retire_outbound(&key, generation);
                self.reap_retired(&key, generation).await;
            }
            return;
        }
        if let Some(handle) = self.actors.get_mut(&key)
            && handle.recovering
        {
            if matches!(
                status,
                ActorStatus::Exited { .. } | ActorStatus::Failed { .. }
            ) {
                handle.terminal = Some(status);
            }
            return;
        }

        let mut exited = false;
        let mut failure_reason = None;
        {
            let handle = self.actors.get_mut(&key).expect("actor checked above");
            handle.last_status = Instant::now();
            if seq < handle.latest_reported || seq > handle.latest_sent {
                return;
            }
            let previous = handle.latest_reported;
            let next = match &status {
                ActorStatus::Running { .. } => ActorLifecycle::Running,
                ActorStatus::Sleeping { .. } => ActorLifecycle::Sleeping,
                ActorStatus::Exited { .. } => ActorLifecycle::Exited,
                ActorStatus::Failed { .. } => ActorLifecycle::Failed,
            };
            if seq == previous && next.rank() < handle.state.rank() {
                return;
            }
            handle.latest_reported = seq;
            match status {
                ActorStatus::Failed { error, .. } => {
                    warn!(
                        "actor failed: key={key:?} generation={generation} seq={seq} error={error}"
                    );
                    handle.state = ActorLifecycle::SuspectedDead;
                    handle.failure = Some(error.clone());
                    failure_reason = Some(error);
                }
                ActorStatus::Exited { .. } => exited = true,
                ActorStatus::Running { .. }
                    if !matches!(
                        handle.state,
                        ActorLifecycle::Draining | ActorLifecycle::SuspectedDead
                    ) =>
                {
                    handle.state = ActorLifecycle::Running;
                }
                ActorStatus::Sleeping { .. }
                    if seq == handle.latest_sent && handle.state == ActorLifecycle::Running =>
                {
                    handle.state = ActorLifecycle::Sleeping;
                }
                _ => {}
            }
        }
        if exited {
            self.retire_outbound(&key, generation);
            if let Some(handle) = self.actors.remove(&key)
                && let Some(task) = handle.task
            {
                reap_task(task).await;
            }
            self.reap_retired(&key, generation).await;
        }
        if let Some(reason) = failure_reason {
            self.recover(&key, reason).await;
        }
    }

    async fn maintenance(&mut self, control_idle: bool) {
        for (key, handle) in &self.actors {
            info!(
                "actor channel: key={key:?} generation={} len={} idle_secs={}",
                handle.generation,
                handle.sender.len(),
                handle.last_status.elapsed().as_secs()
            );
        }
        for handle in self.actors.values_mut() {
            if handle.last_status.elapsed() > self.watchdog
                && handle.state != ActorLifecycle::SuspectedDead
            {
                handle.state = ActorLifecycle::SuspectedDead;
                handle.failure = Some(format!(
                    "watchdog timeout after {}s",
                    self.watchdog.as_secs()
                ));
            }
            if control_idle
                && handle.task.as_ref().is_some_and(|task| task.is_finished())
                && handle.failure.is_none()
            {
                handle.state = ActorLifecycle::SuspectedDead;
                handle.failure = Some("actor task completed unexpectedly".to_string());
            }
            // No await between the freshness checks and close.
            if handle.state == ActorLifecycle::Sleeping
                && handle.latest_reported == handle.latest_sent
                && handle.sender.is_empty()
            {
                handle.sender.close();
                handle.state = ActorLifecycle::Draining;
            }
        }
        let finished: Vec<usize> = self
            .retiring
            .iter()
            .enumerate()
            .filter_map(|(index, retiring)| retiring.task.is_finished().then_some(index))
            .collect();
        for index in finished.into_iter().rev() {
            let retiring = self.retiring.remove(index);
            reap_task(retiring.task).await;
        }
        let suspects: Vec<(ConversationKey, String)> = self
            .actors
            .iter()
            .filter(|(_, handle)| handle.state == ActorLifecycle::SuspectedDead)
            .map(|(key, handle)| {
                (
                    key.clone(),
                    handle
                        .failure
                        .clone()
                        .unwrap_or_else(|| "actor suspected dead".to_string()),
                )
            })
            .collect();
        for (key, reason) in suspects {
            self.recover(&key, reason).await;
        }
    }

    async fn reap_retired(&mut self, key: &ConversationKey, generation: u64) {
        if let Some(index) = self
            .retiring
            .iter()
            .position(|retiring| retiring.key == *key && retiring.generation == generation)
        {
            let retiring = self.retiring.remove(index);
            reap_task(retiring.task).await;
        }
    }

    async fn shutdown(&mut self) {
        let contexts = self
            .actors
            .values()
            .map(|handle| handle.context.clone())
            .collect::<Vec<_>>();
        for context in &contexts {
            context.stop();
        }
        for handle in self.actors.values() {
            handle.sender.close();
        }
        for context in contexts {
            (self.stop_factory)(context).await;
        }
        let tasks = self
            .actors
            .drain()
            .filter_map(|(_, handle)| handle.task)
            .chain(self.retiring.drain(..).map(|retiring| retiring.task))
            .chain(self.recoveries.drain(..).map(|recovery| recovery.task))
            .collect::<Vec<_>>();
        for task in tasks {
            reap_task(task).await;
        }
        self.shutdown_outbound().await;
    }
}

#[cfg(test)]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

async fn reap_task(mut task: smol::Task<()>) {
    let finished = smol::future::or(
        async {
            (&mut task).await;
            Some(())
        },
        async {
            smol::Timer::after(TASK_GRACE).await;
            None
        },
    )
    .await;
    if finished.is_none() {
        task.cancel().await;
    }
}

#[cfg(test)]
mod tests;
