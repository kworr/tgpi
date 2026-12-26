use super::*;

impl<P: Send + 'static, Fut: Future<Output = ()> + Send + 'static> RouterInner<P, Fut> {
    /// Recover one suspected actor. Failed reports leave it and its queue intact.
    pub(super) async fn recover(&mut self, key: &ConversationKey, reason: String) {
        let (generation, context, range, queued) = {
            let Some(handle) = self.actors.get_mut(key) else {
                return;
            };
            handle.state = ActorLifecycle::SuspectedDead;
            let first = handle.latest_reported.max(1);
            let last = handle.latest_sent.max(first);
            let range = (handle.latest_sent > 0).then_some((first, last));
            (
                handle.generation,
                handle.context.clone(),
                range,
                handle.sender.len(),
            )
        };
        self.retire_outbound(key, generation);
        let reason = format!(
            "{reason}; key={key:?} generation={generation} queued={queued} range={range:?}"
        );
        if let Err(error) = (self.reporter)(key.clone(), generation, reason, range).await {
            warn!(
                "cannot report actor failure; preserving actor and queue: key={key:?} generation={generation} error={error}"
            );
            return;
        }

        if let Some(handle) = self.actors.get_mut(key) {
            handle.sender.close();
        }
        (self.stop_factory)(context).await;
        if let Some(handle) = self.actors.remove(key) {
            reap_task(handle.task).await;
        }
    }
}
