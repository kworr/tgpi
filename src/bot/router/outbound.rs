use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;

use async_compat::Compat;
use serde_json::Value;
use smol::channel as mpsc;

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutgoingError {
    StaleGeneration,
    Stopped,
    Failed(String),
}

type ActionFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'static>>;
pub type ActionResult = Result<Value, OutgoingError>;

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
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self::with_target(Some(key), Some(generation), future)
    }

    /// Run handler-owned I/O for a conversation without actor fencing.
    pub fn unfenced<F>(key: ConversationKey, future: F) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self::with_target(Some(key), None, future)
    }

    /// Run handler-owned I/O that has no conversation, such as an inline callback.
    pub fn global<F>(future: F) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self::with_target(None, None, future)
    }

    fn with_target<F>(
        key: Option<ConversationKey>,
        generation: Option<u64>,
        future: F,
    ) -> (Self, mpsc::Receiver<ActionResult>)
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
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
        if let Some(sender) = self.result.take() {
            sender.try_send(result).ok();
        }
    }

    fn fail(self, error: OutgoingError) {
        self.send(Err(error));
    }

    async fn execute(mut self) {
        let run = self.run.take().expect("outgoing action future");
        let result = AssertUnwindSafe(run).catch_unwind().await;
        let result = match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(OutgoingError::Failed(error)),
            Err(_) => Err(OutgoingError::Failed(
                "outbound action panicked".to_string(),
            )),
        };
        self.send(result);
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

    fn send(&self, control: OutboundControl) -> Result<(), OutboundControl> {
        self.sender.try_send(control).map_err(|error| error.into_inner())
    }

    pub(super) async fn shutdown(self) {
        self.send(OutboundControl::Shutdown).ok();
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
                    action.fail(OutgoingError::StaleGeneration);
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
                    action.fail(OutgoingError::Stopped);
                    return;
                }
                self.outbound
                    .entry(key)
                    .or_insert_with(OutboundWorker::spawn)
            }
            None => self.global_outbound.get_or_insert_with(OutboundWorker::spawn),
        };
        if let Err(OutboundControl::Action(action)) =
            worker.send(OutboundControl::Action(action))
        {
            action.fail(OutgoingError::Stopped);
        }
    }

    pub(super) fn outbound_barrier(&mut self, key: &ConversationKey, generation: u64) {
        let worker = self
            .outbound
            .entry(key.clone())
            .or_insert_with(OutboundWorker::spawn);
        worker.send(OutboundControl::Barrier(generation)).ok();
    }

    pub(super) fn retire_outbound(&self, key: &ConversationKey, generation: u64) {
        if let Some(worker) = self.outbound.get(key) {
            worker.send(OutboundControl::Retire(generation)).ok();
        }
    }

    pub(super) async fn shutdown_outbound(&mut self) {
        let workers = self.outbound.drain().map(|(_, worker)| worker).collect::<Vec<_>>();
        for worker in workers {
            worker.shutdown().await;
        }
        if let Some(worker) = self.global_outbound.take() {
            worker.shutdown().await;
        }
    }
}
