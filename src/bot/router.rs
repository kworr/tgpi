use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::{info, warn};
use smol::channel as mpsc;
use smol::prelude::*;

pub const DEFAULT_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
const TASK_GRACE: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum ConversationKey {
    Telegram {
        chat_id: i64,
        message_thread_id: Option<i32>,
    },
    PromptInbox,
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

type SharedPayload<P> = Arc<Mutex<Option<P>>>;

enum RouterControl<P> {
    Update {
        key: ConversationKey,
        payload: SharedPayload<P>,
        ack: mpsc::Sender<Result<(), String>>,
    },
    Status(ActorStatus),
    Shutdown,
}

#[derive(Debug)]
pub struct UpdateError<P> {
    pub payload: Option<P>,
    pub reason: String,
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
    /// Wait only for Router routing, never for actor work or Telegram I/O.
    pub async fn update(
        &self,
        key: ConversationKey,
        payload: P,
    ) -> Result<(), UpdateError<P>> {
        let payload = Arc::new(Mutex::new(Some(payload)));
        let (ack, ack_rx) = mpsc::bounded(1);
        let control = RouterControl::Update {
            key,
            payload: payload.clone(),
            ack,
        };
        if let Err(error) = self.control.send(control).await {
            let RouterControl::Update { payload, .. } = error.into_inner() else {
                unreachable!("update control changed variant");
            };
            return Err(UpdateError {
                payload: lock(&payload).take(),
                reason: "Router is stopped".to_string(),
            });
        }
        match ack_rx.recv().await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(UpdateError {
                payload: lock(&payload).take(),
                reason,
            }),
            Err(_) => Err(UpdateError {
                payload: lock(&payload).take(),
                reason: "Router acknowledgement lost; delivery is unknown".to_string(),
            }),
        }
    }

    async fn emit(&self, status: ActorStatus) {
        self.control
            .send(RouterControl::Status(status))
            .await
            .ok();
    }

    async fn shutdown(&self) {
        self.control.send(RouterControl::Shutdown).await.ok();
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
        let mut inner = RouterInner::new(factory, maintenance);
        let handle = RouterHandle {
            control: inner.control.clone(),
        };
        let rx = inner.control_rx.take().expect("Router receiver");
        Self {
            handle,
            task: Some(smol::spawn(inner.run(rx))),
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
}

impl<P> Clone for ActorContext<P> {
    fn clone(&self) -> Self {
        Self {
            control: self.control.clone(),
            key: self.key.clone(),
            generation: self.generation,
            progress: self.progress.clone(),
            exited: self.exited.clone(),
        }
    }
}

impl<P: Send + 'static> ActorContext<P> {
    pub async fn running(&self, seq: u64) {
        self.emit(ActorStatus::Running {
            key: self.key.clone(),
            generation: self.generation,
            seq,
        })
        .await;
    }

    pub async fn sleeping(&self, seq: u64) {
        self.emit(ActorStatus::Sleeping {
            key: self.key.clone(),
            generation: self.generation,
            seq,
        })
        .await;
    }

    pub async fn exited(&self, seq: u64) {
        self.exited.store(true, Ordering::Relaxed);
        self.emit(ActorStatus::Exited {
            key: self.key.clone(),
            generation: self.generation,
            seq,
        })
        .await;
    }

    pub async fn failed(&self, seq: u64, error: String) {
        self.exited.store(true, Ordering::Relaxed);
        self.emit(ActorStatus::Failed {
            key: self.key.clone(),
            generation: self.generation,
            seq,
            error,
        })
        .await;
    }

    fn seq(&self) -> u64 {
        self.progress.load(Ordering::Relaxed)
    }

    fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    async fn emit(&self, status: ActorStatus) {
        self.progress.fetch_max(status.seq(), Ordering::Relaxed);
        self.control.emit(status).await;
    }
}

struct ConversationHandle<P> {
    generation: u64,
    sender: mpsc::Sender<ActorUpdate<P>>,
    latest_sent: u64,
    latest_reported: u64,
    state: ActorLifecycle,
    last_status: Instant,
    task: smol::Task<()>,
}

struct RetiringTask {
    key: ConversationKey,
    generation: u64,
    task: smol::Task<()>,
}

type ActorFactory<P, Fut> = Arc<
    dyn Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
>;

struct RouterInner<P, Fut> {
    factory: ActorFactory<P, Fut>,
    control: mpsc::Sender<RouterControl<P>>,
    control_rx: Option<mpsc::Receiver<RouterControl<P>>>,
    actors: HashMap<ConversationKey, ConversationHandle<P>>,
    retiring: Vec<RetiringTask>,
    next_generation: u64,
    maintenance: Duration,
}

impl<P: Send + 'static, Fut: Future<Output = ()> + Send + 'static> RouterInner<P, Fut> {
    fn new<F>(factory: F, maintenance: Duration) -> Self
    where
        F: Fn(ActorContext<P>, mpsc::Receiver<ActorUpdate<P>>) -> Fut + Send + Sync + 'static,
    {
        let (control, control_rx) = mpsc::unbounded();
        Self {
            factory: Arc::new(factory),
            control,
            control_rx: Some(control_rx),
            actors: HashMap::new(),
            retiring: Vec::new(),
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
                Some(Ok(RouterControl::Update {
                    key,
                    payload,
                    ack,
                })) => self.route_shared(key, payload, ack).await,
                Some(Ok(RouterControl::Status(status))) => self.handle_status(status).await,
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
        slot: SharedPayload<P>,
        ack: mpsc::Sender<Result<(), String>>,
    ) {
        let taken = lock(&slot).take();
        let result = match taken {
            Some(payload) => self.route_update(key, payload),
            None => {
                ack.try_send(Err("Router payload was already consumed".to_string()))
                    .ok();
                return;
            }
        };
        match result {
            Ok(()) => {
                ack.try_send(Ok(())).ok();
            }
            Err((payload, reason)) => {
                *lock(&slot) = Some(payload);
                ack.try_send(Err(reason)).ok();
            }
        }
    }

    fn route_update(
        &mut self,
        key: ConversationKey,
        payload: P,
    ) -> Result<(), (P, String)> {
        if self
            .actors
            .get(&key)
            .is_some_and(|handle| handle.state == ActorLifecycle::Draining)
        {
            let old = self.actors.remove(&key).expect("draining actor");
            self.retiring.push(RetiringTask {
                key: key.clone(),
                generation: old.generation,
                task: old.task,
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
        if let Err(error) = handle.sender.try_send(update) {
            handle.state = ActorLifecycle::SuspectedDead;
            let update = error.into_inner();
            return Err((
                update.payload,
                format!("Actor channel closed: key={key:?} generation={generation} seq={seq}"),
            ));
        }
        Ok(())
    }

    fn start_actor(&mut self, key: ConversationKey) {
        self.next_generation += 1;
        let generation = self.next_generation;
        let (sender, receiver) = mpsc::unbounded();
        let context = ActorContext {
            control: RouterHandle {
                control: self.control_sender(),
            },
            key: key.clone(),
            generation,
            progress: Arc::new(AtomicU64::new(0)),
            exited: Arc::new(AtomicBool::new(false)),
        };
        let run = (self.factory)(context.clone(), receiver);
        let task = smol::spawn(async move {
            let result = AssertUnwindSafe(run).catch_unwind().await;
            match result {
                Ok(()) if !context.is_exited() => {
                    let seq = context.seq();
                    context
                        .failed(seq, "Actor returned without Exited".to_string())
                        .await;
                }
                Ok(()) => {}
                Err(payload) => {
                    let seq = context.seq();
                    context
                        .failed(seq, format!("Actor panicked: {}", panic_text(payload)))
                        .await;
                }
            }
        });
        self.actors.insert(
            key,
            ConversationHandle {
                generation,
                sender,
                latest_sent: 0,
                latest_reported: 0,
                state: ActorLifecycle::Running,
                last_status: Instant::now(),
                task,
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
                self.reap_retired(&key, generation).await;
            }
            return;
        }

        let mut exited = false;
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
                    warn!("actor failed: key={key:?} generation={generation} seq={seq} error={error}");
                    handle.state = ActorLifecycle::SuspectedDead;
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
            if let Some(handle) = self.actors.remove(&key) {
                reap_task(handle.task).await;
            }
            self.reap_retired(&key, generation).await;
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
            if control_idle
                && handle.task.is_finished()
                && handle.state != ActorLifecycle::SuspectedDead
            {
                handle.state = ActorLifecycle::SuspectedDead;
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
        for handle in self.actors.values() {
            handle.sender.close();
        }
        let tasks = self
            .actors
            .drain()
            .map(|(_, handle)| handle.task)
            .chain(self.retiring.drain(..).map(|retiring| retiring.task))
            .collect::<Vec<_>>();
        for task in tasks {
            reap_task(task).await;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic payload".to_string()
    }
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
mod tests {
    use std::time::Duration;

    use super::*;

    fn key() -> ConversationKey {
        ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: Some(20),
        }
    }

    #[test]
    fn conversation_key_includes_chat_and_thread() {
        let first = key();
        let other_chat = ConversationKey::Telegram {
            chat_id: 11,
            message_thread_id: Some(20),
        };
        let other_thread = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: Some(21),
        };
        assert_ne!(first, other_chat);
        assert_ne!(first, other_thread);
        assert_ne!(first, ConversationKey::PromptInbox);
    }

    #[test]
    fn only_fresh_sleeping_retires_and_late_exit_preserves_replacement() {
        smol::block_on(async {
            let mut inner = RouterInner::new(
                move |_ctx, rx| async move {
                    while rx.recv().await.is_ok() {}
                },
                Duration::from_secs(60),
            );
            let key = key();
            inner.route_update(key.clone(), "one").expect("first update");
            let first_generation = inner.actors[&key].generation;
            inner.maintenance(true).await;
            assert_eq!(inner.actors[&key].state, ActorLifecycle::Running);

            inner
                .handle_status(ActorStatus::Sleeping {
                    key: key.clone(),
                    generation: first_generation,
                    seq: 0,
                })
                .await;
            inner.maintenance(true).await;
            assert_eq!(inner.actors[&key].state, ActorLifecycle::Running);

            inner
                .handle_status(ActorStatus::Sleeping {
                    key: key.clone(),
                    generation: first_generation,
                    seq: 1,
                })
                .await;
            smol::Timer::after(Duration::from_millis(10)).await;
            inner.maintenance(true).await;
            assert_eq!(inner.actors[&key].state, ActorLifecycle::Draining);

            inner.route_update(key.clone(), "two").expect("replacement");
            let second_generation = inner.actors[&key].generation;
            assert_ne!(first_generation, second_generation);
            inner
                .handle_status(ActorStatus::Exited {
                    key: key.clone(),
                    generation: first_generation,
                    seq: 1,
                })
                .await;
            assert_eq!(inner.actors[&key].generation, second_generation);
            inner.actors.clear();
            inner.retiring.clear();
        });
    }

    #[test]
    fn maintenance_retires_after_traffic_stops() {
        smol::block_on(async {
            let (exited_tx, exited_rx) = smol::channel::unbounded();
            let router: Router<String> = Router::spawn(
                move |ctx, rx| {
                    let exited_tx = exited_tx.clone();
                    async move {
                        ctx.running(1).await;
                        ctx.sleeping(1).await;
                        while rx.recv().await.is_ok() {}
                        ctx.exited(1).await;
                        exited_tx.try_send(()).ok();
                    }
                },
                Duration::from_millis(10),
            );
            router
                .handle()
                .update(key(), "start".to_string())
                .await
                .expect("initial update");
            let exited = smol::future::or(
                async { Some(exited_rx.recv().await) },
                async {
                    smol::Timer::after(Duration::from_millis(500)).await;
                    None
                },
            )
            .await;
            assert!(exited.is_some(), "maintenance did not retire idle actor");
            router.shutdown().await;
        });
    }

    #[test]
    fn routing_error_returns_payload_to_caller() {
        smol::block_on(async {
            let (dropped_tx, dropped_rx) = smol::channel::unbounded();
            let router = Router::spawn(
                move |_ctx, rx| {
                    let dropped_tx = dropped_tx.clone();
                    async move {
                        drop(rx);
                        dropped_tx.try_send(()).ok();
                    }
                },
                Duration::from_secs(60),
            );
            router
                .handle()
                .update(key(), "first")
                .await
                .ok();
            dropped_rx.recv().await.expect("receiver dropped");
            let error = router
                .handle()
                .update(key(), "payload")
                .await
                .expect_err("closed actor channel");
            assert_eq!(error.payload, Some("payload"));
            router.shutdown().await;
        });
    }
}
