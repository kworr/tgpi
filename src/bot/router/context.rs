use super::*;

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
