use std::future::Future;
use std::pin::Pin;

use async_compat::Compat;
use log::{error, warn};
use serde_json::Value;
use smol::channel as mpsc;

use super::*;
use crate::error::{Result, fail};

type ActionFuture = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'static>>;
pub type ActionResult = Result<Value>;

pub struct OutgoingAction {
    key: Option<ConversationKey>,
    generation: Option<u64>,
    run: Option<ActionFuture>,
    result: Option<mpsc::Sender<ActionResult>>,
}

impl OutgoingAction {
    pub fn new<F>(
        key: ConversationKey,
        generation: u64,
        future: F,
    ) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        Self::with_target(Some(key), Some(generation), future)
    }

    /// Run handler-owned I/O for a conversation without actor fencing.
    pub fn unfenced<F>(key: ConversationKey, future: F) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        Self::with_target(Some(key), None, future)
    }

    /// Run handler-owned I/O that has no conversation, such as an inline callback.
    pub fn global<F>(future: F) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        Self::with_target(None, None, future)
    }

    fn with_target<F>(
        key: Option<ConversationKey>,
        generation: Option<u64>,
        future: F,
    ) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let (result, receiver) = mpsc::bounded(1);
        (
            Self {
                key,
                generation,
                run: Some(Box::pin(future)),
                result: Some(result),
            },
            receiver,
        )
    }

    pub(super) fn key(&self) -> Option<&ConversationKey> {
        self.key.as_ref()
    }

    pub(super) fn generation(&self) -> Option<u64> {
        self.generation
    }

    fn send(mut self, result: ActionResult) {
        if let Some(sender) = self.result.take()
            && let Err(error) = sender.try_send(result)
            && let Err(error) = error.into_inner()
        {
            error!("outbound action failed: {error}");
        }
    }

    fn fail(self, error: stacked_errors::Error) {
        self.send(Err(error));
    }

    async fn execute(mut self) {
        let run = self.run.take().expect("outgoing action future");
        // A panicking action aborts the process (`panic = "abort"`); there is nothing to catch.
        self.send(run.await);
    }
}

enum OutboundControl {
    Action(OutgoingAction),
    Barrier(u64),
    Retire(u64),
    Shutdown,
}

pub(super) struct OutboundWorker {
    sender: mpsc::Sender<OutboundControl>,
    task: smol::Task<()>,
}

impl OutboundWorker {
    pub(super) fn spawn() -> Self {
        let (sender, receiver) = mpsc::unbounded();
        Self {
            sender,
            task: smol::spawn(Compat::new(run_worker(receiver))),
        }
    }

    fn send(&self, control: OutboundControl) -> Option<OutboundControl> {
        self.sender
            .try_send(control)
            .err()
            .map(|error| error.into_inner())
    }

    pub(super) async fn shutdown(self) {
        if self.send(OutboundControl::Shutdown).is_some() {
            warn!("cannot queue outbound shutdown control: worker is stopped");
        }
        reap_task(self.task).await;
    }
}

async fn run_worker(rx: mpsc::Receiver<OutboundControl>) {
    let mut current = None;
    while let Ok(control) = rx.recv().await {
        match control {
            OutboundControl::Barrier(generation) => {
                if current.is_none_or(|active| generation >= active) {
                    current = Some(generation);
                }
            }
            OutboundControl::Retire(generation) => {
                if current == Some(generation) {
                    current = None;
                }
            }
            OutboundControl::Action(action) => {
                if action.generation.is_none() || current == action.generation {
                    action.execute().await;
                } else {
                    action.fail(fail("Outgoing action belongs to a stale generation"));
                }
            }
            OutboundControl::Shutdown => break,
        }
    }
}

impl<P: Send + 'static, Fut: Future<Output = ()> + Send + 'static> RouterInner<P, Fut> {
    pub(super) fn route_outgoing(&mut self, action: OutgoingAction) {
        let key = action.key().cloned();
        let generation = action.generation();
        let worker = match key {
            Some(key) => {
                if generation.is_some() && !self.outbound.contains_key(&key) {
                    action.fail(fail("Outbound worker is stopped"));
                    return;
                }
                self.outbound
                    .entry(key)
                    .or_insert_with(OutboundWorker::spawn)
            }
            None => self
                .global_outbound
                .get_or_insert_with(OutboundWorker::spawn),
        };
        if let Some(OutboundControl::Action(action)) = worker.send(OutboundControl::Action(action))
        {
            action.fail(fail("Outbound worker is stopped"));
        }
    }

    pub(super) fn outbound_barrier(&mut self, key: &ConversationKey, generation: u64) {
        let worker = self
            .outbound
            .entry(key.clone())
            .or_insert_with(OutboundWorker::spawn);
        if worker.send(OutboundControl::Barrier(generation)).is_some() {
            warn!("cannot queue outbound barrier: generation={generation} worker is stopped");
        }
    }

    pub(super) fn retire_outbound(&self, key: &ConversationKey, generation: u64) {
        if let Some(worker) = self.outbound.get(key)
            && worker.send(OutboundControl::Retire(generation)).is_some()
        {
            warn!("cannot retire outbound worker: generation={generation} worker is stopped");
        }
    }

    pub(super) async fn shutdown_outbound(&mut self) {
        let workers = self
            .outbound
            .drain()
            .map(|(_, worker)| worker)
            .collect::<Vec<_>>();
        for worker in workers {
            worker.shutdown().await;
        }
        if let Some(worker) = self.global_outbound.take() {
            worker.shutdown().await;
        }
    }
}
