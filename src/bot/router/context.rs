use super::*;

impl<P: Send + 'static> ActorContext<P> {
    pub fn key(&self) -> &ConversationKey {
        &self.key
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Signal the owning actor to drop its current work and exit.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Err(error) = self.stop_tx.try_send(()) {
            log::debug!("cannot queue actor stop signal: error={error}");
        }
    }

    /// Wait until Router requests actor termination.
    /// Only the owning actor loop receives from the shared stop channel.
    pub async fn stopped(&self) {
        if self.is_stopped() {
            return;
        }
        if let Err(error) = self.stop_rx.recv().await {
            log::debug!("actor stop channel closed: error={error}");
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::Relaxed)
    }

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
        let seq = seq.max(self.seq());
        self.emit(ActorStatus::Failed {
            key: self.key.clone(),
            generation: self.generation,
            seq,
            error,
        })
        .await;
    }

    pub(super) fn seq(&self) -> u64 {
        self.progress.load(Ordering::Relaxed)
    }

    pub(super) fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    async fn emit(&self, status: ActorStatus) {
        self.progress.fetch_max(status.seq(), Ordering::Relaxed);
        self.control.emit(status).await;
    }
}
